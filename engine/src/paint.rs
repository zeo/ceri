use crate::border::{BorderStyle, Reach, TileFit};
use crate::css::{
    BackgroundLayer, BackgroundSize, BlendMode, Color, Gradient, GradientKind, LayerImage, Length,
    MaskBox, MaskMode, ObjectFit, Overflow, Position, PseudoElement, Radial, RadialSize, Style,
    TextLayer,
};
use crate::hashing::{HashMap, HashSet};
use crate::image::Image;
use crate::layout::{
    Around, BoxBorder, ControlPaint, CornerRadii, ImageLayer, LayoutBox, LayoutDocument, PaintDiff,
    Pass, ProseSpan, Rect, ResolvedEdges, SQUARE_CORNERS, ScrollSpan, Scrollbar,
    StackingContextEntry, TextRun, ThumbPlacement, collect_3d_planes, overflow_clip_rect, part_box,
    scrollbar_metrics, stacking_context_entries, thumb_placement, top_layer_order, translate_rect,
    user_scroll_span, visual_offset_for, visual_rect_for,
};
use crate::png::encode_png;
use crate::threads::{cores, share_rows, sharers};
use std::cell::RefCell;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender};

mod pixels;
pub(crate) mod standing;
use pixels::Pixels;
use standing::{Name, Raised, Shows};

#[derive(Clone, Debug)]
pub struct Canvas {
    width: u32,
    height: u32,
    scale: f32,
    pub(crate) background: Color,
    // every pixel is opaque, so text can blend per subpixel; skia drops to grayscale in layers
    opaque: bool,
    pixels: Pixels,
    // the layout point drawn at the surface's top-left corner, nonzero for transform layers
    shift: (f32, f32),
    // the width and height the page's own scrollbars take from the viewport, in layout pixels
    page_scrollbars: (f32, f32),
    // device pixels vector content moves by after it snaps, the fraction of a translate that
    // paints without a layer
    nudge: (f32, f32),
    // the scale and the point that the edges of boxes go to whole pixels by, where those are not
    // the canvas' own, as in a box that is drawn scaled
    grid: Option<(f32, (f32, f32))>,
    // rounded overflow clips and clip-paths in device space; every write is scaled by their
    // coverage
    masks: Vec<Mask>,
    revision: Revision,
    // video frames a presenter shows under this surface, which leaves their boxes transparent;
    // none where every frame is painted in
    planes: Option<Vec<Plane>>,
    shows: Shows,
    sheet: Option<Box<Canvas>>,
}

// a video frame shown under the canvas: the node whose frame it is, the frame size it was
// fitted at, the device box it shows in, where the frame's corner lands and how many device
// pixels one frame pixel spans
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Plane {
    pub(crate) node: crate::dom::NodeId,
    pub(crate) size: (u32, u32),
    pub(crate) bounds: [u32; 4],
    pub(crate) origin: (f32, f32),
    pub(crate) scale: (f32, f32),
}

// a plane with the frame it shows, and the gpu surface holding that frame when it has one
pub(crate) type PlaneFrame = (
    Plane,
    std::sync::Arc<Image>,
    Option<std::sync::Arc<dyn crate::video::VideoSurface>>,
);

fn overlaps(one: [u32; 4], other: [u32; 4]) -> bool {
    one[0] < other[2] && other[0] < one[2] && one[1] < other[3] && other[1] < one[3]
}

// numbers what a canvas shows, so a presenter that holds the pixels numbered before can upload
// only the device boxes that changed since
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Revision {
    pub(crate) id: u64,
    // the revision this one was painted over, and the boxes it repainted
    pub(crate) changed: Option<(u64, Boxes)>,
    // the pixels that went elsewhere before those boxes were repainted
    pub(crate) moved: Option<Moved>,
}

impl Revision {
    // every pixel that is not what it was, for whoever cannot move pixels
    pub(crate) fn damage(&self) -> Option<(u64, Boxes)> {
        let (base, mut boxes) = self.changed?;
        if let Some(moved) = self.moved {
            boxes.push(moved.area);
        }
        Some((base, boxes))
    }
}

// what shows in an area of a picture went this many device pixels right and down within it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Moved {
    pub area: [u32; 4],
    pub by: (i32, i32),
}

impl Moved {
    // moves the pixels of a picture whose rows take `stride` bytes, and leaves those that nothing
    // moved to
    pub fn apply(self, pixels: &mut [u8], stride: usize) {
        let [left, top, right, bottom] = self.area.map(|edge| edge as usize);
        let aside = self.by.0.unsigned_abs() as usize;
        let down = self.by.1.unsigned_abs() as usize;
        if left + aside >= right || top + down >= bottom {
            return;
        }
        let length = (right - left - aside) * 4;
        let (from, to) = match self.by.0 < 0 {
            true => ((left + aside) * 4, left * 4),
            false => (left * 4, (left + aside) * 4),
        };
        let up = self.by.1 < 0;
        let area = &mut pixels[top * stride..bottom * stride];
        let count = bottom - top - down;
        let threads = match count * length >= MOVED_TOGETHER {
            true => cores().min(4),
            false => 1,
        };
        // what goes far is mostly in the way of the other threads
        if threads == 1 || count / threads < 2 * down {
            let mut copy = |row: usize| {
                let (source, target) = if up {
                    (row + down, row)
                } else {
                    (row, row + down)
                };
                let source = source * stride + from;
                area.copy_within(source..source + length, target * stride + to);
            };
            // no row is read once it was written
            match up {
                true => (0..count).for_each(&mut copy),
                false => (0..count).rev().for_each(&mut copy),
            }
            return;
        }
        // the rows that nothing moves to, which the thread beside them reads where they are
        let (written, still) = match up {
            true => area.split_at_mut(count * stride),
            false => {
                let (still, written) = area.split_at_mut(down * stride);
                (written, still)
            }
        };
        let still = &*still;
        let work =
            |own: &mut [u8], given: Option<Sender<Vec<u8>>>, past: Option<Receiver<Vec<u8>>>| {
                let inside = own.len() / stride - down;
                // the next thread needs rows from here, which are about to be written over
                if let Some(given) = given {
                    let first = if up { 0 } else { inside };
                    let mut lines = Vec::with_capacity(down * length);
                    for row in first..first + down {
                        lines.extend_from_slice(&own[row * stride + from..][..length]);
                    }
                    given.send(lines).expect("the next thread waits for them");
                }
                let mut copy = |source: usize, target: usize| {
                    let source = source * stride + from;
                    own.copy_within(source..source + length, target * stride + to);
                };
                match up {
                    true => (0..inside).for_each(|row| copy(row + down, row)),
                    false => (0..inside).rev().for_each(|row| copy(row, row + down)),
                }
                let first = if up { inside } else { 0 };
                let mut fill = |lines: &[u8], stride_past: usize, from: usize| {
                    for row in 0..down {
                        let line = &lines[row * stride_past + from..][..length];
                        own[(first + row) * stride + to..][..length].copy_from_slice(line);
                    }
                };
                match past {
                    Some(past) => fill(&past.recv().expect("the next thread sent them"), length, 0),
                    None => fill(still, stride, from),
                }
            };
        std::thread::scope(|scope| {
            let mut rest = written;
            let (mut given, mut past) = (None, None);
            for nth in 0..threads {
                let rows = (nth + 1) * count / threads - nth * count / threads;
                let (own, others) = rest.split_at_mut(rows * stride);
                rest = others;
                if nth + 1 == threads {
                    work(own, given.take(), past.take());
                    break;
                }
                let (give, take) = std::sync::mpsc::channel();
                let (own_given, own_past) = match up {
                    true => (given.replace(give), Some(take)),
                    false => (Some(give), past.replace(take)),
                };
                let work = &work;
                scope.spawn(move || work(own, own_given, own_past));
            }
        });
    }
}

// fewer bytes than this one thread moves before others have started
const MOVED_TOGETHER: usize = 4 << 20;

// the device boxes a frame repainted, each its left, top, right and bottom; a frame damages
// only a few areas, and past that many the last box grows to take the rest in
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Boxes {
    boxes: [[u32; 4]; Region::LIMIT],
    count: usize,
}

impl Boxes {
    fn push(&mut self, added: [u32; 4]) {
        if self.count < self.boxes.len() {
            self.boxes[self.count] = added;
            self.count += 1;
        } else {
            let last = &mut self.boxes[self.count - 1];
            *last = [
                last[0].min(added[0]),
                last[1].min(added[1]),
                last[2].max(added[2]),
                last[3].max(added[3]),
            ];
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = [u32; 4]> + '_ {
        self.boxes[..self.count].iter().copied()
    }

    // the one box around them all
    #[cfg_attr(not(feature = "windowed"), expect(dead_code))]
    pub(crate) fn bounds(&self) -> [u32; 4] {
        self.iter()
            .reduce(|all, next| {
                [
                    all[0].min(next[0]),
                    all[1].min(next[1]),
                    all[2].max(next[2]),
                    all[3].max(next[3]),
                ]
            })
            .unwrap_or_default()
    }
}

impl From<[u32; 4]> for Boxes {
    fn from(only: [u32; 4]) -> Self {
        let mut boxes = Self::default();
        boxes.push(only);
        boxes
    }
}

fn next_revision() -> u64 {
    static REVISIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    REVISIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[derive(Clone, Debug)]
enum Mask {
    Rounded(Shape),
    Background(Shape),
    Polygon {
        even_odd: bool,
        points: Vec<(f32, f32)>,
    },
    // a mask-image's alpha over device rows from its corner; outside it nothing shows
    Alpha {
        left: u32,
        top: u32,
        width: u32,
        alpha: Vec<u8>,
    },
}

// what a box is painted into before it is drawn transformed
struct TransformedLayer {
    canvas: Canvas,
    // keeps what paints into it to the part that it holds
    clip: Option<Rect>,
    // where the whole box starts, and how many of its device pixels were left out before the part
    origin: (f32, f32),
    cut: (f32, f32),
}

// a channel's value, from nothing up, to the nearest whole one
#[inline(always)]
fn nearest_byte(value: f32) -> u8 {
    let whole = value as i32;
    (whole + i32::from(value - whole as f32 >= 0.5)).clamp(0, 255) as u8
}

fn mask_coverage(masks: &[Mask], point: (f32, f32)) -> f32 {
    masks.iter().map(|mask| mask.coverage(point)).product()
}

impl Mask {
    fn coverage(&self, point: (f32, f32)) -> f32 {
        match self {
            Self::Rounded(shape) => shape.coverage(point),
            Self::Background(shape) => {
                (0.5 - shape.edge_distance(point, CurveEdge::Clip)).clamp(0.0, 1.0)
            }
            Self::Polygon { even_odd, points } => {
                crate::clip_path::polygon_coverage(points, *even_odd, point)
            }
            Self::Alpha {
                left,
                top,
                width,
                alpha,
            } => {
                let (x, y) = (point.0 - *left as f32, point.1 - *top as f32);
                if x < 0.0 || y < 0.0 || x >= *width as f32 {
                    return 0.0;
                }
                alpha
                    .get(y as usize * *width as usize + x as usize)
                    .map_or(0.0, |&alpha| f32::from(alpha) / 255.0)
            }
        }
    }
}

impl Canvas {
    pub fn new(width: u32, height: u32, background: Color) -> Self {
        Self::device(width, height, 1.0, background)
    }

    // width and height are layout pixels, the surface itself is allocated in device pixels
    pub fn scaled(width: f32, height: f32, scale: f32, background: Color) -> Self {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let device_width = (width.max(1.0) * scale).round().max(1.0) as u32;
        let device_height = (height.max(1.0) * scale).round().max(1.0) as u32;
        Self::device(device_width, device_height, scale, background)
    }

    fn device(width: u32, height: u32, scale: f32, background: Color) -> Self {
        // a clear background leaves the surface see-through, as a transparent window shows it
        let opaque = background.alpha > 0;
        let count = width as usize * height as usize;
        let pixels = if opaque {
            Pixels::filled(
                [background.red, background.green, background.blue, 255],
                count,
            )
        } else {
            vec![0; count * 4].into()
        };
        Self {
            width,
            height,
            scale,
            background,
            opaque,
            pixels,
            shift: (0.0, 0.0),
            page_scrollbars: (0.0, 0.0),
            nudge: (0.0, 0.0),
            grid: None,
            masks: Vec::new(),
            revision: Revision {
                id: next_revision(),
                ..Default::default()
            },
            planes: None,
            shows: Shows::All,
            sheet: None,
        }
    }

    pub(crate) fn revision(&self) -> Revision {
        self.revision
    }

    // what it shows, by the number of this painting
    pub fn number(&self) -> u64 {
        self.revision.id
    }

    // the number of what it was painted over, zero for a clear surface, where the pixels of that
    // went, and the device boxes [left, top, right, bottom] painted after that
    pub fn change(&self) -> Option<(u64, Option<Moved>, Vec<[u32; 4]>)> {
        let (base, boxes) = self.revision.changed?;
        Some((base, self.revision.moved, boxes.iter().collect()))
    }

    pub(crate) fn planes(&self) -> &[Plane] {
        self.planes.as_deref().unwrap_or_default()
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn rgba_pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub(crate) fn into_pixels(self) -> Vec<u8> {
        self.pixels.into()
    }

    pub fn bytes_per_row(&self) -> usize {
        self.width as usize * 4
    }

    pub fn non_background_pixels(&self) -> usize {
        let rgb_mask = u32::from_ne_bytes([0xFF, 0xFF, 0xFF, 0x00]);
        let bg = u32::from_ne_bytes([
            self.background.red,
            self.background.green,
            self.background.blue,
            0,
        ]);
        let pixels = self.pixels.as_chunks::<4>().0;
        let mut count = 0usize;
        let (chunks, rem) = pixels.as_chunks::<8>();
        for chunk in chunks {
            count += usize::from((u32::from_ne_bytes(chunk[0]) & rgb_mask) != bg)
                + usize::from((u32::from_ne_bytes(chunk[1]) & rgb_mask) != bg)
                + usize::from((u32::from_ne_bytes(chunk[2]) & rgb_mask) != bg)
                + usize::from((u32::from_ne_bytes(chunk[3]) & rgb_mask) != bg)
                + usize::from((u32::from_ne_bytes(chunk[4]) & rgb_mask) != bg)
                + usize::from((u32::from_ne_bytes(chunk[5]) & rgb_mask) != bg)
                + usize::from((u32::from_ne_bytes(chunk[6]) & rgb_mask) != bg)
                + usize::from((u32::from_ne_bytes(chunk[7]) & rgb_mask) != bg);
        }
        for pixel in rem {
            count += usize::from((u32::from_ne_bytes(*pixel) & rgb_mask) != bg);
        }
        count
    }

    pub fn write_ppm(&self, path: &Path) -> io::Result<()> {
        let mut file = File::create(path)?;
        write!(file, "P6\n{} {}\n255\n", self.width, self.height)?;
        for pixel in self.pixels.as_chunks::<4>().0.iter() {
            file.write_all(&pixel[..3])?;
        }
        Ok(())
    }

    pub fn write_bmp(&self, path: &Path) -> io::Result<()> {
        let row_stride = (self.width as usize * 3 + 3) & !3;
        let pixel_bytes = row_stride * self.height as usize;
        let file_size = 14 + 40 + pixel_bytes;
        let mut file = File::create(path)?;
        file.write_all(b"BM")?;
        file.write_all(&(file_size as u32).to_le_bytes())?;
        file.write_all(&[0; 4])?;
        file.write_all(&(54_u32).to_le_bytes())?;
        file.write_all(&(40_u32).to_le_bytes())?;
        file.write_all(&(self.width as i32).to_le_bytes())?;
        file.write_all(&(-(self.height as i32)).to_le_bytes())?;
        file.write_all(&(1_u16).to_le_bytes())?;
        file.write_all(&(24_u16).to_le_bytes())?;
        file.write_all(&[0; 4])?;
        file.write_all(&(pixel_bytes as u32).to_le_bytes())?;
        file.write_all(&[0; 16])?;
        let padding = vec![0; row_stride - self.width as usize * 3];
        for row in 0..self.height {
            let start = row as usize * self.width as usize * 4;
            for pixel in self.pixels[start..start + self.width as usize * 4]
                .as_chunks::<4>()
                .0
                .iter()
            {
                file.write_all(&[pixel[2], pixel[1], pixel[0]])?;
            }
            file.write_all(&padding)?;
        }
        Ok(())
    }

    // a see-through surface keeps its alpha, its premultiplied pixels made straight as png
    // stores them
    pub fn write_png(&self, path: &Path) -> io::Result<()> {
        let channels = if self.opaque { 3 } else { 4 };
        let pixel_count = self.width as usize * self.height as usize;
        let mut bytes = vec![0u8; pixel_count * channels];
        let src_pixels = &self.pixels[..pixel_count * 4];
        if self.opaque {
            for (dst, pixel) in bytes
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(src_pixels.as_chunks::<4>().0.iter())
            {
                *dst = [pixel[0], pixel[1], pixel[2]];
            }
        } else {
            for (dst, pixel) in bytes
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src_pixels.as_chunks::<4>().0.iter())
            {
                let alpha = u32::from(pixel[3]);
                if alpha == 255 {
                    *dst = *pixel;
                } else if alpha == 0 {
                    *dst = [0, 0, 0, 0];
                } else {
                    let half = alpha / 2;
                    *dst = [
                        ((u32::from(pixel[0]) * 255 + half) / alpha).min(255) as u8,
                        ((u32::from(pixel[1]) * 255 + half) / alpha).min(255) as u8,
                        ((u32::from(pixel[2]) * 255 + half) / alpha).min(255) as u8,
                        pixel[3],
                    ];
                }
            }
        }
        std::fs::write(path, encode_png(self.width, self.height, channels, &bytes))
    }

    // a copy with each viewport rectangle filled over it, numbered anew so it uploads whole
    pub(crate) fn overlaid(&self, fills: &[([f32; 4], Color)]) -> Self {
        let mut canvas = self.flattened();
        for ([left, top, right, bottom], color) in fills {
            canvas.fill_rect(*left, *top, right - left, bottom - top, *color);
        }
        canvas
    }

    // a copy with an opaque canvas of the same scale laid over it, its corner at a layout point
    pub(crate) fn stamped(&self, over: &Self, x: f32, y: f32) -> Self {
        let mut canvas = self.flattened();
        let at = |point: f32, limit: u32| ((point * self.scale).round().max(0.0) as u32).min(limit);
        let (left, top) = (at(x, self.width), at(y, self.height));
        let columns = over.width.min(self.width - left) as usize * 4;
        for row in 0..over.height.min(self.height - top) {
            let from = (row * over.width) as usize * 4;
            let to = ((top + row) * self.width + left) as usize * 4;
            canvas.pixels[to..to + columns].copy_from_slice(&over.pixels[from..from + columns]);
        }
        canvas
    }

    fn fill_rect(&mut self, x: f32, y: f32, width: f32, height: f32, color: Color) {
        self.fill_snapped(x, y, width, height, color, [0, self.width, 0, self.height]);
    }

    // the device pixels a rect covers once its edges snap to the nearest device pixel, as
    // browsers snap boxes, so a 1px border at a fractional offset stays one pixel and
    // neighbouring boxes neither overlap nor gap; then only those inside `within`
    fn fill_snapped(
        &mut self,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        color: Color,
        within: [u32; 4],
    ) {
        if width <= 0.0 || height <= 0.0 || color.alpha == 0 {
            return;
        }
        let (x, y, width, height) = (
            (x - self.shift.0) * self.scale,
            (y - self.shift.1) * self.scale,
            width * self.scale,
            height * self.scale,
        );
        let (left, right) = snap_span(x, width, self.width);
        let (top, bottom) = snap_span(y, height, self.height);
        let (left, right) = (left.max(within[0]), right.min(within[1]));
        let (top, bottom) = (top.max(within[2]), bottom.min(within[3]));
        self.fill_pixels([left, top, right, bottom], color);
    }

    fn fill_pixels(&mut self, bounds: [u32; 4], color: Color) {
        let [left, top, right, bottom] = self.within_masks(bounds);
        if right <= left || bottom <= top {
            return;
        }
        let stride = self.width as usize * 4;
        if self.masks_cover_rect(left, top, right, bottom) {
            for pixel_y in top..bottom {
                let start = pixel_y as usize * stride + left as usize * 4;
                let end = pixel_y as usize * stride + right as usize * 4;
                fill_solid_span(&mut self.pixels[start..end], color);
            }
            return;
        }
        for pixel_y in top..bottom {
            let unmasked = self.masks_whole_run(pixel_y as f32 + 0.5, left..right);
            for pixel_x in left..unmasked.start {
                self.blend_pixel(pixel_x, pixel_y, color);
            }
            if !unmasked.is_empty() {
                let start = pixel_y as usize * stride + unmasked.start as usize * 4;
                let end = pixel_y as usize * stride + unmasked.end as usize * 4;
                fill_solid_span(&mut self.pixels[start..end], color);
            }
            for pixel_x in unmasked.end..right {
                self.blend_pixel(pixel_x, pixel_y, color);
            }
        }
    }

    fn fill_rect_clipped(
        &mut self,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        color: Color,
        clip: crate::layout::Rect,
    ) {
        // the rect snaps whole before the clip cuts it, so a sliver the clip leaves of a box
        // never grows into a row the box does not cover
        let edge = |at: f32, shift: f32, limit: u32| {
            let device = layout_units((at - shift) * self.scale);
            device.round().clamp(0.0, limit as f32) as u32
        };
        let within = [
            edge(clip.x, self.shift.0, self.width),
            edge(clip.x + clip.width, self.shift.0, self.width),
            edge(clip.y, self.shift.1, self.height),
            edge(clip.y + clip.height, self.shift.1, self.height),
        ];
        self.fill_snapped(x, y, width, height, color, within);
    }

    // a rectangle in a box that is drawn scaled, which covers the pixels along its edges in part
    fn fill_rect_between_pixels(&mut self, shape: Shape, color: Color, clip: Option<Rect>) {
        let device = self.device_shape(shape);
        let clip = clip.map(|clip| self.device_shape(Shape::square(clip)));
        let (end_x, end_y) = (device.x + device.width, device.y + device.height);
        let pixel = |at: f32, limit: u32| at.clamp(0.0, limit as f32) as u32;
        let touched = [
            pixel(device.x.floor(), self.width),
            pixel(device.y.floor(), self.height),
            pixel(end_x.ceil(), self.width),
            pixel(end_y.ceil(), self.height),
        ];
        let [left, top, right, bottom] = narrow(touched, clip);
        let whole = |start: f32, end: f32, within: std::ops::Range<u32>| {
            let start =
                (start.ceil().max(0.0) as u32).clamp(within.start, within.end.max(within.start));
            start..(end.floor().max(0.0) as u32).clamp(start, within.end.max(start))
        };
        let columns = whole(device.x, end_x, left..right);
        let rows = whole(device.y, end_y, top..bottom);
        self.fill_pixels([columns.start, rows.start, columns.end, rows.end], color);
        let share = |at: u32, start: f32, end: f32| {
            ((at as f32 + 1.0).min(end) - (at as f32).max(start)).clamp(0.0, 1.0)
        };
        for pixel_y in top..bottom {
            let down = share(pixel_y, device.y, end_y);
            let filled = if rows.contains(&pixel_y) {
                columns.clone()
            } else {
                left..left
            };
            for pixel_x in (left..filled.start).chain(filled.end..right) {
                let coverage = down * share(pixel_x, device.x, end_x);
                if coverage > 0.0 {
                    self.blend_pixel(pixel_x, pixel_y, color.scale_alpha(coverage));
                }
            }
        }
    }

    // fast per-run glyph blit with clip bounds and gamma table hoisted outside the glyph loop
    #[allow(clippy::too_many_arguments)]
    fn blend_coverage_prepared(
        &mut self,
        x: i32,
        y: i32,
        glyph: &crate::font::GlyphBitmap,
        color: Color,
        clip: Option<crate::layout::Rect>,
        bounds: (i32, i32, i32, i32),
        gamma: &[u8; 256],
        subpixel_tables: Option<[&[u8; 256]; 3]>,
        lcd: bool,
        no_planes: bool,
        no_masks: bool,
    ) {
        if glyph.subpixels && lcd && self.opaque && no_planes {
            if let Some(tables) = subpixel_tables {
                self.blend_subpixels_prepared(x, y, glyph, color, bounds, tables, no_masks);
            } else {
                self.blend_subpixels(x, y, glyph, color, clip);
            }
            return;
        }
        if !no_planes && glyph.subpixels && lcd && self.opaque {
            self.blend_coverage(x, y, glyph, color, clip, lcd);
            return;
        }
        let (min_x, max_x, min_y, max_y) = bounds;
        let row_start = (min_y - y).clamp(0, glyph.height as i32) as usize;
        let row_end = (max_y - y).clamp(0, glyph.height as i32) as usize;
        let col_start = (min_x - x).clamp(0, glyph.width as i32) as usize;
        let col_end = (max_x - x).clamp(0, glyph.width as i32) as usize;
        if row_start >= row_end || col_start >= col_end {
            return;
        }
        let unmasked = no_masks
            || self.masks_cover_rect(
                (x + col_start as i32) as u32,
                (y + row_start as i32) as u32,
                (x + col_end as i32) as u32,
                (y + row_end as i32) as u32,
            );
        if unmasked && !glyph.subpixels {
            let stride = self.width as usize * 4;
            let dst_left = (x + col_start as i32) as usize;
            let dst_right = (x + col_end as i32) as usize;
            let src_rgb = u64::from(color.red)
                | (u64::from(color.blue) << 16)
                | (u64::from(color.green) << 32)
                | (255_u64 << 48);
            let solid = [color.red, color.green, color.blue, 255];
            if color.alpha == 255 {
                for row in row_start..row_end {
                    let pixel_y = (y + row as i32) as usize;
                    let row_pixels = &mut self.pixels[pixel_y * stride..(pixel_y + 1) * stride];
                    let dst_row = &mut row_pixels.as_chunks_mut::<4>().0[dst_left..dst_right];
                    let glyph_row = row * glyph.width;
                    let src_row = &glyph.coverage[glyph_row + col_start..glyph_row + col_end];
                    for (pixel, &raw) in dst_row.iter_mut().zip(src_row.iter()) {
                        if raw == 0 {
                            continue;
                        }
                        let coverage = gamma[usize::from(raw)];
                        if coverage == 255 {
                            *pixel = solid;
                        } else if coverage != 0 {
                            let a = u64::from(coverage);
                            blend_rgba_premul(pixel, src_rgb * a, 255 - a);
                        }
                    }
                }
            } else {
                let color_alpha = u16::from(color.alpha);
                for row in row_start..row_end {
                    let pixel_y = (y + row as i32) as usize;
                    let row_pixels = &mut self.pixels[pixel_y * stride..(pixel_y + 1) * stride];
                    let dst_row = &mut row_pixels.as_chunks_mut::<4>().0[dst_left..dst_right];
                    let glyph_row = row * glyph.width;
                    let src_row = &glyph.coverage[glyph_row + col_start..glyph_row + col_end];
                    for (pixel, &raw) in dst_row.iter_mut().zip(src_row.iter()) {
                        if raw == 0 {
                            continue;
                        }
                        let coverage = gamma[usize::from(raw)];
                        if coverage != 0 {
                            let prod = color_alpha * u16::from(coverage);
                            let alpha = ((prod + 1 + (prod >> 8)) >> 8) as u8;
                            if alpha == 255 {
                                *pixel = solid;
                            } else if alpha != 0 {
                                let a = u64::from(alpha);
                                blend_rgba_premul(pixel, src_rgb * a, 255 - a);
                            }
                        }
                    }
                }
            }
            return;
        }
        self.blend_coverage(x, y, glyph, color, clip, lcd);
    }

    // device-space glyph blit, the coverage bitmap is already rasterized at this scale;
    // subpixel coverage blends per channel on an opaque surface when `lcd` allows it, as skia's
    // lcd16 blit does, and is averaged to one coverage elsewhere
    fn blend_coverage(
        &mut self,
        x: i32,
        y: i32,
        glyph: &crate::font::GlyphBitmap,
        color: Color,
        clip: Option<crate::layout::Rect>,
        lcd: bool,
    ) {
        if color.alpha == 0 {
            return;
        }
        // a glyph over a plane blends over transparent pixels, which subpixel blending cannot
        let over_plane = self.planes().iter().any(|plane| {
            overlaps(
                plane.bounds,
                [
                    x.max(0) as u32,
                    y.max(0) as u32,
                    (x + glyph.width as i32).max(0) as u32,
                    (y + glyph.height as i32).max(0) as u32,
                ],
            )
        });
        if glyph.subpixels && lcd && self.opaque && !over_plane {
            self.blend_subpixels(x, y, glyph, color, clip);
            return;
        }
        let (min_x, max_x, min_y, max_y) = glyph_bounds(self.width, self.height, clip);
        let row_start = (min_y - y).clamp(0, glyph.height as i32) as usize;
        let row_end = (max_y - y).clamp(0, glyph.height as i32) as usize;
        let col_start = (min_x - x).clamp(0, glyph.width as i32) as usize;
        let col_end = (max_x - x).clamp(0, glyph.width as i32) as usize;
        if row_start >= row_end || col_start >= col_end {
            return;
        }
        let unmasked = self.masks_cover_rect(
            (x + col_start as i32) as u32,
            (y + row_start as i32) as u32,
            (x + col_end as i32) as u32,
            (y + row_end as i32) as u32,
        );
        let gamma = text_gamma_table(color);
        let coverage_at = |index: usize| {
            if glyph.subpixels {
                let [red, green, blue] =
                    [0, 1, 2].map(|at| u16::from(glyph.coverage[index * 3 + at]));
                ((red + green + blue) / 3) as u8
            } else {
                glyph.coverage[index]
            }
        };
        if unmasked {
            let stride = self.width as usize * 4;
            let dst_left = (x + col_start as i32) as usize;
            let dst_right = (x + col_end as i32) as usize;
            let opaque_color = color.alpha == 255;
            let color_alpha = u16::from(color.alpha);
            if !glyph.subpixels {
                let src_rgb = u64::from(color.red)
                    | (u64::from(color.blue) << 16)
                    | (u64::from(color.green) << 32)
                    | (255_u64 << 48);
                let solid = [color.red, color.green, color.blue, 255];
                for row in row_start..row_end {
                    let pixel_y = (y + row as i32) as usize;
                    let row_pixels = &mut self.pixels[pixel_y * stride..(pixel_y + 1) * stride];
                    let dst_row = &mut row_pixels.as_chunks_mut::<4>().0[dst_left..dst_right];
                    let glyph_row = row * glyph.width;
                    let src_row = &glyph.coverage[glyph_row + col_start..glyph_row + col_end];
                    if opaque_color {
                        for (pixel, &raw) in dst_row.iter_mut().zip(src_row.iter()) {
                            if raw == 0 {
                                continue;
                            }
                            let coverage = gamma[usize::from(raw)];
                            if coverage == 255 {
                                *pixel = solid;
                            } else if coverage != 0 {
                                let a = u64::from(coverage);
                                blend_rgba_premul(pixel, src_rgb * a, 255 - a);
                            }
                        }
                    } else {
                        for (pixel, &raw) in dst_row.iter_mut().zip(src_row.iter()) {
                            if raw == 0 {
                                continue;
                            }
                            let coverage = gamma[usize::from(raw)];
                            if coverage != 0 {
                                let prod = color_alpha * u16::from(coverage);
                                let alpha = ((prod + 1 + (prod >> 8)) >> 8) as u8;
                                if alpha == 255 {
                                    *pixel = solid;
                                } else if alpha != 0 {
                                    let a = u64::from(alpha);
                                    blend_rgba_premul(pixel, src_rgb * a, 255 - a);
                                }
                            }
                        }
                    }
                }
                return;
            }
            for row in row_start..row_end {
                let pixel_y = (y + row as i32) as usize;
                let row_pixels = &mut self.pixels[pixel_y * stride..(pixel_y + 1) * stride];
                let pixels = row_pixels.as_chunks_mut::<4>().0;
                let glyph_row = row * glyph.width;
                for column in col_start..col_end {
                    let coverage = gamma[usize::from(coverage_at(glyph_row + column))];
                    if coverage == 0 {
                        continue;
                    }
                    let prod = color_alpha * u16::from(coverage);
                    let alpha = ((prod + 1 + (prod >> 8)) >> 8) as u8;
                    blend_rgba(
                        &mut pixels[(x + column as i32) as usize],
                        Color { alpha, ..color },
                    );
                }
            }
            return;
        }
        for row in row_start..row_end {
            let pixel_y = (y + row as i32) as u32;
            let glyph_row = row * glyph.width;
            for column in col_start..col_end {
                let coverage = gamma[usize::from(coverage_at(glyph_row + column))];
                if coverage == 0 {
                    continue;
                }
                let alpha = u32::from(color.alpha) * u32::from(coverage) / 255;
                self.blend_pixel(
                    (x + column as i32) as u32,
                    pixel_y,
                    Color {
                        alpha: alpha as u8,
                        ..color
                    },
                );
            }
        }
    }

    // skia's blend of an lcd16 mask: each channel's corrected coverage kept to five bits and
    // scaled to 32, then the source colour mixed into the destination channel by channel
    fn blend_subpixels(
        &mut self,
        x: i32,
        y: i32,
        glyph: &crate::font::GlyphBitmap,
        color: Color,
        clip: Option<crate::layout::Rect>,
    ) {
        let bounds = glyph_bounds(self.width, self.height, clip);
        let tables = subpixel_masks(color);
        let no_masks = self.masks.is_empty();
        self.blend_subpixels_prepared(x, y, glyph, color, bounds, tables, no_masks);
    }

    #[allow(clippy::too_many_arguments)]
    fn blend_subpixels_prepared(
        &mut self,
        x: i32,
        y: i32,
        glyph: &crate::font::GlyphBitmap,
        color: Color,
        bounds: (i32, i32, i32, i32),
        tables: [&[u8; 256]; 3],
        no_masks: bool,
    ) {
        let (min_x, max_x, min_y, max_y) = bounds;
        let row_start = (min_y - y).clamp(0, glyph.height as i32) as usize;
        let row_end = (max_y - y).clamp(0, glyph.height as i32) as usize;
        let col_start = (min_x - x).clamp(0, glyph.width as i32) as usize;
        let col_end = (max_x - x).clamp(0, glyph.width as i32) as usize;
        if row_start >= row_end || col_start >= col_end {
            return;
        }
        let unmasked = no_masks
            || self.masks_cover_rect(
                (x + col_start as i32) as u32,
                (y + row_start as i32) as u32,
                (x + col_end as i32) as u32,
                (y + row_end as i32) as u32,
            );
        let source = [color.red, color.green, color.blue];
        let stride = self.width as usize * 4;
        for row in row_start..row_end {
            let pixel_y = (y + row as i32) as usize;
            let glyph_row = row * glyph.width;
            let src_row = glyph.coverage[(glyph_row + col_start) * 3..(glyph_row + col_end) * 3]
                .as_chunks::<3>()
                .0;
            let left = (x + col_start as i32) as usize;
            if unmasked {
                let start = pixel_y * stride + left * 4;
                let dst_row = self.pixels[start..start + src_row.len() * 4]
                    .as_chunks_mut::<4>()
                    .0;
                for (dst, &coverage) in dst_row.iter_mut().zip(src_row) {
                    blend_lcd(dst, source, coverage, tables, color.alpha);
                }
            } else {
                for (i, &coverage) in src_row.iter().enumerate() {
                    let px = left + i;
                    let alpha = color
                        .scale_alpha(self.mask_at(px as u32, pixel_y as u32))
                        .alpha;
                    let start = pixel_y * stride + px * 4;
                    blend_lcd(
                        &mut self.pixels[start..start + 4],
                        source,
                        coverage,
                        tables,
                        alpha,
                    );
                }
            }
        }
    }

    // a colour glyph's own pixels faded by the text colour's opacity, or its shape in the text
    // colour for a silhouette
    fn blend_color_glyph(
        &mut self,
        x: i32,
        y: i32,
        glyph: &crate::color_glyph::ColorGlyph,
        text: Color,
        silhouette: bool,
        clip: Option<crate::layout::Rect>,
    ) {
        for row in 0..glyph.height {
            let pixel_y = y + row as i32;
            if pixel_y < 0 || pixel_y as u32 >= self.height {
                continue;
            }
            for column in 0..glyph.width {
                let pixel_x = x + column as i32;
                if pixel_x < 0 || pixel_x as u32 >= self.width {
                    continue;
                }
                let color = glyph.pixels[row * glyph.width + column];
                if color.alpha == 0 {
                    continue;
                }
                if let Some(clip) = clip {
                    let inside = (pixel_x as f32) >= clip.x.floor()
                        && (pixel_x as f32) < (clip.x + clip.width).ceil()
                        && (pixel_y as f32) >= clip.y.floor()
                        && (pixel_y as f32) < (clip.y + clip.height).ceil();
                    if !inside {
                        continue;
                    }
                }
                let alpha = u32::from(color.alpha) * u32::from(text.alpha) / 255;
                let base = if silhouette { text } else { color };
                self.blend_pixel(
                    pixel_x as u32,
                    pixel_y as u32,
                    Color {
                        alpha: alpha as u8,
                        ..base
                    },
                );
            }
        }
    }

    // signed distance coverage gives antialiased corners without a second pass
    fn fill_shape(&mut self, shape: Shape, paint: &Paint, clip: Option<Rect>) {
        if shape.width <= 0.0 || shape.height <= 0.0 {
            return;
        }
        // a square edged solid fill is the common case, and the rect path is much cheaper
        if shape.is_square()
            && let Paint::Solid(color) = paint
        {
            if self.grid.is_some() {
                return self.fill_rect_between_pixels(shape, *color, clip);
            }
            match clip {
                Some(clip) => self.fill_rect_clipped(
                    shape.x,
                    shape.y,
                    shape.width,
                    shape.height,
                    *color,
                    clip,
                ),
                None => self.fill_rect(shape.x, shape.y, shape.width, shape.height, *color),
            }
            return;
        }
        let _profile = crate::profile::scope("paint: shape");
        let device = self.device_shape(shape);
        let clip = clip.map(|clip| self.device_shape(Shape::square(clip)));
        let left = device.x.floor().max(0.0) as u32;
        let top = device.y.floor().max(0.0) as u32;
        let right = (device.x + device.width)
            .ceil()
            .clamp(0.0, self.width as f32) as u32;
        let bottom = (device.y + device.height)
            .ceil()
            .clamp(0.0, self.height as f32) as u32;
        let [left, top, right, bottom] = narrow([left, top, right, bottom], clip);
        let [left, top, right, bottom] = self.within_masks([left, top, right, bottom]);
        let (left, right) = (left.min(self.width), right.min(self.width));
        let (top, bottom) = (top.min(self.height), bottom.min(self.height));
        if left >= right || top >= bottom {
            return;
        }
        let unmasked_all = self.masks_cover_rect(left, top, right, bottom);
        let stride = self.width as usize * 4;
        let steady = paint.steady();
        let ramp_setup = match (paint, steady) {
            (Paint::Ramp(ramp), Steady::Nowhere) => {
                let (first, last) = (ramp.stops[0].0, ramp.stops[ramp.stops.len() - 1].0);
                let before_first = premul_to_color(ramp.stops[0].1);
                let at_or_after_last = premul_to_color(ramp.stops[ramp.stops.len() - 1].1);
                Some((ramp, first, last, before_first, at_or_after_last))
            }
            _ => None,
        };
        let mut ramp_table: Option<Option<&RampTable>> = None;
        let mut columns: Option<DownColumns> = None;
        let whole_all = device.contains_whole_rect(left, top, right, bottom);
        // rows clear of all four corner curves and half a pixel inside top/bottom share one whole_run
        let (straight_top, straight_bot, straight_whole) = if whole_all {
            (0.0, 0.0, None)
        } else {
            let top_corner = device.radii[0].1.max(device.radii[1].1).min(device.height);
            let bot_corner = device.radii[2].1.max(device.radii[3].1).min(device.height);
            let st = device.y + top_corner.max(0.5);
            let sb = device.y + device.height - bot_corner.max(0.5);
            if st < sb {
                (st, sb, Some(device.whole_run((st + sb) * 0.5, left..right)))
            } else {
                (0.0, 0.0, None)
            }
        };
        if matches!(steady, Steady::DownColumns) && unmasked_all && paint.covers_all_rows() {
            if whole_all {
                let cols = DownColumns::build(
                    paint,
                    left..right,
                    top as f32 + 0.5,
                    (bottom - top) as usize,
                );
                cols.paint_unmasked_rows(self, top..bottom, left..right, left..right, stride);
                return;
            }
            if let Some(ref straight) = straight_whole {
                let sy0 = ((straight_top - 0.5).ceil().max(top as f32) as u32).min(bottom);
                let sy1 =
                    ((straight_bot - 0.5).floor() + 1.0).clamp(sy0 as f32, bottom as f32) as u32;
                if sy1.saturating_sub(sy0) >= 3 {
                    let cols = DownColumns::build(
                        paint,
                        left..right,
                        top as f32 + 0.5,
                        (bottom - top) as usize,
                    );
                    for pixel_y in (top..sy0).chain(sy1..bottom) {
                        let row = pixel_y as f32 + 0.5;
                        let (touched, whole) = device.runs(row, left..right);
                        if whole.start > touched.start || whole.end < touched.end {
                            let row_pixels = &mut self.pixels
                                [pixel_y as usize * stride..(pixel_y as usize + 1) * stride];
                            let pixels = row_pixels.as_chunks_mut::<4>().0;
                            for pixel_x in
                                (touched.start..whole.start).chain(whole.end..touched.end)
                            {
                                let center = (pixel_x as f32 + 0.5, row);
                                let coverage = device.coverage(center);
                                if coverage <= 0.0 {
                                    continue;
                                }
                                let color = paint.pixel_color(steady, center);
                                if color.alpha == 0 {
                                    continue;
                                }
                                blend_rgba(
                                    &mut pixels[pixel_x as usize],
                                    color.scale_alpha(coverage.min(1.0)),
                                );
                            }
                        }
                        cols.paint_row(self, pixel_y, row, left..right, whole, true, stride);
                    }
                    if straight.start > left || straight.end < right {
                        for pixel_y in sy0..sy1 {
                            let row = pixel_y as f32 + 0.5;
                            let row_pixels = &mut self.pixels
                                [pixel_y as usize * stride..(pixel_y as usize + 1) * stride];
                            let pixels = row_pixels.as_chunks_mut::<4>().0;
                            for pixel_x in (left..straight.start).chain(straight.end..right) {
                                let center = (pixel_x as f32 + 0.5, row);
                                let coverage = device.coverage(center);
                                if coverage <= 0.0 {
                                    continue;
                                }
                                let color = paint.pixel_color(steady, center);
                                if color.alpha == 0 {
                                    continue;
                                }
                                blend_rgba(
                                    &mut pixels[pixel_x as usize],
                                    color.scale_alpha(coverage.min(1.0)),
                                );
                            }
                        }
                    }
                    cols.paint_unmasked_rows(self, sy0..sy1, straight.clone(), left..right, stride);
                    return;
                }
            }
        }
        for pixel_y in top..bottom {
            let row = pixel_y as f32 + 0.5;
            // most of a row lies whole inside the shape, where only the paint is asked for
            let (touched, whole) = if whole_all {
                (left..right, left..right)
            } else if let Some(ref straight) = straight_whole
                && row >= straight_top
                && row <= straight_bot
            {
                (left..right, straight.clone())
            } else {
                device.runs(row, left..right)
            };
            if whole.start > touched.start || whole.end < touched.end {
                if unmasked_all {
                    let row_pixels = &mut self.pixels
                        [pixel_y as usize * stride..(pixel_y as usize + 1) * stride];
                    let pixels = row_pixels.as_chunks_mut::<4>().0;
                    for pixel_x in (touched.start..whole.start).chain(whole.end..touched.end) {
                        let center = (pixel_x as f32 + 0.5, row);
                        let coverage = device.coverage(center);
                        if coverage <= 0.0 {
                            continue;
                        }
                        let color = paint.pixel_color(steady, center);
                        if color.alpha == 0 {
                            continue;
                        }
                        blend_rgba(
                            &mut pixels[pixel_x as usize],
                            color.scale_alpha(coverage.min(1.0)),
                        );
                    }
                } else {
                    for pixel_x in (touched.start..whole.start).chain(whole.end..touched.end) {
                        let center = (pixel_x as f32 + 0.5, row);
                        let coverage = device.coverage(center);
                        if coverage <= 0.0 {
                            continue;
                        }
                        let color = paint.pixel_color(steady, center);
                        if color.alpha == 0 {
                            continue;
                        }
                        self.blend_pixel(pixel_x, pixel_y, color.scale_alpha(coverage.min(1.0)));
                    }
                }
            }
            let color_at = |pixel_x: u32| paint.color_at((pixel_x as f32 + 0.5, row));
            match steady {
                // the row is one color between the first and the last pixel its tile covers
                Steady::AlongRows => {
                    if whole.is_empty() {
                        continue;
                    }
                    let (drawn, color) = match paint {
                        Paint::Solid(color) => {
                            if color.alpha == 0 {
                                continue;
                            }
                            (whole, *color)
                        }
                        Paint::Ramp(ramp) => {
                            let drawn = if ramp.repeat.0 {
                                whole
                            } else {
                                let lo = (ramp.corner.0 - 0.5)
                                    .floor()
                                    .clamp(whole.start as f32, whole.end as f32)
                                    as u32;
                                let hi = (ramp.corner.0 + ramp.size.0 * ramp.scale - 0.5)
                                    .ceil()
                                    .clamp(whole.start as f32, whole.end as f32)
                                    as u32;
                                let mut start =
                                    lo.saturating_sub(1).max(whole.start).min(whole.end);
                                let mut end = hi.saturating_add(2).min(whole.end);
                                let inside = |pixel: u32| {
                                    (0.0..ramp.size.0).contains(
                                        &((pixel as f32 + 0.5 - ramp.corner.0) / ramp.scale),
                                    )
                                };
                                while start < end && !inside(start) {
                                    start += 1;
                                }
                                while end > start && !inside(end - 1) {
                                    end -= 1;
                                }
                                start..end
                            };
                            if drawn.is_empty() {
                                continue;
                            }
                            let color = color_at(drawn.start);
                            if color.alpha == 0 {
                                continue;
                            }
                            (drawn, color)
                        }
                    };
                    let at = pixel_y as usize * stride;
                    if unmasked_all {
                        let run = at + drawn.start as usize * 4..at + drawn.end as usize * 4;
                        fill_solid_span(&mut self.pixels[run], color);
                    } else {
                        let unmasked = self.masks_whole_run(row, drawn.clone());
                        for pixel_x in drawn.start..unmasked.start {
                            self.blend_pixel(pixel_x, pixel_y, color);
                        }
                        if !unmasked.is_empty() {
                            let run =
                                at + unmasked.start as usize * 4..at + unmasked.end as usize * 4;
                            fill_solid_span(&mut self.pixels[run], color);
                        }
                        for pixel_x in unmasked.end..drawn.end {
                            self.blend_pixel(pixel_x, pixel_y, color);
                        }
                    }
                }
                // every row its tile covers repeats the first such row
                Steady::DownColumns => {
                    if !paint.covers_row(row) {
                        continue;
                    }
                    let cols = columns.get_or_insert_with(|| {
                        DownColumns::build(paint, left..right, row, (bottom - pixel_y) as usize)
                    });
                    cols.paint_row(self, pixel_y, row, left..right, whole, unmasked_all, stride);
                }
                Steady::Nowhere => {
                    if whole.is_empty() {
                        continue;
                    }
                    let unmasked = if unmasked_all {
                        whole.clone()
                    } else {
                        self.masks_whole_run(row, whole.clone())
                    };
                    for pixel_x in (whole.start..unmasked.start).chain(unmasked.end..whole.end) {
                        let color = paint.pixel_color(steady, (pixel_x as f32 + 0.5, row));
                        if color.alpha != 0 {
                            self.blend_pixel(pixel_x, pixel_y, color);
                        }
                    }
                    if unmasked.is_empty() {
                        continue;
                    }
                    if let Some((ramp, first, last, before_first, at_or_after_last)) = ramp_setup
                        && !ramp.repeating
                        && (unmasked.start as f32 + 0.5 - ramp.corner.0) / ramp.scale >= 0.0
                        && ((unmasked.end - 1) as f32 + 0.5 - ramp.corner.0) / ramp.scale
                            < ramp.size.0
                    {
                        let mut y = (row - ramp.corner.1) / ramp.scale;
                        if ramp.repeat.1 {
                            y = y.rem_euclid(ramp.size.1);
                        } else if !(0.0..ramp.size.1).contains(&y) {
                            continue;
                        }
                        let row_pixels = &mut self.pixels
                            [pixel_y as usize * stride..(pixel_y as usize + 1) * stride];
                        match ramp.shape {
                            RampShape::Conic(center, from) => {
                                let table = *ramp_table.get_or_insert_with(|| {
                                    ramp.table
                                        .get_or_init(|| RampTable::new(ramp).map(Box::new))
                                        .as_deref()
                                });
                                let pixels = &mut row_pixels.as_chunks_mut::<4>().0
                                    [unmasked.start as usize..unmasked.end as usize];
                                for (pixel_x, pixel) in (unmasked.start..).zip(pixels) {
                                    let x = (pixel_x as f32 + 0.5 - ramp.corner.0) / ramp.scale;
                                    let color = ramp.lookup_non_repeating(
                                        conic_offset(x - center.0, y - center.1, from),
                                        table,
                                        first,
                                        last,
                                        before_first,
                                        at_or_after_last,
                                    );
                                    if color.alpha == 255 {
                                        *pixel = [color.red, color.green, color.blue, 255];
                                    } else if color.alpha != 0 {
                                        blend_rgba(pixel, color);
                                    }
                                }
                            }
                            RampShape::Radial(center, radii) => {
                                let dy = (y - center.1) / radii.1;
                                let dy2 = dy * dy;
                                // guard sqrt boundary by 1e-5 so rounding never disagrees with offset_at
                                let last_sq_hi = if last >= 0.0 {
                                    let hi = last + 1e-5;
                                    hi * hi
                                } else {
                                    -1.0
                                };
                                if last >= 0.0 && dy2 >= last_sq_hi {
                                    if at_or_after_last.alpha != 0 {
                                        let run =
                                            unmasked.start as usize * 4..unmasked.end as usize * 4;
                                        fill_solid_span(&mut row_pixels[run], at_or_after_last);
                                    }
                                    continue;
                                }
                                let active = if last >= 0.0 {
                                    let dx_span = (last_sq_hi - dy2).sqrt() * radii.0;
                                    let min_x = ((center.0 - dx_span) * ramp.scale + ramp.corner.0
                                        - 1.5)
                                        .floor();
                                    let max_x =
                                        ((center.0 + dx_span) * ramp.scale + ramp.corner.0 + 1.5)
                                            .ceil();
                                    let start = unmasked.start.max(min_x.max(0.0) as u32);
                                    let end = unmasked.end.min(max_x.max(0.0) as u32);
                                    let span = start..end.max(start);
                                    if at_or_after_last.alpha != 0 {
                                        if span.start > unmasked.start {
                                            let run = unmasked.start as usize * 4
                                                ..span.start as usize * 4;
                                            fill_solid_span(&mut row_pixels[run], at_or_after_last);
                                        }
                                        if span.end < unmasked.end {
                                            let run =
                                                span.end as usize * 4..unmasked.end as usize * 4;
                                            fill_solid_span(&mut row_pixels[run], at_or_after_last);
                                        }
                                    }
                                    span
                                } else {
                                    unmasked.clone()
                                };
                                if active.is_empty() {
                                    continue;
                                }
                                let table = *ramp_table.get_or_insert_with(|| {
                                    ramp.table
                                        .get_or_init(|| RampTable::new(ramp).map(Box::new))
                                        .as_deref()
                                });
                                let active_pixels = &mut row_pixels.as_chunks_mut::<4>().0
                                    [active.start as usize..active.end as usize];
                                let unit_scale = ramp.scale == 1.0;
                                if let Some(table) = table
                                    && table.valid.is_empty()
                                    && unit_scale
                                {
                                    let rgba = &table.rgba;
                                    let len = rgba.len();
                                    let steps_per = table.steps_per_offset;
                                    let corner_x = ramp.corner.0;
                                    let base_x = active.start;
                                    if at_or_after_last.alpha == 0
                                        && first <= 0.0
                                        && last >= 0.0
                                        && !table.premul.is_empty()
                                    {
                                        let Some(last_vis) = table.last_vis_step else {
                                            continue;
                                        };
                                        let vis_last =
                                            (first + (last_vis + 1) as f32 / steps_per).min(last);
                                        let vis_sq_hi = {
                                            let hi = vis_last + 1e-4;
                                            (hi * hi).min(last_sq_hi)
                                        };
                                        if dy2 >= vis_sq_hi {
                                            continue;
                                        }
                                        let vis_dx = (vis_sq_hi - dy2).sqrt() * radii.0;
                                        let vstart = active.start.max(
                                            ((center.0 - vis_dx) + corner_x - 1.5).floor().max(0.0)
                                                as u32,
                                        );
                                        let vend = active.end.min(
                                            ((center.0 + vis_dx) + corner_x + 1.5).ceil().max(0.0)
                                                as u32,
                                        );
                                        if vstart >= vend {
                                            continue;
                                        }
                                        let vslice = &mut active_pixels
                                            [(vstart - base_x) as usize..(vend - base_x) as usize];
                                        let premul = &table.premul;
                                        if vslice.len() >= 16
                                            && table.distinct_runs.saturating_mul(4) <= premul.len()
                                        {
                                            let mid_x =
                                                ((center.0 + corner_x - 0.5).ceil().max(0.0)
                                                    as u32)
                                                    .clamp(vstart, vend);
                                            let split = (mid_x - vstart) as usize;
                                            let (left_px, right_px) = vslice.split_at_mut(split);
                                            fill_radial_premul_half(
                                                left_px, vstart, false, ramp, table, corner_x,
                                                center.0, radii.0, dy2, vis_sq_hi, first, last,
                                            );
                                            fill_radial_premul_half(
                                                right_px, mid_x, true, ramp, table, corner_x,
                                                center.0, radii.0, dy2, vis_sq_hi, first, last,
                                            );
                                        } else {
                                            for (i, pixel) in vslice.iter_mut().enumerate() {
                                                let px = vstart + i as u32;
                                                let x = px as f32 + 0.5 - corner_x;
                                                let dx = (x - center.0) / radii.0;
                                                let d2 = dx * dx + dy2;
                                                if d2 >= vis_sq_hi {
                                                    continue;
                                                }
                                                let dist = d2.sqrt();
                                                if dist >= last {
                                                    continue;
                                                }
                                                let step =
                                                    ((dist - first) * steps_per) as u32 as usize;
                                                if let Some(entry) = premul.get(step) {
                                                    if entry.inv == 0 {
                                                        *pixel = entry.rgba;
                                                    } else if entry.inv < 255 {
                                                        blend_rgba_premul_biased(
                                                            pixel,
                                                            entry.premul_biased,
                                                            u64::from(entry.inv),
                                                        );
                                                    }
                                                } else {
                                                    let color = ramp.sample(dist);
                                                    if color.alpha == 255 {
                                                        *pixel = [
                                                            color.red,
                                                            color.green,
                                                            color.blue,
                                                            255,
                                                        ];
                                                    } else if color.alpha != 0 {
                                                        blend_rgba(pixel, color);
                                                    }
                                                }
                                            }
                                        }
                                        continue;
                                    }
                                    for (i, pixel) in active_pixels.iter_mut().enumerate() {
                                        let px = base_x + i as u32;
                                        let x = px as f32 + 0.5 - corner_x;
                                        let dx = (x - center.0) / radii.0;
                                        let d2 = dx * dx + dy2;
                                        let color = if last >= 0.0 && d2 >= last_sq_hi {
                                            at_or_after_last
                                        } else {
                                            let dist = d2.sqrt();
                                            if dist < first {
                                                before_first
                                            } else if dist >= last {
                                                at_or_after_last
                                            } else {
                                                let step = ((dist - first) * steps_per) as usize;
                                                if step < len {
                                                    let c = rgba[step];
                                                    Color {
                                                        red: c[0],
                                                        green: c[1],
                                                        blue: c[2],
                                                        alpha: c[3],
                                                    }
                                                } else {
                                                    ramp.sample(dist)
                                                }
                                            }
                                        };
                                        if color.alpha == 255 {
                                            *pixel = [color.red, color.green, color.blue, 255];
                                        } else if color.alpha != 0 {
                                            blend_rgba(pixel, color);
                                        }
                                    }
                                    continue;
                                }
                                let base_x = active.start;
                                for (i, pixel) in active_pixels.iter_mut().enumerate() {
                                    let px = base_x + i as u32;
                                    let x = if unit_scale {
                                        px as f32 + 0.5 - ramp.corner.0
                                    } else {
                                        (px as f32 + 0.5 - ramp.corner.0) / ramp.scale
                                    };
                                    let dx = (x - center.0) / radii.0;
                                    let d2 = dx * dx + dy2;
                                    let color = if last >= 0.0 && d2 >= last_sq_hi {
                                        at_or_after_last
                                    } else {
                                        ramp.lookup_non_repeating(
                                            d2.sqrt(),
                                            table,
                                            first,
                                            last,
                                            before_first,
                                            at_or_after_last,
                                        )
                                    };
                                    if color.alpha == 255 {
                                        *pixel = [color.red, color.green, color.blue, 255];
                                    } else if color.alpha != 0 {
                                        blend_rgba(pixel, color);
                                    }
                                }
                            }
                            RampShape::Linear(start, axis) => {
                                let y_term = (y - start.1) * axis.1;
                                let unit_scale = ramp.scale == 1.0;
                                let x0 = if unit_scale {
                                    unmasked.start as f32 + 0.5 - ramp.corner.0
                                } else {
                                    (unmasked.start as f32 + 0.5 - ramp.corner.0) / ramp.scale
                                };
                                let x1 = if unit_scale {
                                    (unmasked.end - 1) as f32 + 0.5 - ramp.corner.0
                                } else {
                                    ((unmasked.end - 1) as f32 + 0.5 - ramp.corner.0) / ramp.scale
                                };
                                let o0 = (x0 - start.0) * axis.0 + y_term;
                                let o1 = (x1 - start.0) * axis.0 + y_term;
                                if o0 < first && o1 < first {
                                    if before_first.alpha != 0 {
                                        let run =
                                            unmasked.start as usize * 4..unmasked.end as usize * 4;
                                        fill_solid_span(&mut row_pixels[run], before_first);
                                    }
                                    continue;
                                }
                                if o0 >= last && o1 >= last {
                                    if at_or_after_last.alpha != 0 {
                                        let run =
                                            unmasked.start as usize * 4..unmasked.end as usize * 4;
                                        fill_solid_span(&mut row_pixels[run], at_or_after_last);
                                    }
                                    continue;
                                }
                                let table = *ramp_table.get_or_insert_with(|| {
                                    ramp.table
                                        .get_or_init(|| RampTable::new(ramp).map(Box::new))
                                        .as_deref()
                                });
                                let inside_range =
                                    (first..last).contains(&o0) && (first..last).contains(&o1);
                                if let Some(table) = table
                                    && inside_range
                                {
                                    let step0 = ((o0 - first) * table.steps_per_offset) as usize;
                                    let step1 = ((o1 - first) * table.steps_per_offset) as usize;
                                    if step0 == step1
                                        && let Some(color) = table.get(step0)
                                    {
                                        if color.alpha != 0 {
                                            let run = unmasked.start as usize * 4
                                                ..unmasked.end as usize * 4;
                                            fill_solid_span(&mut row_pixels[run], color);
                                        }
                                        continue;
                                    }
                                    let unmasked_pixels = &mut row_pixels.as_chunks_mut::<4>().0
                                        [unmasked.start as usize..unmasked.end as usize];
                                    let steps_per = table.steps_per_offset;
                                    let len = table.rgba.len();
                                    if unit_scale && step0 < len && step1 < len {
                                        let lo_step = step0.min(step1);
                                        let hi_step = step0.max(step1);
                                        let row_all_valid = table.invalid_steps.is_empty()
                                            || table.invalid_steps.iter().all(|&bad| {
                                                let b = bad as usize;
                                                b < lo_step || b > hi_step
                                            });
                                        let rgba = &table.rgba;
                                        let last_idx = len - 1;
                                        let corner_x = ramp.corner.0;
                                        let start_x = start.0;
                                        let axis_x = axis.0;
                                        let base_x = unmasked.start;
                                        if table.all_opaque {
                                            if row_all_valid {
                                                let n = unmasked_pixels.len();
                                                if usize::from(table.run_end[lo_step]) >= hi_step {
                                                    let c = rgba[lo_step];
                                                    fill_solid_span(
                                                        unmasked_pixels.as_flattened_mut(),
                                                        Color {
                                                            red: c[0],
                                                            green: c[1],
                                                            blue: c[2],
                                                            alpha: 255,
                                                        },
                                                    );
                                                } else if axis_x != 0.0
                                                    && n >= 16
                                                    && (table.distinct_runs.saturating_mul(4)
                                                        <= len
                                                        || (hi_step - lo_step).saturating_mul(16)
                                                            < n)
                                                {
                                                    fill_linear_opaque_runs(
                                                        unmasked_pixels,
                                                        table,
                                                        base_x,
                                                        corner_x,
                                                        start_x,
                                                        axis_x,
                                                        y_term,
                                                        first,
                                                    );
                                                } else {
                                                    for (i, pixel) in
                                                        unmasked_pixels.iter_mut().enumerate()
                                                    {
                                                        let step = linear_step_at(
                                                            base_x + i as u32,
                                                            corner_x,
                                                            start_x,
                                                            axis_x,
                                                            y_term,
                                                            first,
                                                            steps_per,
                                                            last_idx,
                                                        );
                                                        *pixel = rgba[step];
                                                    }
                                                }
                                            } else {
                                                // all valid buckets in an all_opaque table have alpha == 255 while invalid ones hold 0
                                                for (i, pixel) in
                                                    unmasked_pixels.iter_mut().enumerate()
                                                {
                                                    let px = base_x + i as u32;
                                                    let x = px as f32 + 0.5 - corner_x;
                                                    let offset = (x - start_x) * axis_x + y_term;
                                                    let step = ((offset - first) * steps_per) as u32
                                                        as usize;
                                                    let c = rgba[step.min(last_idx)];
                                                    if c[3] != 0 {
                                                        *pixel = c;
                                                    } else {
                                                        let sc = ramp.sample(offset);
                                                        if sc.alpha == 255 {
                                                            *pixel =
                                                                [sc.red, sc.green, sc.blue, 255];
                                                        } else if sc.alpha != 0 {
                                                            blend_rgba(pixel, sc);
                                                        }
                                                    }
                                                }
                                            }
                                            continue;
                                        }
                                        if row_all_valid && !table.premul.is_empty() {
                                            let premul = &table.premul;
                                            let n = unmasked_pixels.len();
                                            if usize::from(table.run_end[lo_step]) >= hi_step {
                                                let entry = premul[lo_step];
                                                if entry.inv == 0 {
                                                    fill_solid_span(
                                                        unmasked_pixels.as_flattened_mut(),
                                                        Color {
                                                            red: entry.rgba[0],
                                                            green: entry.rgba[1],
                                                            blue: entry.rgba[2],
                                                            alpha: 255,
                                                        },
                                                    );
                                                } else if entry.inv < 255 {
                                                    fill_solid_span(
                                                        unmasked_pixels.as_flattened_mut(),
                                                        Color {
                                                            red: entry.rgba[0],
                                                            green: entry.rgba[1],
                                                            blue: entry.rgba[2],
                                                            alpha: entry.rgba[3],
                                                        },
                                                    );
                                                }
                                            } else if axis_x != 0.0
                                                && n >= 16
                                                && (table.distinct_runs.saturating_mul(4) <= len
                                                    || (hi_step - lo_step).saturating_mul(16) < n)
                                            {
                                                fill_linear_premul_runs(
                                                    unmasked_pixels,
                                                    table,
                                                    base_x,
                                                    corner_x,
                                                    start_x,
                                                    axis_x,
                                                    y_term,
                                                    first,
                                                );
                                            } else {
                                                for (i, pixel) in
                                                    unmasked_pixels.iter_mut().enumerate()
                                                {
                                                    let step = linear_step_at(
                                                        base_x + i as u32,
                                                        corner_x,
                                                        start_x,
                                                        axis_x,
                                                        y_term,
                                                        first,
                                                        steps_per,
                                                        last_idx,
                                                    );
                                                    let entry = premul[step];
                                                    if entry.inv == 0 {
                                                        *pixel = entry.rgba;
                                                    } else if entry.inv < 255 {
                                                        blend_rgba_premul_biased(
                                                            pixel,
                                                            entry.premul_biased,
                                                            u64::from(entry.inv),
                                                        );
                                                    }
                                                }
                                            }
                                            continue;
                                        }
                                    }
                                    let base_x = unmasked.start;
                                    for (i, pixel) in unmasked_pixels.iter_mut().enumerate() {
                                        let px = base_x + i as u32;
                                        let x = if unit_scale {
                                            px as f32 + 0.5 - ramp.corner.0
                                        } else {
                                            (px as f32 + 0.5 - ramp.corner.0) / ramp.scale
                                        };
                                        let offset = (x - start.0) * axis.0 + y_term;
                                        let step = ((offset - first) * steps_per) as usize;
                                        let color =
                                            table.get(step).unwrap_or_else(|| ramp.sample(offset));
                                        if color.alpha == 255 {
                                            *pixel = [color.red, color.green, color.blue, 255];
                                        } else if color.alpha != 0 {
                                            blend_rgba(pixel, color);
                                        }
                                    }
                                    continue;
                                }
                                let unmasked_pixels = &mut row_pixels.as_chunks_mut::<4>().0
                                    [unmasked.start as usize..unmasked.end as usize];
                                for (pixel_x, pixel) in unmasked.zip(unmasked_pixels) {
                                    let x = if unit_scale {
                                        pixel_x as f32 + 0.5 - ramp.corner.0
                                    } else {
                                        (pixel_x as f32 + 0.5 - ramp.corner.0) / ramp.scale
                                    };
                                    let offset = (x - start.0) * axis.0 + y_term;
                                    let color = ramp.lookup_non_repeating(
                                        offset,
                                        table,
                                        first,
                                        last,
                                        before_first,
                                        at_or_after_last,
                                    );
                                    if color.alpha == 255 {
                                        *pixel = [color.red, color.green, color.blue, 255];
                                    } else if color.alpha != 0 {
                                        blend_rgba(pixel, color);
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    let row_pixels = &mut self.pixels
                        [pixel_y as usize * stride..(pixel_y as usize + 1) * stride];
                    let unmasked_pixels = &mut row_pixels.as_chunks_mut::<4>().0
                        [unmasked.start as usize..unmasked.end as usize];
                    for (pixel_x, pixel) in unmasked.zip(unmasked_pixels) {
                        let color = paint.pixel_color(steady, (pixel_x as f32 + 0.5, row));
                        if color.alpha != 0 {
                            blend_rgba(pixel, color);
                        }
                    }
                }
            }
        }
    }

    // paints one shape across multiple disjoint clips, sharing ramp setup and steady-axis samples
    fn fill_shape_multi(&mut self, shape: Shape, paint: &Paint, clips: &[Rect]) {
        if shape.width <= 0.0 || shape.height <= 0.0 || clips.is_empty() {
            return;
        }
        if clips.len() == 1 {
            self.fill_shape(shape, paint, Some(clips[0]));
            return;
        }
        if shape.is_square() && matches!(paint, Paint::Solid(_)) {
            for &clip in clips {
                self.fill_shape(shape, paint, Some(clip));
            }
            return;
        }
        let steady = paint.steady();
        if matches!(steady, Steady::Nowhere) {
            for &clip in clips {
                self.fill_shape(shape, paint, Some(clip));
            }
            return;
        }
        let _profile = crate::profile::scope("paint: shape");
        let device = self.device_shape(shape);
        let shape_left = device.x.floor().max(0.0) as u32;
        let shape_top = device.y.floor().max(0.0) as u32;
        let shape_right = (device.x + device.width)
            .ceil()
            .clamp(0.0, self.width as f32) as u32;
        let shape_bottom = (device.y + device.height)
            .ceil()
            .clamp(0.0, self.height as f32) as u32;
        if shape_left >= shape_right || shape_top >= shape_bottom {
            return;
        }
        let mut boxes = [[0u32; 4]; ClipList::MAX];
        let mut count = 0;
        let (mut min_left, mut min_top, mut max_right, mut max_bottom) =
            (u32::MAX, u32::MAX, 0u32, 0u32);
        for &clip in clips {
            let clip_device = self.device_shape(Shape::square(clip));
            let [l, t, r, b] = narrow(
                [shape_left, shape_top, shape_right, shape_bottom],
                Some(clip_device),
            );
            let (l, r) = (l.min(self.width), r.min(self.width));
            let (t, b) = (t.min(self.height), b.min(self.height));
            if l < r && t < b && count < boxes.len() {
                boxes[count] = [l, t, r, b];
                count += 1;
                min_left = min_left.min(l);
                min_top = min_top.min(t);
                max_right = max_right.max(r);
                max_bottom = max_bottom.max(b);
            }
        }
        if count == 0 {
            return;
        }
        if count == 1 {
            self.fill_shape(
                shape,
                paint,
                Some(
                    clips
                        .iter()
                        .copied()
                        .find(|&clip| {
                            let d = self.device_shape(Shape::square(clip));
                            let [l, t, r, b] =
                                narrow([shape_left, shape_top, shape_right, shape_bottom], Some(d));
                            l.min(self.width) < r.min(self.width)
                                && t.min(self.height) < b.min(self.height)
                        })
                        .unwrap_or(clips[0]),
                ),
            );
            return;
        }
        let boxes = &boxes[..count];
        let stride = self.width as usize * 4;
        let top_corner = device.radii[0].1.max(device.radii[1].1).min(device.height);
        let bot_corner = device.radii[2].1.max(device.radii[3].1).min(device.height);
        let straight_top = device.y + top_corner.max(0.5);
        let straight_bot = device.y + device.height - bot_corner.max(0.5);
        let straight_mid =
            (straight_top < straight_bot).then_some((straight_top + straight_bot) * 0.5);

        match steady {
            Steady::AlongRows => {
                if let Paint::Solid(color) = *paint {
                    if color.alpha == 0 {
                        return;
                    }
                    for &[left, top, right, bottom] in boxes {
                        let whole_box = device.contains_whole_rect(left, top, right, bottom);
                        let unmasked_box = self.masks_cover_rect(left, top, right, bottom);
                        if whole_box && unmasked_box {
                            let start_off = left as usize * 4;
                            let end_off = right as usize * 4;
                            for pixel_y in top..bottom {
                                let at = pixel_y as usize * stride;
                                fill_solid_span(
                                    &mut self.pixels[at + start_off..at + end_off],
                                    color,
                                );
                            }
                            continue;
                        }
                        let straight_box = (!whole_box)
                            .then_some(straight_mid)
                            .flatten()
                            .map(|mid| device.whole_run(mid, left..right));
                        for pixel_y in top..bottom {
                            let row = pixel_y as f32 + 0.5;
                            let whole = if whole_box {
                                left..right
                            } else if let Some(ref straight) = straight_box
                                && row >= straight_top
                                && row <= straight_bot
                            {
                                straight.clone()
                            } else {
                                device.whole_run(row, left..right)
                            };
                            if whole.start > left || whole.end < right {
                                if unmasked_box {
                                    let row_pixels = &mut self.pixels[pixel_y as usize * stride
                                        ..(pixel_y as usize + 1) * stride];
                                    let pixels = row_pixels.as_chunks_mut::<4>().0;
                                    for pixel_x in (left..whole.start).chain(whole.end..right) {
                                        let coverage = device.coverage((pixel_x as f32 + 0.5, row));
                                        if coverage > 0.0 {
                                            blend_rgba(
                                                &mut pixels[pixel_x as usize],
                                                color.scale_alpha(coverage.min(1.0)),
                                            );
                                        }
                                    }
                                } else {
                                    for pixel_x in (left..whole.start).chain(whole.end..right) {
                                        let coverage = device.coverage((pixel_x as f32 + 0.5, row));
                                        if coverage > 0.0 {
                                            self.blend_pixel(
                                                pixel_x,
                                                pixel_y,
                                                color.scale_alpha(coverage.min(1.0)),
                                            );
                                        }
                                    }
                                }
                            }
                            if whole.is_empty() {
                                continue;
                            }
                            let at = pixel_y as usize * stride;
                            if unmasked_box {
                                let run =
                                    at + whole.start as usize * 4..at + whole.end as usize * 4;
                                fill_solid_span(&mut self.pixels[run], color);
                            } else {
                                let unmasked = self.masks_whole_run(row, whole.clone());
                                for pixel_x in whole.start..unmasked.start {
                                    self.blend_pixel(pixel_x, pixel_y, color);
                                }
                                if !unmasked.is_empty() {
                                    let run = at + unmasked.start as usize * 4
                                        ..at + unmasked.end as usize * 4;
                                    fill_solid_span(&mut self.pixels[run], color);
                                }
                                for pixel_x in unmasked.end..whole.end {
                                    self.blend_pixel(pixel_x, pixel_y, color);
                                }
                            }
                        }
                    }
                    return;
                }
                let mut whole_all = [false; ClipList::MAX];
                let mut unmasked_all = [false; ClipList::MAX];
                let mut straight_whole: [Option<std::ops::Range<u32>>; ClipList::MAX] =
                    [const { None }; ClipList::MAX];
                for (i, &[l, t, r, b]) in boxes.iter().enumerate() {
                    whole_all[i] = device.contains_whole_rect(l, t, r, b);
                    unmasked_all[i] = self.masks_cover_rect(l, t, r, b);
                    if !whole_all[i]
                        && let Some(mid) = straight_mid
                    {
                        straight_whole[i] = Some(device.whole_run(mid, l..r));
                    }
                }
                for pixel_y in min_top..max_bottom {
                    let row = pixel_y as f32 + 0.5;
                    let mut cached_color: Option<Color> = None;
                    for (i, &[left, top, right, bottom]) in boxes.iter().enumerate() {
                        if pixel_y < top || pixel_y >= bottom {
                            continue;
                        }
                        let whole = if whole_all[i] {
                            left..right
                        } else if let Some(ref straight) = straight_whole[i]
                            && row >= straight_top
                            && row <= straight_bot
                        {
                            straight.clone()
                        } else {
                            device.whole_run(row, left..right)
                        };
                        if whole.start > left || whole.end < right {
                            if unmasked_all[i] {
                                let row_pixels = &mut self.pixels
                                    [pixel_y as usize * stride..(pixel_y as usize + 1) * stride];
                                let pixels = row_pixels.as_chunks_mut::<4>().0;
                                for pixel_x in (left..whole.start).chain(whole.end..right) {
                                    let center = (pixel_x as f32 + 0.5, row);
                                    let coverage = device.coverage(center);
                                    if coverage <= 0.0 {
                                        continue;
                                    }
                                    let color = paint.pixel_color(steady, center);
                                    if color.alpha == 0 {
                                        continue;
                                    }
                                    blend_rgba(
                                        &mut pixels[pixel_x as usize],
                                        color.scale_alpha(coverage.min(1.0)),
                                    );
                                }
                            } else {
                                for pixel_x in (left..whole.start).chain(whole.end..right) {
                                    let center = (pixel_x as f32 + 0.5, row);
                                    let coverage = device.coverage(center);
                                    if coverage <= 0.0 {
                                        continue;
                                    }
                                    let color = paint.pixel_color(steady, center);
                                    if color.alpha == 0 {
                                        continue;
                                    }
                                    self.blend_pixel(
                                        pixel_x,
                                        pixel_y,
                                        color.scale_alpha(coverage.min(1.0)),
                                    );
                                }
                            }
                        }
                        if whole.is_empty() {
                            continue;
                        }
                        let (drawn, color) = match paint {
                            Paint::Solid(color) => {
                                if color.alpha == 0 {
                                    continue;
                                }
                                (whole, *color)
                            }
                            Paint::Ramp(ramp) => {
                                let drawn = if ramp.repeat.0 {
                                    whole
                                } else {
                                    let lo = (ramp.corner.0 - 0.5)
                                        .floor()
                                        .clamp(whole.start as f32, whole.end as f32)
                                        as u32;
                                    let hi = (ramp.corner.0 + ramp.size.0 * ramp.scale - 0.5)
                                        .ceil()
                                        .clamp(whole.start as f32, whole.end as f32)
                                        as u32;
                                    let mut start =
                                        lo.saturating_sub(1).max(whole.start).min(whole.end);
                                    let mut end = hi.saturating_add(2).min(whole.end);
                                    let inside = |pixel: u32| {
                                        (0.0..ramp.size.0).contains(
                                            &((pixel as f32 + 0.5 - ramp.corner.0) / ramp.scale),
                                        )
                                    };
                                    while start < end && !inside(start) {
                                        start += 1;
                                    }
                                    while end > start && !inside(end - 1) {
                                        end -= 1;
                                    }
                                    start..end
                                };
                                if drawn.is_empty() {
                                    continue;
                                }
                                let color = *cached_color.get_or_insert_with(|| {
                                    paint.color_at((drawn.start as f32 + 0.5, row))
                                });
                                if color.alpha == 0 {
                                    continue;
                                }
                                (drawn, color)
                            }
                        };
                        let at = pixel_y as usize * stride;
                        if unmasked_all[i] {
                            let run = at + drawn.start as usize * 4..at + drawn.end as usize * 4;
                            fill_solid_span(&mut self.pixels[run], color);
                        } else {
                            let unmasked = self.masks_whole_run(row, drawn.clone());
                            for pixel_x in drawn.start..unmasked.start {
                                self.blend_pixel(pixel_x, pixel_y, color);
                            }
                            if !unmasked.is_empty() {
                                let run = at + unmasked.start as usize * 4
                                    ..at + unmasked.end as usize * 4;
                                fill_solid_span(&mut self.pixels[run], color);
                            }
                            for pixel_x in unmasked.end..drawn.end {
                                self.blend_pixel(pixel_x, pixel_y, color);
                            }
                        }
                    }
                }
            }
            Steady::DownColumns => {
                let mut columns: Option<DownColumns> = None;
                let total_rows = (max_bottom - min_top) as usize;
                let covers_all = paint.covers_all_rows();
                for &[left, top, right, bottom] in boxes {
                    let unmasked_all = self.masks_cover_rect(left, top, right, bottom);
                    let whole_all = device.contains_whole_rect(left, top, right, bottom);
                    if whole_all && unmasked_all && covers_all {
                        let cols = columns.get_or_insert_with(|| {
                            DownColumns::build(
                                paint,
                                min_left..max_right,
                                top as f32 + 0.5,
                                total_rows,
                            )
                        });
                        cols.paint_unmasked_rows(
                            self,
                            top..bottom,
                            left..right,
                            min_left..max_right,
                            stride,
                        );
                        continue;
                    }
                    let straight_whole = (!whole_all)
                        .then_some(straight_mid)
                        .flatten()
                        .map(|mid| device.whole_run(mid, left..right));
                    let fast_mid = if unmasked_all
                        && covers_all
                        && straight_whole
                            .as_ref()
                            .is_some_and(|s| s.start == left && s.end == right)
                    {
                        let mut mid_top = top.max((straight_top - 0.5).ceil().max(0.0) as u32);
                        let mut mid_bot = if straight_bot >= 0.5 {
                            bottom.min((straight_bot - 0.5).floor() as u32 + 1)
                        } else {
                            top
                        };
                        while mid_top < mid_bot && (mid_top as f32 + 0.5) < straight_top {
                            mid_top += 1;
                        }
                        while mid_bot > mid_top && ((mid_bot - 1) as f32 + 0.5) > straight_bot {
                            mid_bot -= 1;
                        }
                        (mid_top < mid_bot).then_some(mid_top..mid_bot)
                    } else {
                        None
                    };
                    let paint_one_row =
                        |this: &mut Self, columns: &mut Option<DownColumns>, pixel_y: u32| {
                            let row = pixel_y as f32 + 0.5;
                            let whole = if whole_all {
                                left..right
                            } else if let Some(ref straight) = straight_whole
                                && row >= straight_top
                                && row <= straight_bot
                            {
                                straight.clone()
                            } else {
                                device.whole_run(row, left..right)
                            };
                            if whole.start > left || whole.end < right {
                                if unmasked_all {
                                    let row_pixels = &mut this.pixels[pixel_y as usize * stride
                                        ..(pixel_y as usize + 1) * stride];
                                    let pixels = row_pixels.as_chunks_mut::<4>().0;
                                    for pixel_x in (left..whole.start).chain(whole.end..right) {
                                        let center = (pixel_x as f32 + 0.5, row);
                                        let coverage = device.coverage(center);
                                        if coverage <= 0.0 {
                                            continue;
                                        }
                                        let color = paint.pixel_color(steady, center);
                                        if color.alpha == 0 {
                                            continue;
                                        }
                                        blend_rgba(
                                            &mut pixels[pixel_x as usize],
                                            color.scale_alpha(coverage.min(1.0)),
                                        );
                                    }
                                } else {
                                    for pixel_x in (left..whole.start).chain(whole.end..right) {
                                        let center = (pixel_x as f32 + 0.5, row);
                                        let coverage = device.coverage(center);
                                        if coverage <= 0.0 {
                                            continue;
                                        }
                                        let color = paint.pixel_color(steady, center);
                                        if color.alpha == 0 {
                                            continue;
                                        }
                                        this.blend_pixel(
                                            pixel_x,
                                            pixel_y,
                                            color.scale_alpha(coverage.min(1.0)),
                                        );
                                    }
                                }
                            }
                            if !paint.covers_row(row) {
                                return;
                            }
                            let cols = columns.get_or_insert_with(|| {
                                DownColumns::build(paint, min_left..max_right, row, total_rows)
                            });
                            cols.paint_row(
                                this,
                                pixel_y,
                                row,
                                min_left..max_right,
                                whole,
                                unmasked_all,
                                stride,
                            );
                        };
                    if let Some(mid) = fast_mid {
                        for pixel_y in top..mid.start {
                            paint_one_row(self, &mut columns, pixel_y);
                        }
                        let cols = columns.get_or_insert_with(|| {
                            DownColumns::build(
                                paint,
                                min_left..max_right,
                                mid.start as f32 + 0.5,
                                total_rows,
                            )
                        });
                        cols.paint_unmasked_rows(
                            self,
                            mid.clone(),
                            left..right,
                            min_left..max_right,
                            stride,
                        );
                        for pixel_y in mid.end..bottom {
                            paint_one_row(self, &mut columns, pixel_y);
                        }
                    } else {
                        for pixel_y in top..bottom {
                            paint_one_row(self, &mut columns, pixel_y);
                        }
                    }
                }
            }
            Steady::Nowhere => unreachable!(),
        }
    }

    // paints the ring between two shapes; each pixel takes the side it is nearest relative to
    // that side's width, which splits each corner along the line between its two sides
    fn fill_border(&mut self, outer: Shape, inner: Shape, sides: &BorderSides, clip: Option<Rect>) {
        let outer = self.device_shape(outer);
        let inner = self.device_shape(inner);
        let clip = clip.map(|clip| self.device_shape(Shape::square(clip)));
        let widths = sides.widths.map(|width| width * self.scale);
        let hollow = inner.width > 0.0 && inner.height > 0.0;
        let left = outer.x.floor().clamp(0.0, self.width as f32) as u32;
        let top = outer.y.floor().clamp(0.0, self.height as f32) as u32;
        let right = (outer.x + outer.width).ceil().clamp(0.0, self.width as f32) as u32;
        let bottom = (outer.y + outer.height)
            .ceil()
            .clamp(0.0, self.height as f32) as u32;
        let [left, top, right, bottom] = narrow([left, top, right, bottom], clip);
        let [left, top, right, bottom] = self.within_masks([left, top, right, bottom]);
        if left >= right || top >= bottom {
            return;
        }
        // a clip strictly inside the padding box touches no border pixels
        if hollow && inner.contains_whole_rect(left, top, right, bottom) {
            return;
        }
        let mut drawn = (0..4).filter(|&side| widths[side] > 0.0);
        let Some(first_side) = drawn.next() else {
            return;
        };
        let first_color = sides.colors[first_side];
        let uniform_solid = (sides.styles[first_side] == BorderStyle::Solid
            && drawn.all(|side| {
                sides.styles[side] == BorderStyle::Solid && sides.colors[side] == first_color
            }))
        .then_some(first_color);
        if let Some(color) = uniform_solid
            && color.alpha == 0
        {
            return;
        }
        let _profile = crate::profile::scope("paint: border");
        let dashed_loop = (sides.widths.iter().all(|&width| width == sides.widths[0])
            && sides.styles.iter().all(|&style| style == sides.styles[0])
            && sides.colors.iter().all(|&color| color == sides.colors[0]))
        .then(|| DashedLoop::new(&outer, widths[0], sides.styles[0]))
        .flatten();
        let unmasked_all = self.masks_cover_rect(left, top, right, bottom);
        let stride = self.width as usize * 4;
        let (inner_st, inner_sb, straight_inner_whole) = if hollow {
            let top_c = inner.radii[0].1.max(inner.radii[1].1).min(inner.height);
            let bot_c = inner.radii[2].1.max(inner.radii[3].1).min(inner.height);
            let st = inner.y + top_c.max(0.5);
            let sb = inner.y + inner.height - bot_c.max(0.5);
            if st < sb {
                (st, sb, Some(inner.whole_run((st + sb) * 0.5, left..right)))
            } else {
                (0.0, 0.0, None)
            }
        } else {
            (0.0, 0.0, None)
        };
        let (outer_st, outer_sb) = {
            let top_c = outer.radii[0].1.max(outer.radii[1].1).min(outer.height);
            let bot_c = outer.radii[2].1.max(outer.radii[3].1).min(outer.height);
            (
                outer.y + top_c.max(0.5),
                outer.y + outer.height - bot_c.max(0.5),
            )
        };
        // an elliptical cutout can touch the adjacent device row
        let clearance = if inner
            .radii
            .iter()
            .any(|&(x, y)| x > 0.0 && y > 0.0 && x != y)
        {
            1.0
        } else {
            0.5
        };
        let mut straight_vertical_row: Option<Vec<(usize, Color)>> = None;
        for pixel_y in top..bottom {
            let row = pixel_y as f32 + 0.5;
            // the ring leaves out what lies whole inside the inner shape
            let inside = if !hollow {
                left..left
            } else if let Some(ref straight) = straight_inner_whole
                && row >= inner_st
                && row <= inner_sb
            {
                straight.clone()
            } else {
                inner.whole_run(row, left..right)
            };
            if inside.start <= left && inside.end >= right {
                continue;
            }
            if let Some(color) = uniform_solid {
                if unmasked_all {
                    let row_pixels = &mut self.pixels
                        [pixel_y as usize * stride..(pixel_y as usize + 1) * stride];
                    let pixels = row_pixels.as_chunks_mut::<4>().0;
                    // rows clear of both inner and outer corners repeat identical border edges
                    if row >= outer_st
                        && row <= outer_sb
                        && (!hollow || (row >= inner_st && row <= inner_sb))
                    {
                        let cached = straight_vertical_row.get_or_insert_with(|| {
                            let mut samples = Vec::new();
                            for pixel_x in (left..inside.start).chain(inside.end..right) {
                                let center = (pixel_x as f32 + 0.5, row);
                                let mut coverage = outer.coverage(center);
                                if hollow {
                                    coverage *= 1.0 - inner.inner_coverage(center);
                                }
                                if coverage > 0.0 {
                                    let blended = color.scale_alpha(coverage.min(1.0));
                                    if blended.alpha != 0 {
                                        samples.push((pixel_x as usize, blended));
                                    }
                                }
                            }
                            samples
                        });
                        for &(px, blended) in cached.iter() {
                            blend_rgba(&mut pixels[px], blended);
                        }
                        continue;
                    }
                    // rows completely outside the inner shape skip inner coverage and fill whole spans
                    if !hollow
                        || inner.y - row >= clearance
                        || row - inner.y - inner.height >= clearance
                    {
                        let whole = outer.whole_run(row, left..right);
                        for pixel_x in (left..whole.start).chain(whole.end..right) {
                            let center = (pixel_x as f32 + 0.5, row);
                            let coverage = outer.coverage(center);
                            if coverage > 0.0 {
                                blend_rgba(
                                    &mut pixels[pixel_x as usize],
                                    color.scale_alpha(coverage.min(1.0)),
                                );
                            }
                        }
                        if !whole.is_empty() {
                            let run = whole.start as usize * 4..whole.end as usize * 4;
                            fill_solid_span(&mut row_pixels[run], color);
                        }
                        continue;
                    }
                    for pixel_x in (left..inside.start).chain(inside.end..right) {
                        let center = (pixel_x as f32 + 0.5, row);
                        let mut coverage = outer.coverage(center);
                        if hollow {
                            coverage *= 1.0 - inner.inner_coverage(center);
                        }
                        if coverage <= 0.0 {
                            continue;
                        }
                        blend_rgba(
                            &mut pixels[pixel_x as usize],
                            color.scale_alpha(coverage.min(1.0)),
                        );
                    }
                } else {
                    for pixel_x in (left..inside.start).chain(inside.end..right) {
                        let center = (pixel_x as f32 + 0.5, row);
                        let mut coverage = outer.coverage(center);
                        if hollow {
                            coverage *= 1.0 - inner.inner_coverage(center);
                        }
                        if coverage <= 0.0 {
                            continue;
                        }
                        self.blend_pixel(pixel_x, pixel_y, color.scale_alpha(coverage.min(1.0)));
                    }
                }
                continue;
            }
            for pixel_x in (left..inside.start).chain(inside.end..right) {
                let center = (pixel_x as f32 + 0.5, row);
                let mut coverage = outer.coverage(center);
                if hollow {
                    coverage *= 1.0 - inner.inner_coverage(center);
                }
                if coverage <= 0.0 {
                    continue;
                }
                if let Some(dashed_loop) = &dashed_loop {
                    let coverage = coverage * dashed_loop.coverage(center);
                    if coverage > 0.0 {
                        let color = sides.colors[0].scale_alpha(coverage.min(1.0));
                        self.blend_pixel(pixel_x, pixel_y, color);
                    }
                    continue;
                }
                let distances = [
                    center.1 - outer.y,
                    outer.x + outer.width - center.0,
                    outer.y + outer.height - center.1,
                    center.0 - outer.x,
                ];
                let Some(side) =
                    (0..4)
                        .filter(|side| widths[*side] > 0.0)
                        .min_by(|first, second| {
                            (distances[*first] / widths[*first])
                                .total_cmp(&(distances[*second] / widths[*second]))
                        })
                else {
                    continue;
                };
                let (along, length) = if side % 2 == 0 {
                    (center.0 - outer.x, outer.width)
                } else {
                    (center.1 - outer.y, outer.height)
                };
                let (color, pattern) = border_pixel(
                    sides.styles[side],
                    sides.colors[side],
                    side,
                    BorderSpot {
                        along,
                        across: distances[side],
                        width: widths[side],
                        length,
                    },
                );
                let coverage = coverage * pattern;
                if coverage <= 0.0 || color.alpha == 0 {
                    continue;
                }
                self.blend_pixel(pixel_x, pixel_y, color.scale_alpha(coverage.min(1.0)));
            }
        }
    }

    // a straight stroke with round ends, antialiased by its distance from the center line
    fn fill_segment(
        &mut self,
        (from, to): ((f32, f32), (f32, f32)),
        width: f32,
        color: Color,
        clip: Option<Rect>,
    ) {
        let scale = self.scale;
        let device = |(x, y): (f32, f32)| ((x - self.shift.0) * scale, (y - self.shift.1) * scale);
        let (start, end) = (device(from), device(to));
        let half = width * scale / 2.0;
        let clip = clip.map(|clip| self.device_shape(Shape::square(clip)));
        let left = (start.0.min(end.0) - half - 1.0)
            .floor()
            .clamp(0.0, self.width as f32) as u32;
        let right = (start.0.max(end.0) + half + 1.0)
            .ceil()
            .clamp(0.0, self.width as f32) as u32;
        let top = (start.1.min(end.1) - half - 1.0)
            .floor()
            .clamp(0.0, self.height as f32) as u32;
        let bottom = (start.1.max(end.1) + half + 1.0)
            .ceil()
            .clamp(0.0, self.height as f32) as u32;
        let [left, top, right, bottom] = narrow([left, top, right, bottom], clip);
        let along = (end.0 - start.0, end.1 - start.1);
        let length = along.0 * along.0 + along.1 * along.1;
        for pixel_y in top..bottom {
            for pixel_x in left..right {
                let point = (pixel_x as f32 + 0.5, pixel_y as f32 + 0.5);
                let t = if length > 0.0 {
                    (((point.0 - start.0) * along.0 + (point.1 - start.1) * along.1) / length)
                        .clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let nearest = (start.0 + along.0 * t, start.1 + along.1 * t);
                let distance =
                    ((point.0 - nearest.0).powi(2) + (point.1 - nearest.1).powi(2)).sqrt();
                let coverage = (half - distance + 0.5).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    self.blend_pixel(pixel_x, pixel_y, color.scale_alpha(coverage));
                }
            }
        }
    }

    // chromium snaps a box's border box to device pixels before rounding its corners, so a
    // rounded box at a fractional offset lands on the same pixels a square one would
    fn snap_rect(&self, rect: Rect) -> Rect {
        let (scale, from) = self.grid.unwrap_or((self.scale, self.shift));
        let edge = |at: f32, from: f32| layout_units((at - from) * scale).round() / scale + from;
        let (left, top) = (edge(rect.x, from.0), edge(rect.y, from.1));
        Rect {
            x: left,
            y: top,
            width: edge(rect.x + rect.width, from.0) - left,
            height: edge(rect.y + rect.height, from.1) - top,
        }
    }

    fn device_shape(&self, shape: Shape) -> Shape {
        Shape {
            x: shape.x - self.shift.0,
            y: shape.y - self.shift.1,
            ..shape
        }
        .to_device(self.scale)
    }

    // paints a box with the space it is in scaled about its corner and then moved
    fn within(
        &mut self,
        corner: Rect,
        (factor, (x, y)): (f32, (f32, f32)),
        clip: Option<Rect>,
        paint: impl FnOnce(&mut Self, Option<Rect>),
    ) {
        let grid = (self.grid.is_some() || factor != 1.0).then(|| {
            let scale = self.grid.map_or(self.scale, |(scale, _)| scale);
            (scale, (corner.x, corner.y))
        });
        // what is only moved goes by whole pixels, so nothing in it moves against the rest
        let whole = |at: f32| (at * self.scale).round() / self.scale;
        let moved = if grid.is_none() {
            (whole(x), whole(y))
        } else {
            let at = self.snap_rect(corner);
            (at.x + x - corner.x * factor, at.y + y - corner.y * factor)
        };
        let clip = clip.map(|clip| Rect {
            x: (clip.x - moved.0) / factor,
            y: (clip.y - moved.1) / factor,
            width: clip.width / factor,
            height: clip.height / factor,
        });
        let outside = (self.scale, self.shift, self.grid, self.planes.take());
        self.scale *= factor;
        self.shift.0 = (self.shift.0 - moved.0) / factor;
        self.shift.1 = (self.shift.1 - moved.1) / factor;
        self.grid = grid;
        paint(self, clip);
        (self.scale, self.shift, self.grid, self.planes) = outside;
    }

    // a transparent surface covering `bounds` in layout space at its own resolution
    fn transparent(bounds: Rect, scale: f32) -> Canvas {
        let width = (bounds.width * scale).ceil().max(1.0) as u32;
        let height = (bounds.height * scale).ceil().max(1.0) as u32;
        let pixels = clear_layer_buffer(width as usize * height as usize * 4);
        Canvas {
            width,
            height,
            scale,
            background: Color::transparent(),
            opaque: false,
            pixels: pixels.into(),
            shift: (bounds.x, bounds.y),
            page_scrollbars: (0.0, 0.0),
            nudge: (0.0, 0.0),
            grid: None,
            masks: Vec::new(),
            revision: Revision::default(),
            planes: None,
            shows: Shows::All,
            sheet: None,
        }
    }

    // a transparent surface for a box that is drawn here transformed: over all of `bounds`, or
    // where only part of them can show inside the clip, over that part, with its pixels where
    // the whole would have them, and none when nothing shows. `spread` is how far a filter
    // carries what lies outside, and `detail` how much finer than it shows the box is drawn,
    // where it is small enough for that
    fn transformed_layer(
        &self,
        bounds: Rect,
        transform: &crate::transform::Matrix,
        clip: Option<Rect>,
        spread: f32,
        detail: f32,
    ) -> Option<TransformedLayer> {
        // moving content keeps its layer for as long as it stays within the same tiles
        const TILE: f32 = 128.0;
        // scaled content renders at the scale it is shown at, up to four times, so it stays sharp
        let mut scale = self.scale * transform.max_scale().clamp(1.0, 4.0);
        let area = bounds.width * bounds.height * scale * scale;
        if area * detail * detail <= MAX_FINE_LAYER_PIXELS {
            scale *= detail;
        } else if area > MAX_TRANSFORM_LAYER_PIXELS {
            scale *= (MAX_TRANSFORM_LAYER_PIXELS / area).sqrt();
        }
        let whole = || TransformedLayer {
            canvas: Self::transparent(bounds, scale),
            clip: None,
            origin: (bounds.x, bounds.y),
            cut: (0.0, 0.0),
        };
        let seen = intersect_clip(clip, self.extent())?;
        let unmapping = transform.unmapping()?;
        let corners = [
            (seen.x, seen.y),
            (seen.x + seen.width, seen.y),
            (seen.x, seen.y + seen.height),
            (seen.x + seen.width, seen.y + seen.height),
        ]
        .map(|(x, y)| unmapping.point(x, y));
        // a corner that shows nothing in front of the viewer leaves the part unbounded
        let [Some(a), Some(b), Some(c), Some(d)] = corners else {
            return Some(whole());
        };
        let margin = spread + 2.0 / scale;
        let part = |start: f32, length: f32, at: [f32; 4]| {
            let whole = (length * scale).ceil().max(1.0);
            let tile = |at: f32| (at - start) * scale / TILE;
            let first = at.into_iter().fold(f32::INFINITY, f32::min) - margin;
            let last = at.into_iter().fold(f32::NEG_INFINITY, f32::max) + margin;
            let first = (tile(first).floor() * TILE).max(0.0);
            let last = (tile(last).ceil() * TILE).min(whole);
            (first < last).then_some((first, last, whole))
        };
        let (left, right, width) = part(bounds.x, bounds.width, [a.0, b.0, c.0, d.0])?;
        let (top, bottom, height) = part(bounds.y, bounds.height, [a.1, b.1, c.1, d.1])?;
        if (right - left, bottom - top) == (width, height) {
            return Some(whole());
        }
        let canvas = Self::transparent(
            Rect {
                x: bounds.x + left / scale,
                y: bounds.y + top / scale,
                width: (right - left) / scale,
                height: (bottom - top) / scale,
            },
            scale,
        );
        Some(TransformedLayer {
            clip: Some(canvas.extent()),
            canvas,
            origin: (bounds.x, bounds.y),
            cut: (left, top),
        })
    }

    // draws a transformed layer: each covered pixel is pulled back through the inverse
    // projection and sampled bilinearly, with transparent texels outside the layer giving
    // antialiased edges
    fn composite_transformed(
        &mut self,
        from: TransformedLayer,
        transform: &crate::transform::Matrix,
        clip: Option<Rect>,
        opacity: f32,
    ) {
        let layer = &from.canvas;
        let layer_rect = layer.extent();
        let corners = [
            (layer_rect.x, layer_rect.y),
            (layer_rect.x + layer_rect.width, layer_rect.y),
            (layer_rect.x, layer_rect.y + layer_rect.height),
            (
                layer_rect.x + layer_rect.width,
                layer_rect.y + layer_rect.height,
            ),
        ]
        .map(|(x, y)| transform.map_point(x, y));
        // a corner behind the viewer leaves the visible part unbounded, so the clip limits it
        let target = if corners.iter().all(Option::is_some) {
            let points = corners.map(|corner| corner.expect("checked above"));
            let left = points
                .iter()
                .map(|point| point.0)
                .fold(f32::INFINITY, f32::min);
            let top = points
                .iter()
                .map(|point| point.1)
                .fold(f32::INFINITY, f32::min);
            let right = points
                .iter()
                .map(|point| point.0)
                .fold(f32::NEG_INFINITY, f32::max);
            let bottom = points
                .iter()
                .map(|point| point.1)
                .fold(f32::NEG_INFINITY, f32::max);
            Rect {
                x: left - 1.0,
                y: top - 1.0,
                width: right - left + 2.0,
                height: bottom - top + 2.0,
            }
        } else {
            Rect {
                x: self.shift.0,
                y: self.shift.1,
                width: self.width as f32 / self.scale,
                height: self.height as f32 / self.scale,
            }
        };
        let Some(bounds) = DeviceBounds::of(self, target, clip) else {
            recycle_layer(from.canvas.pixels);
            return;
        };
        let factor = opacity.clamp(0.0, 1.0);
        let m = transform.0;
        let is_pure_translate = m[0] == 1.0
            && m[1] == 0.0
            && m[2] == 0.0
            && m[3] == 0.0
            && m[4] == 0.0
            && m[5] == 1.0
            && m[6] == 0.0
            && m[7] == 0.0
            && m[11] == 0.0
            && m[15] == 1.0
            && (layer.scale - self.scale).abs() < 0.001;
        if is_pure_translate && self.masks.is_empty() {
            let sx = (m[12] + layer.shift.0 - self.shift.0) * self.scale;
            let sy = (m[13] + layer.shift.1 - self.shift.1) * self.scale;
            let ix = sx.round();
            let iy = sy.round();
            if (sx - ix).abs() < 0.005 && (sy - iy).abs() < 0.005 {
                let ix = ix as i32;
                let iy = iy as i32;
                let f = (factor * 255.0).round() as u32;
                for pixel_y in bounds.top..bounds.bottom {
                    let ly = pixel_y as i32 - iy;
                    if ly < 0 || ly >= layer.height as i32 {
                        continue;
                    }
                    let src_row = ly as usize * layer.width as usize * 4;
                    let dst_row = pixel_y as usize * self.width as usize * 4;
                    for pixel_x in bounds.left..bounds.right {
                        let lx = pixel_x as i32 - ix;
                        if lx < 0 || lx >= layer.width as i32 {
                            continue;
                        }
                        let si = src_row + lx as usize * 4;
                        let sa = layer.pixels[si + 3] as u32;
                        if sa == 0 {
                            continue;
                        }
                        let di = dst_row + pixel_x as usize * 4;
                        let a = (sa * f + 127) / 255;
                        let inv = 255 - a;
                        for c in 0..3 {
                            let s = (layer.pixels[si + c] as u32 * f + 127) / 255;
                            let d = self.pixels[di + c] as u32;
                            self.pixels[di + c] = (s + (d * inv + 127) / 255).min(255) as u8;
                        }
                        let da = self.pixels[di + 3] as u32;
                        self.pixels[di + 3] = (a + (da * inv + 127) / 255).min(255) as u8;
                    }
                }
                recycle_layer(from.canvas.pixels);
                return;
            }
        }
        self.blend_transformed(&from, transform, bounds, |target, sample, mask| {
            let factor = factor * mask;
            let alpha = sample[3] * factor;
            for (channel, source) in target.iter_mut().zip(sample) {
                let value = source * factor + f32::from(*channel) * (1.0 - alpha / 255.0);
                *channel = nearest_byte(value);
            }
        });
        recycle_layer(from.canvas.pixels);
    }

    // hands over every pixel inside the bounds that the layer shows through at, with what it
    // shows there and how much of that the masks let through
    #[inline(always)]
    fn blend_transformed(
        &mut self,
        from: &TransformedLayer,
        transform: &crate::transform::Matrix,
        bounds: DeviceBounds,
        blend: impl Fn(&mut [u8; 4], [f32; 4], f32) + Sync,
    ) {
        let Some(unmapping) = transform.unmapping() else {
            return;
        };
        let [left, top, right, bottom] =
            self.within_masks([bounds.left, bounds.top, bounds.right, bounds.bottom]);
        if left >= right || top >= bottom {
            return;
        }
        const WORTH_ONE: usize = 12 * 1024;
        let (layer, origin, cut) = (&from.canvas, from.origin, from.cut);
        let (width, height) = (layer.width as f32, layer.height as f32);
        let stride = self.width as usize * 4;
        let columns = left..right;
        let mut pixels = std::mem::take(&mut self.pixels);
        let onto = &*self;
        let row = |pixel_y: u32, targets: &mut [u8]| {
            let targets = targets.as_chunks_mut::<4>().0;
            let y = (pixel_y as f32 + 0.5) / onto.scale + onto.shift.1;
            let unmasked = onto.masks_whole_run(pixel_y as f32 + 0.5, columns.clone());
            for pixel_x in columns.clone() {
                let x = (pixel_x as f32 + 0.5) / onto.scale + onto.shift.0;
                let Some((local_x, local_y)) = unmapping.point(x, y) else {
                    continue;
                };
                let u = (local_x - origin.0) * layer.scale - 0.5 - cut.0;
                let v = (local_y - origin.1) * layer.scale - 0.5 - cut.1;
                if u <= -1.0 || v <= -1.0 || u >= width || v >= height {
                    continue;
                }
                let sample = layer.sample_premultiplied(u, v);
                if sample[3] <= 0.0 {
                    continue;
                }
                let mask = if unmasked.contains(&pixel_x) {
                    1.0
                } else {
                    onto.mask_at(pixel_x, pixel_y)
                };
                blend(&mut targets[pixel_x as usize], sample, mask);
            }
        };
        let threads = sharers(columns.len() * (bottom - top) as usize, WORTH_ONE);
        let rows = top as usize * stride..bottom as usize * stride;
        share_rows(&mut pixels[rows], stride, threads, |first, part| {
            for (nth, targets) in part.chunks_mut(stride).enumerate() {
                row(top + (first + nth) as u32, targets);
            }
        });
        self.pixels = pixels;
    }

    #[cold]
    #[inline(never)]
    fn composite_transformed_blended(
        &mut self,
        from: TransformedLayer,
        transform: &crate::transform::Matrix,
        clip: Option<Rect>,
        opacity: f32,
        mode: BlendMode,
    ) {
        let layer = &from.canvas;
        let layer_rect = layer.extent();
        let corners = [
            (layer_rect.x, layer_rect.y),
            (layer_rect.x + layer_rect.width, layer_rect.y),
            (layer_rect.x, layer_rect.y + layer_rect.height),
            (
                layer_rect.x + layer_rect.width,
                layer_rect.y + layer_rect.height,
            ),
        ]
        .map(|(x, y)| transform.map_point(x, y));
        let target = if corners.iter().all(Option::is_some) {
            let points = corners.map(|corner| corner.expect("checked above"));
            let left = points
                .iter()
                .map(|point| point.0)
                .fold(f32::INFINITY, f32::min);
            let top = points
                .iter()
                .map(|point| point.1)
                .fold(f32::INFINITY, f32::min);
            let right = points
                .iter()
                .map(|point| point.0)
                .fold(f32::NEG_INFINITY, f32::max);
            let bottom = points
                .iter()
                .map(|point| point.1)
                .fold(f32::NEG_INFINITY, f32::max);
            Rect {
                x: left - 1.0,
                y: top - 1.0,
                width: right - left + 2.0,
                height: bottom - top + 2.0,
            }
        } else {
            Rect {
                x: self.shift.0,
                y: self.shift.1,
                width: self.width as f32 / self.scale,
                height: self.height as f32 / self.scale,
            }
        };
        let Some(bounds) = DeviceBounds::of(self, target, clip) else {
            recycle_layer(from.canvas.pixels);
            return;
        };
        let factor = opacity.clamp(0.0, 1.0);
        self.blend_transformed(&from, transform, bounds, |target, sample, mask| {
            blend_premultiplied_over(target, sample, factor * mask, mode);
        });
        recycle_layer(from.canvas.pixels);
    }

    // bilinear sample of premultiplied pixels, transparent beyond the edges
    #[inline(always)]
    fn sample_premultiplied(&self, u: f32, v: f32) -> [f32; 4] {
        let whole = |at: f32| {
            let cut = at as i32;
            cut - i32::from(cut as f32 > at)
        };
        let (x, y) = (whole(u), whole(v));
        let (fraction_x, fraction_y) = (u - x as f32, v - y as f32);
        let texel = |x: i32, y: i32| -> [u8; 4] {
            if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
                return [0; 4];
            }
            let index = (y as usize * self.width as usize + x as usize) * 4;
            let texel = self.pixels[index..index + 4].try_into();
            texel.expect("pixel chunk is 4 bytes")
        };
        let texels = [
            texel(x, y),
            texel(x + 1, y),
            texel(x, y + 1),
            texel(x + 1, y + 1),
        ];
        if texels == [[0; 4]; 4] {
            return [0.0; 4];
        }
        let (above, below) = (1.0 - fraction_y, fraction_y);
        let (before, after) = (1.0 - fraction_x, fraction_x);
        let weights = [before * above, after * above, before * below, after * below];
        let mut sum = [0.0_f32; 4];
        for at in 0..4 {
            for channel in 0..4 {
                sum[channel] += f32::from(texels[at][channel]) * weights[at];
            }
        }
        sum
    }

    // one pass over the shadow's reach; an outer shadow shows only outside `frame` and an
    // inset one only inside it
    fn fill_shadow(&mut self, shadow: ShadowFill, clip: Option<Rect>) {
        let ShadowFill {
            shape,
            blur,
            frame,
            inset,
            color,
        } = shadow;
        if color.alpha == 0 {
            return;
        }
        let shape = self.device_shape(shape);
        let frame = self.device_shape(frame);
        let clip = clip.map(|clip| self.device_shape(Shape::square(clip)));
        // the css blur radius is twice the gaussian's standard deviation
        let sigma = blur * self.scale / 2.0;
        let reach = if inset {
            frame
        } else {
            shape.outset(blur * self.scale)
        };
        let left = reach.x.floor().clamp(0.0, self.width as f32) as u32;
        let top = reach.y.floor().clamp(0.0, self.height as f32) as u32;
        let right = (reach.x + reach.width).ceil().clamp(0.0, self.width as f32) as u32;
        let bottom = (reach.y + reach.height)
            .ceil()
            .clamp(0.0, self.height as f32) as u32;
        let [left, top, right, bottom] = narrow([left, top, right, bottom], clip);
        let [left, top, right, bottom] = self.within_masks([left, top, right, bottom]);
        if left >= right || top >= bottom {
            return;
        }
        // an inset shadow fades out a few deviations inside its shape; an outer one hides
        // completely under its frame's whole_run on every row
        let hollow = if inset {
            let corner = shape
                .radii
                .iter()
                .fold(0.0_f32, |most, radius| most.max(radius.0).max(radius.1));
            let margin = 4.0 * sigma + 1.0 + corner * 0.3;
            [
                (shape.x + margin).ceil(),
                (shape.y + margin).ceil(),
                (shape.x + shape.width - margin).floor(),
                (shape.y + shape.height - margin).floor(),
            ]
        } else {
            [0.0; 4]
        };
        if !inset && frame.contains_whole_rect(left, top, right, bottom) {
            return;
        }
        if inset && sigma < 0.5 && shape.contains_whole_rect(left, top, right, bottom) {
            return;
        }
        if inset
            && hollow[0] < hollow[2]
            && hollow[1] < hollow[3]
            && left as f32 >= hollow[0]
            && right as f32 <= hollow[2]
            && top as f32 >= hollow[1]
            && bottom as f32 <= hollow[3]
        {
            return;
        }
        let frame_square = frame.is_square();
        let frame_touch_x = narrow_axis(left..right, frame.x, frame.width);
        let shape_touch_x = narrow_axis(left..right, shape.x, shape.width);
        let unmasked_all = self.masks_cover_rect(left, top, right, bottom);
        let stride = self.width as usize * 4;
        // rows clear of all four corner curves share one frame whole_run
        let (frame_st, frame_sb, straight_frame_whole) = {
            let top_c = frame.radii[0].1.max(frame.radii[1].1).min(frame.height);
            let bot_c = frame.radii[2].1.max(frame.radii[3].1).min(frame.height);
            let st = frame.y + top_c.max(0.5);
            let sb = frame.y + frame.height - bot_c.max(0.5);
            if st < sb {
                (st, sb, Some(frame.whole_run((st + sb) * 0.5, left..right)))
            } else {
                (0.0, 0.0, None)
            }
        };
        let shape_square = shape.is_square();
        // small rounded blurred shadows (e.g. repeated live status glows) share identical alpha masks
        if !shape_square
            && sigma >= 0.5
            && shape.x.fract() == 0.0
            && shape.y.fract() == 0.0
            && frame.x.fract() == 0.0
            && frame.y.fract() == 0.0
        {
            let reach_left = reach.x.floor() as i32;
            let reach_top = reach.y.floor() as i32;
            let reach_right = (reach.x + reach.width).ceil() as i32;
            let reach_bottom = (reach.y + reach.height).ceil() as i32;
            let mask_w = (reach_right - reach_left).max(0) as u32;
            let mask_h = (reach_bottom - reach_top).max(0) as u32;
            let mask_area = u64::from(mask_w) * u64::from(mask_h);
            let clip_area =
                u64::from(right.saturating_sub(left)) * u64::from(bottom.saturating_sub(top));
            if mask_w > 0
                && mask_h > 0
                && mask_area <= ShadowMasks::MAX_MASK_PIXELS
                && i32::try_from(left).is_ok_and(|l| l >= reach_left)
                && i32::try_from(top).is_ok_and(|t| t >= reach_top)
                && i32::try_from(right).is_ok_and(|r| r <= reach_right)
                && i32::try_from(bottom).is_ok_and(|b| b <= reach_bottom)
            {
                let local_shape = Shape {
                    x: shape.x - reach_left as f32,
                    y: shape.y - reach_top as f32,
                    ..shape
                };
                let local_frame = Shape {
                    x: frame.x - reach_left as f32,
                    y: frame.y - reach_top as f32,
                    ..frame
                };
                let key = shadow_mask_key(
                    local_shape,
                    local_frame,
                    sigma,
                    inset,
                    color.alpha,
                    mask_w,
                    mask_h,
                );
                let cached = SHADOW_MASKS.with(|cache| cache.borrow_mut().find(&key));
                let mask = if let Some(hit) = cached {
                    Some(hit)
                } else if mask_area <= 4096 || clip_area.saturating_mul(2) >= mask_area {
                    let rendered = render_shadow_mask(
                        local_shape,
                        local_frame,
                        sigma,
                        inset,
                        color.alpha,
                        mask_w,
                        mask_h,
                    );
                    SHADOW_MASKS.with(|cache| cache.borrow_mut().insert(key, rendered.clone()));
                    Some(rendered)
                } else {
                    None
                };
                if let Some(mask) = mask {
                    let mw = mask_w as usize;
                    let sx = (left as i32 - reach_left) as usize;
                    let count = (right - left) as usize;
                    if unmasked_all {
                        let src_rgb = u64::from(color.red)
                            | (u64::from(color.blue) << 16)
                            | (u64::from(color.green) << 32)
                            | (255_u64 << 48);
                        let solid = [color.red, color.green, color.blue, 255];
                        for pixel_y in top..bottom {
                            let sy = (pixel_y as i32 - reach_top) as usize;
                            let src = &mask[sy * mw + sx..sy * mw + sx + count];
                            let row_start = pixel_y as usize * stride + left as usize * 4;
                            let dst = &mut self.pixels[row_start..row_start + count * 4];
                            for (pixel, &alpha) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src) {
                                if alpha == 255 {
                                    *pixel = solid;
                                } else if alpha != 0 {
                                    let a = u64::from(alpha);
                                    blend_rgba_premul(pixel, src_rgb * a, 255 - a);
                                }
                            }
                        }
                    } else {
                        for pixel_y in top..bottom {
                            let sy = (pixel_y as i32 - reach_top) as usize;
                            let src = &mask[sy * mw + sx..sy * mw + sx + count];
                            for (offset, &alpha) in src.iter().enumerate() {
                                if alpha != 0 {
                                    self.blend_pixel(
                                        left + offset as u32,
                                        pixel_y,
                                        Color { alpha, ..color },
                                    );
                                }
                            }
                        }
                    }
                    return;
                }
            }
        }
        let (sharp_st, sharp_sb, straight_sharp_whole) = if !shape_square && sigma < 0.5 {
            let top_c = shape.radii[0].1.max(shape.radii[1].1).min(shape.height);
            let bot_c = shape.radii[2].1.max(shape.radii[3].1).min(shape.height);
            let st = shape.y + top_c.max(0.5);
            let sb = shape.y + shape.height - bot_c.max(0.5);
            if st < sb {
                (st, sb, Some(shape.whole_run((st + sb) * 0.5, left..right)))
            } else {
                (0.0, 0.0, None)
            }
        } else {
            (0.0, 0.0, None)
        };
        // straight-sided rows clear of corners and blur reach share identical rounded blur rows
        let shape_mid_y = shape.y + shape.height / 2.0;
        let rounded_straight_limit = if !shape_square && sigma >= 0.5 {
            let max_r = shape
                .radii
                .iter()
                .fold(0.0_f32, |most, &(rx, ry)| most.max((rx + ry) / 2.0))
                .min(shape.width / 2.0)
                .min(shape.height / 2.0);
            shape.height / 2.0 - max_r - 3.0 * sigma
        } else {
            -1.0
        };
        let mut straight_blurred_top: Option<BlurredRow> = None;
        let mut straight_blurred_bot: Option<BlurredRow> = None;
        let mut blurred = Blurred::new(shape, sigma, left..right);
        // skip the entire hollow or interior frame band in one jump when it spans left..right
        let skip_band = if inset
            && hollow[0] < hollow[2]
            && hollow[1] < hollow[3]
            && left as f32 >= hollow[0]
            && right as f32 <= hollow[2]
        {
            let mut s0 = (hollow[1].max(0.0) as u32).clamp(top, bottom);
            while s0 < bottom && (s0 as f32) < hollow[1] {
                s0 += 1;
            }
            let mut s1 = (hollow[3].max(0.0) as u32).clamp(s0, bottom);
            while s1 > s0 && ((s1 - 1) as f32 + 1.0) > hollow[3] {
                s1 -= 1;
            }
            s0..s1
        } else if !inset
            && let Some(ref straight) = straight_frame_whole
            && straight.start <= left
            && straight.end >= right
        {
            let mut s0 = ((frame_st - 0.5).ceil().max(0.0) as u32).clamp(top, bottom);
            while s0 < bottom && (s0 as f32 + 0.5) < frame_st {
                s0 += 1;
            }
            let mut s1 = (((frame_sb - 0.5).floor() + 1.0).max(0.0) as u32).clamp(s0, bottom);
            while s1 > s0 && ((s1 - 1) as f32 + 0.5) > frame_sb {
                s1 -= 1;
            }
            s0..s1
        } else {
            bottom..bottom
        };
        for pixel_y in (top..skip_band.start).chain(skip_band.end..bottom) {
            let row = pixel_y as f32;
            let y = row + 0.5;
            let frame_y_cov = if frame_square {
                blurred_axis(frame.y, frame.height, y, 0.0)
            } else {
                1.0
            };
            let frame_y_outside = if frame_square {
                frame_y_cov <= 0.0
            } else {
                frame.y - y >= 0.5 || y - frame.y - frame.height >= 0.5
            };
            if inset && frame_y_outside {
                continue;
            }
            let frame_whole = if frame_y_outside {
                left..left
            } else if let Some(ref straight) = straight_frame_whole
                && y >= frame_st
                && y <= frame_sb
            {
                straight.clone()
            } else {
                frame.whole_run(y, left..right)
            };
            let skipped = if inset {
                if row >= hollow[1] && row + 1.0 <= hollow[3] && hollow[0] < hollow[2] {
                    hollow[0].max(0.0) as u32..hollow[2].max(0.0) as u32
                } else {
                    0..0
                }
            } else {
                frame_whole.clone()
            };
            // skip per-row blur math when the whole clipped span hides inside frame or hollow
            if skipped.start <= left && skipped.end >= right {
                continue;
            }
            let blurred_row = if let Some(ref straight) = straight_sharp_whole
                && y >= sharp_st
                && y <= sharp_sb
            {
                BlurredRow::Sharp {
                    y,
                    y_outside: false,
                    whole: straight.clone(),
                }
            } else if rounded_straight_limit > 0.0
                && (y - shape_mid_y).abs() < rounded_straight_limit
            {
                if y - shape_mid_y > 0.0 {
                    straight_blurred_bot
                        .get_or_insert_with(|| blurred.row(y))
                        .clone()
                } else {
                    straight_blurred_top
                        .get_or_insert_with(|| blurred.row(y))
                        .clone()
                }
            } else {
                blurred.row(y)
            };
            if !inset {
                match blurred_row {
                    BlurredRow::Square(down) if down <= 0.0 => continue,
                    BlurredRow::Sharp {
                        y_outside: true, ..
                    } => continue,
                    _ => {}
                }
            }
            let frame_touch = if frame_y_outside {
                left..left
            } else {
                frame_touch_x.clone()
            };
            let settled: [(std::ops::Range<u32>, f32); 2] = match &blurred_row {
                BlurredRow::Square(down) => [(blurred.square_settled.clone(), *down), (0..0, 0.0)],
                BlurredRow::Sharp {
                    y_outside, whole, ..
                } => {
                    if *y_outside {
                        [(left..right, 0.0), (0..0, 0.0)]
                    } else {
                        [(whole.clone(), 1.0), (0..0, 0.0)]
                    }
                }
                BlurredRow::Rounded(halves, _) => {
                    [halves[0].settled.clone(), halves[1].settled.clone()]
                }
            };
            let (row_start, row_end) = if inset {
                (frame_touch.start, frame_touch.end)
            } else if matches!(blurred_row, BlurredRow::Sharp { .. }) {
                (shape_touch_x.start, shape_touch_x.end)
            } else {
                (left, right)
            };
            if row_start >= row_end {
                continue;
            }
            let unmasked = if unmasked_all {
                row_start..row_end
            } else {
                self.masks_whole_run(y, row_start..row_end)
            };
            let row_base = pixel_y as usize * stride;
            let mut pixel_x = row_start;
            while pixel_x < row_end {
                if skipped.contains(&pixel_x) {
                    pixel_x = skipped.end.min(row_end);
                    continue;
                }
                let settled_hit = if settled[0].0.contains(&pixel_x) {
                    Some((settled[0].0.end, settled[0].1))
                } else if settled[1].0.contains(&pixel_x) {
                    Some((settled[1].0.end, settled[1].1))
                } else {
                    None
                };
                if let Some((run_end, covered)) = settled_hit {
                    let alpha = if inset { 1.0 - covered } else { covered };
                    if alpha <= 0.0 {
                        pixel_x = run_end.min(row_end);
                        continue;
                    }
                    let shade_end = if inset {
                        frame_whole.contains(&pixel_x).then_some(frame_whole.end)
                    } else if frame_y_outside || pixel_x >= frame_touch.end {
                        Some(row_end)
                    } else if pixel_x < frame_touch.start {
                        Some(frame_touch.start)
                    } else {
                        None
                    };
                    if let Some(shade_end) = shade_end
                        && unmasked.contains(&pixel_x)
                    {
                        let span_end = run_end.min(shade_end).min(unmasked.end).min(row_end);
                        let drawn = color.scale_alpha(alpha.min(1.0));
                        if drawn.alpha != 0 {
                            let run =
                                row_base + pixel_x as usize * 4..row_base + span_end as usize * 4;
                            fill_solid_span(&mut self.pixels[run], drawn);
                        }
                        pixel_x = span_end;
                        continue;
                    }
                }
                let px = pixel_x;
                let x = px as f32 + 0.5;
                pixel_x += 1;
                let inside = if frame_y_outside {
                    0.0
                } else if frame_whole.contains(&px) {
                    1.0
                } else if frame_square {
                    frame_y_cov * blurred_axis(frame.x, frame.width, x, 0.0)
                } else if frame.x - x >= 0.5 || x - frame.x - frame.width >= 0.5 {
                    0.0
                } else {
                    frame.coverage((x, y))
                };
                let shade = if inset { inside } else { 1.0 - inside };
                if shade <= 0.0 {
                    continue;
                }
                let covered = blurred.at(&blurred_row, px);
                let alpha = shade * if inset { 1.0 - covered } else { covered };
                if alpha > 0.0 {
                    let drawn = color.scale_alpha(alpha.min(1.0));
                    if unmasked.contains(&px) {
                        let at = row_base + px as usize * 4;
                        let pixel: &mut [u8; 4] = (&mut self.pixels[at..at + 4])
                            .try_into()
                            .expect("four bytes per pixel");
                        blend_rgba(pixel, drawn);
                    } else {
                        self.blend_pixel(px, pixel_y, drawn);
                    }
                }
            }
        }
    }

    fn push_mask(&mut self, shape: Shape) {
        let device = self.device_shape(shape);
        self.masks.push(Mask::Rounded(device));
    }

    // a clip-path region relative to the border box corner at `origin`
    fn push_clip_path(&mut self, region: &crate::clip_path::ClipRegion, origin: (f32, f32)) {
        use crate::clip_path::ClipRegion;
        match region {
            ClipRegion::Rounded(rect, radii) => {
                self.push_mask(Shape::from_rect(translate_rect(*rect, origin), *radii));
            }
            ClipRegion::Polygon { even_odd, points } => {
                let device = |(x, y): (f32, f32)| {
                    (
                        (x + origin.0 - self.shift.0) * self.scale,
                        (y + origin.1 - self.shift.1) * self.scale,
                    )
                };
                let points = points.iter().copied().map(device).collect();
                self.masks.push(Mask::Polygon {
                    even_odd: *even_odd,
                    points,
                });
            }
            ClipRegion::Path {
                even_odd,
                offset,
                segments,
            } => {
                let matrix = [
                    self.scale,
                    0.0,
                    0.0,
                    self.scale,
                    (origin.0 + offset.0 - self.shift.0) * self.scale,
                    (origin.1 + offset.1 - self.shift.1) * self.scale,
                ];
                let mask = match crate::svg::path_coverage(
                    segments,
                    matrix,
                    None,
                    *even_odd,
                    (self.width, self.height),
                ) {
                    Some(cov) if cov.left >= 0 && cov.top >= 0 => Mask::Alpha {
                        left: cov.left as u32,
                        top: cov.top as u32,
                        width: cov.width as u32,
                        alpha: cov.values,
                    },
                    Some(cov) => {
                        let full_w = self.width as usize;
                        let full_h = self.height as usize;
                        let mut alpha = vec![0_u8; full_w.saturating_mul(full_h)];
                        for (idx, &v) in cov.values.iter().enumerate() {
                            if v == 0 {
                                continue;
                            }
                            let x = cov.left + (idx % cov.width) as i32;
                            let y = cov.top + (idx / cov.width) as i32;
                            if x >= 0 && y >= 0 && (x as usize) < full_w && (y as usize) < full_h {
                                alpha[y as usize * full_w + x as usize] = v;
                            }
                        }
                        Mask::Alpha {
                            left: 0,
                            top: 0,
                            width: self.width,
                            alpha,
                        }
                    }
                    None => Mask::Alpha {
                        left: 0,
                        top: 0,
                        width: 0,
                        alpha: Vec::new(),
                    },
                };
                self.masks.push(mask);
            }
        }
    }

    fn mask_bounds_rect(&self, layout_box: &LayoutBox, rect: Rect) -> Rect {
        let expands = layout_box.masks.iter().any(|layer| {
            layer.clip == MaskBox::NoClip || matches!(layer.image, LayerImage::SvgMaskScene(_))
        });
        if expands {
            let offset = (rect.x - layout_box.rect.x, rect.y - layout_box.rect.y);
            let subtree = subtree_bounds(layout_box, Around(offset.0, offset.1));
            union_rect(rect, subtree)
        } else {
            rect
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn build_image_mask(
        &self,
        layout_box: &LayoutBox,
        images: &[ImageLayer],
        rect: Rect,
        bounds_rect: Rect,
    ) -> Mask {
        let Some(bounds) = DeviceBounds::of(self, bounds_rect, None) else {
            return Mask::Alpha {
                left: 0,
                top: 0,
                width: 0,
                alpha: Vec::new(),
            };
        };
        let bw = bounds.right - bounds.left;
        let bh = bounds.bottom - bounds.top;
        let count = bw as usize * bh as usize;
        let mut acc = vec![0.0_f32; count];
        let border = layout_box.border.widths;
        let border_insets = [border.top, border.right, border.bottom, border.left];
        let full_layout_rect = Rect {
            x: self.shift.0 + bounds.left as f32 / self.scale,
            y: self.shift.1 + bounds.top as f32 / self.scale,
            width: bw as f32 / self.scale,
            height: bh as f32 / self.scale,
        };
        for (rev_idx, layer) in layout_box.masks.iter().rev().enumerate() {
            let content_insets = layer.mask_insets.as_deref().copied().unwrap_or([0.0; 4]);
            let origin_rect = mask_origin_rect(rect, border_insets, content_insets, layer.origin);
            let clip_shape = mask_clip_shape(
                rect,
                layout_box.radii,
                border_insets,
                content_insets,
                layer.clip,
                full_layout_rect,
            );
            let src = match &layer.image {
                LayerImage::None | LayerImage::SvgMask(_) => vec![0.0_f32; count],
                LayerImage::SvgMaskScene(scene) => {
                    let img = crate::svg::rasterize_mask_scene(
                        scene,
                        origin_rect,
                        (bounds.left, bounds.top, bw, bh),
                        self.scale,
                    );
                    let use_alpha = match layer.mode {
                        MaskMode::Alpha => true,
                        MaskMode::Luminance => false,
                        MaskMode::MatchSource => scene.alpha_mode,
                    };
                    img.pixels
                        .iter()
                        .map(|m| {
                            if m.alpha == 0 {
                                return 0.0;
                            }
                            let ma = f32::from(m.alpha) / 255.0;
                            if use_alpha {
                                ma
                            } else {
                                let lum = (0.2126 * f32::from(m.red)
                                    + 0.7152 * f32::from(m.green)
                                    + 0.0722 * f32::from(m.blue))
                                    / 255.0;
                                (lum * ma).clamp(0.0, 1.0)
                            }
                        })
                        .collect()
                }
                LayerImage::Gradient(_) | LayerImage::Url(_) => {
                    let mut scratch = self.layer(bounds);
                    paint_single_mask_layer(
                        &mut scratch,
                        layer,
                        layout_box,
                        images,
                        origin_rect,
                        clip_shape,
                        layout_box.font_size,
                    );
                    let use_luminance = layer.mode == MaskMode::Luminance;
                    let cov = scratch
                        .pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|p| {
                            if use_luminance {
                                ((0.2126 * f32::from(p[0])
                                    + 0.7152 * f32::from(p[1])
                                    + 0.0722 * f32::from(p[2]))
                                    / 255.0)
                                    .clamp(0.0, 1.0)
                            } else {
                                f32::from(p[3]) / 255.0
                            }
                        })
                        .collect();
                    recycle_layer(scratch.pixels);
                    cov
                }
            };
            crate::svg::combine_mask_alpha(&mut acc, &src, rev_idx == 0, layer.composite);
        }
        let alpha = acc
            .into_iter()
            .map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
            .collect();
        Mask::Alpha {
            left: bounds.left,
            top: bounds.top,
            width: bw,
            alpha,
        }
    }

    // the mask layers paint and composite according to css masking level 1
    fn push_image_mask(&mut self, layout_box: &LayoutBox, images: &[ImageLayer], rect: Rect) {
        let bounds_rect = self.mask_bounds_rect(layout_box, rect);
        let mask = self.build_image_mask(layout_box, images, rect, bounds_rect);
        self.masks.push(mask);
    }

    // background-clip: text, the coverage of every glyph the box and its subtree draw, whatever
    // their fill
    fn push_glyph_mask(
        &mut self,
        layout_box: &LayoutBox,
        inline_runs: Option<&[TextRun]>,
        bounds: Option<DeviceBounds>,
        offset: (f32, f32),
    ) {
        fn silhouettes(layer: &mut Canvas, layout_box: &LayoutBox, offset: (f32, f32)) {
            let inside = layout_box.inside(offset);
            for run in &layout_box.text {
                let solid = TextRun {
                    color: Color::opaque(0, 0, 0),
                    ..run.clone()
                };
                paint_glyphs(layer, &solid, None, (inside.0, inside.1), true);
            }
            for child in &layout_box.children {
                silhouettes(layer, child, visual_offset_for(child, inside));
            }
        }
        let mask = match bounds {
            Some(bounds) => {
                let mut layer = self.layer(bounds);
                if let Some(runs) = inline_runs {
                    for run in runs {
                        let solid = TextRun {
                            color: Color::opaque(0, 0, 0),
                            ..run.clone()
                        };
                        paint_glyphs(&mut layer, &solid, None, offset, true);
                    }
                } else {
                    silhouettes(&mut layer, layout_box, offset);
                }
                let alpha = layer
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|pixel| pixel[3])
                    .collect();
                recycle_layer(layer.pixels);
                Mask::Alpha {
                    left: bounds.left,
                    top: bounds.top,
                    width: bounds.right - bounds.left,
                    alpha,
                }
            }
            None => Mask::Alpha {
                left: 0,
                top: 0,
                width: 0,
                alpha: Vec::new(),
            },
        };
        self.masks.push(mask);
    }

    fn pop_mask(&mut self) {
        self.masks.pop();
    }

    fn mask_at(&self, x: u32, y: u32) -> f32 {
        mask_coverage(&self.masks, (x as f32 + 0.5, y as f32 + 0.5))
    }

    // without the rows and columns on which a mask lets nothing through
    fn within_masks(&self, bounds: [u32; 4]) -> [u32; 4] {
        self.masks.iter().fold(bounds, |bounds, mask| match mask {
            Mask::Rounded(shape) | Mask::Background(shape) => narrow(bounds, Some(*shape)),
            _ => bounds,
        })
    }

    fn masks_cover_rect(&self, left: u32, top: u32, right: u32, bottom: u32) -> bool {
        self.masks.is_empty()
            || self.masks.iter().all(|mask| match mask {
                Mask::Rounded(shape) | Mask::Background(shape) => {
                    shape.contains_whole_rect(left, top, right, bottom)
                }
                _ => false,
            })
    }

    fn masks_whole_run(&self, row: f32, pixels: std::ops::Range<u32>) -> std::ops::Range<u32> {
        if self.masks.is_empty() || pixels.is_empty() {
            return pixels;
        }
        let mut run = pixels;
        for mask in &self.masks {
            match mask {
                Mask::Rounded(shape) => run = shape.runs(row, run).1,
                Mask::Background(shape) => run = shape.whole_run(row, run),
                _ => return run.start..run.start,
            }
            if run.is_empty() {
                return run;
            }
        }
        run
    }

    fn blend_pixel(&mut self, x: u32, y: u32, color: Color) {
        let index = ((y * self.width + x) * 4) as usize;
        let pixel: &mut [u8; 4] = (&mut self.pixels[index..index + 4])
            .try_into()
            .expect("four bytes per pixel");
        let mut blended = *pixel;
        self.blend_onto(&mut blended, (x, y), color);
        self.pixels[index..index + 4].copy_from_slice(&blended);
    }

    // the same for a pixel of this surface that is held elsewhere for now
    fn blend_onto(&self, pixel: &mut [u8; 4], (x, y): (u32, u32), color: Color) {
        let color = if self.masks.is_empty() {
            color
        } else {
            let coverage = self.mask_at(x, y);
            if coverage <= 0.0 {
                return;
            }
            color.scale_alpha(coverage)
        };
        blend_rgba(pixel, color);
    }

    // a transparent surface covering only the device pixels in bounds, aligned to this one
    // so compositing copies pixel for pixel
    fn layer(&self, bounds: DeviceBounds) -> Canvas {
        self.layer_shown_in(bounds, bounds)
    }

    // the same when only the rows of shown, which lie within bounds, are painted and composited
    fn layer_shown_in(&self, bounds: DeviceBounds, shown: DeviceBounds) -> Canvas {
        let width = bounds.right - bounds.left;
        let height = bounds.bottom - bounds.top;
        let stride = width as usize * 4;
        let rows = (shown.top - bounds.top) as usize..(shown.bottom - bounds.top) as usize;
        let pixels = take_layer_buffer(
            stride * height as usize,
            rows.start * stride..rows.end * stride,
        );
        Canvas {
            width,
            height,
            scale: self.scale,
            background: Color::transparent(),
            opaque: false,
            pixels: pixels.into(),
            shift: (
                self.shift.0 + bounds.left as f32 / self.scale,
                self.shift.1 + bounds.top as f32 / self.scale,
            ),
            page_scrollbars: self.page_scrollbars,
            nudge: self.nudge,
            grid: self.grid,
            masks: Vec::new(),
            revision: Revision::default(),
            planes: None,
            shows: Shows::All,
            sheet: None,
        }
    }

    // a transparent surface over the device pixels `rect` touches, aligned to this one but
    // free to reach past its edges, as a filter that spreads needs
    fn aligned_layer(&self, rect: Rect) -> Canvas {
        let left = ((rect.x - self.shift.0) * self.scale).floor();
        let top = ((rect.y - self.shift.1) * self.scale).floor();
        let right = ((rect.x + rect.width - self.shift.0) * self.scale).ceil();
        let bottom = ((rect.y + rect.height - self.shift.1) * self.scale).ceil();
        let width = (right - left).max(1.0) as u32;
        let height = (bottom - top).max(1.0) as u32;
        let pixels = clear_layer_buffer(width as usize * height as usize * 4);
        Canvas {
            width,
            height,
            scale: self.scale,
            background: Color::transparent(),
            opaque: false,
            pixels: pixels.into(),
            shift: (
                self.shift.0 + left / self.scale,
                self.shift.1 + top / self.scale,
            ),
            page_scrollbars: self.page_scrollbars,
            nudge: self.nudge,
            grid: self.grid,
            masks: Vec::new(),
            revision: Revision::default(),
            planes: None,
            shows: Shows::All,
            sheet: None,
        }
    }

    fn extent(&self) -> Rect {
        Rect {
            x: self.shift.0,
            y: self.shift.1,
            width: self.width as f32 / self.scale,
            height: self.height as f32 / self.scale,
        }
    }

    // draws a premultiplied layer aligned to this surface over it, inside the bounds, at the
    // given group opacity
    fn composite(&mut self, layer: Canvas, bounds: DeviceBounds, opacity: f32) {
        self.composite_pixels(
            &layer.pixels,
            layer.width,
            layer.height,
            layer.shift,
            bounds,
            opacity,
        );
        recycle_layer(layer.pixels);
    }

    fn composite_pixels(
        &mut self,
        pixels: &[u8],
        layer_width: u32,
        layer_height: u32,
        layer_shift: (f32, f32),
        bounds: DeviceBounds,
        opacity: f32,
    ) {
        let factor = (opacity.clamp(0.0, 1.0) * 256.0).round() as u32;
        let stride = self.width as usize * 4;
        let layer_stride = layer_width as usize * 4;
        let origin = |from: f32, to: f32| ((from - to) * self.scale).round() as i64;
        let origin = (
            origin(layer_shift.0, self.shift.0),
            origin(layer_shift.1, self.shift.1),
        );
        let left = i64::from(bounds.left).max(origin.0);
        let right = i64::from(bounds.right).min(origin.0 + i64::from(layer_width));
        let top = i64::from(bounds.top).max(origin.1);
        let bottom = i64::from(bounds.bottom).min(origin.1 + i64::from(layer_height));
        if right <= left || bottom <= top {
            return;
        }
        let bounds = DeviceBounds {
            left: left as u32,
            top: top as u32,
            right: right as u32,
            bottom: bottom as u32,
        };
        let unmasked_all =
            self.masks_cover_rect(bounds.left, bounds.top, bounds.right, bounds.bottom);
        let first = (top - origin.1) as usize * layer_stride + (left - origin.0) as usize * 4;
        for (row, source_row) in
            (bounds.top..bounds.bottom).zip(pixels[first..].chunks(layer_stride))
        {
            let unmasked = if unmasked_all {
                bounds.left..bounds.right
            } else {
                self.masks_whole_run(row as f32 + 0.5, bounds.left..bounds.right)
            };
            let start = row as usize * stride + bounds.left as usize * 4;
            let end = row as usize * stride + bounds.right as usize * 4;
            let target = self.pixels[start..end].as_chunks_mut::<4>().0;
            let source = &source_row.as_chunks::<4>().0[..target.len()];
            let whole =
                (unmasked.start - bounds.left) as usize..(unmasked.end - bounds.left) as usize;
            crate::blend::lay_over(&mut target[whole.clone()], &source[whole.clone()], factor);
            for column in (0..whole.start).chain(whole.end..target.len()) {
                if source[column][3] == 0 {
                    continue;
                }
                let center = (
                    (bounds.left as usize + column) as f32 + 0.5,
                    row as f32 + 0.5,
                );
                let factor = (factor as f32 * mask_coverage(&self.masks, center)).round() as u32;
                crate::blend::lay_one(&mut target[column], source[column], factor);
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn composite_blended(
        &mut self,
        layer: Canvas,
        bounds: DeviceBounds,
        opacity: f32,
        mode: BlendMode,
    ) {
        self.composite_pixels_blended(
            &layer.pixels,
            layer.width,
            layer.height,
            layer.shift,
            bounds,
            opacity,
            mode,
        );
        recycle_layer(layer.pixels);
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn composite_pixels_blended(
        &mut self,
        pixels: &[u8],
        layer_width: u32,
        layer_height: u32,
        layer_shift: (f32, f32),
        bounds: DeviceBounds,
        opacity: f32,
        mode: BlendMode,
    ) {
        let base_factor = opacity.clamp(0.0, 1.0);
        let stride = self.width as usize * 4;
        let layer_stride = layer_width as usize * 4;
        let origin = |from: f32, to: f32| ((from - to) * self.scale).round() as i64;
        let origin = (
            origin(layer_shift.0, self.shift.0),
            origin(layer_shift.1, self.shift.1),
        );
        let left = i64::from(bounds.left).max(origin.0);
        let right = i64::from(bounds.right).min(origin.0 + i64::from(layer_width));
        let top = i64::from(bounds.top).max(origin.1);
        let bottom = i64::from(bounds.bottom).min(origin.1 + i64::from(layer_height));
        if right <= left || bottom <= top {
            return;
        }
        let bounds = DeviceBounds {
            left: left as u32,
            top: top as u32,
            right: right as u32,
            bottom: bottom as u32,
        };
        let unmasked_all =
            self.masks_cover_rect(bounds.left, bounds.top, bounds.right, bounds.bottom);
        let first = (top - origin.1) as usize * layer_stride + (left - origin.0) as usize * 4;
        for (row, source_row) in
            (bounds.top..bounds.bottom).zip(pixels[first..].chunks(layer_stride))
        {
            let unmasked = if unmasked_all {
                bounds.left..bounds.right
            } else {
                self.masks_whole_run(row as f32 + 0.5, bounds.left..bounds.right)
            };
            let start = row as usize * stride + bounds.left as usize * 4;
            let end = row as usize * stride + bounds.right as usize * 4;
            for (column, (target, source)) in self.pixels[start..end]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(source_row.as_chunks::<4>().0.iter())
                .enumerate()
            {
                if source[3] == 0 {
                    continue;
                }
                let px = bounds.left + column as u32;
                let factor = if unmasked.contains(&px) {
                    base_factor
                } else {
                    let center = (px as f32 + 0.5, row as f32 + 0.5);
                    base_factor * mask_coverage(&self.masks, center)
                };
                let src = [
                    f32::from(source[0]),
                    f32::from(source[1]),
                    f32::from(source[2]),
                    f32::from(source[3]),
                ];
                blend_premultiplied_over(target, src, factor, mode);
            }
        }
    }
}

#[inline]
fn blend_lum(c: [f32; 3]) -> f32 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

#[inline]
fn blend_sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

#[inline]
fn blend_clip_color(mut c: [f32; 3]) -> [f32; 3] {
    let l = blend_lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    if n < 0.0 {
        let d = l - n;
        if d > 0.0 {
            for ch in &mut c {
                *ch = l + ((*ch - l) * l) / d;
            }
        }
    }
    if x > 1.0 {
        let d = x - l;
        if d > 0.0 {
            for ch in &mut c {
                *ch = l + ((*ch - l) * (1.0 - l)) / d;
            }
        }
    }
    c
}

#[inline]
fn blend_set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - blend_lum(c);
    blend_clip_color([c[0] + d, c[1] + d, c[2] + d])
}

#[inline]
fn blend_set_sat(c: [f32; 3], s: f32) -> [f32; 3] {
    let mut order = [0usize, 1, 2];
    if c[order[0]] > c[order[1]] {
        order.swap(0, 1);
    }
    if c[order[1]] > c[order[2]] {
        order.swap(1, 2);
    }
    if c[order[0]] > c[order[1]] {
        order.swap(0, 1);
    }
    let [min_i, mid_i, max_i] = order;
    let mut out = [0.0_f32; 3];
    if c[max_i] > c[min_i] {
        out[mid_i] = ((c[mid_i] - c[min_i]) * s) / (c[max_i] - c[min_i]);
        out[max_i] = s;
    }
    out
}

#[inline]
fn blend_channel(mode: BlendMode, b: f32, s: f32) -> f32 {
    match mode {
        BlendMode::Normal => s,
        BlendMode::Multiply => b * s,
        BlendMode::Screen => b + s - b * s,
        BlendMode::Overlay => {
            if b <= 0.5 {
                2.0 * b * s
            } else {
                1.0 - 2.0 * (1.0 - b) * (1.0 - s)
            }
        }
        BlendMode::Darken => b.min(s),
        BlendMode::Lighten => b.max(s),
        BlendMode::ColorDodge => {
            if b == 0.0 {
                0.0
            } else if s >= 1.0 {
                1.0
            } else {
                (b / (1.0 - s)).min(1.0)
            }
        }
        BlendMode::ColorBurn => {
            if b >= 1.0 {
                1.0
            } else if s == 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - b) / s).min(1.0)
            }
        }
        BlendMode::HardLight => {
            if s <= 0.5 {
                2.0 * b * s
            } else {
                1.0 - 2.0 * (1.0 - b) * (1.0 - s)
            }
        }
        BlendMode::SoftLight => {
            if s <= 0.5 {
                b - (1.0 - 2.0 * s) * b * (1.0 - b)
            } else {
                let d = if b <= 0.25 {
                    ((16.0 * b - 12.0) * b + 4.0) * b
                } else {
                    b.sqrt()
                };
                b + (2.0 * s - 1.0) * (d - b)
            }
        }
        BlendMode::Difference => (b - s).abs(),
        BlendMode::Exclusion => b + s - 2.0 * b * s,
        BlendMode::Hue
        | BlendMode::Saturation
        | BlendMode::Color
        | BlendMode::Luminosity
        | BlendMode::PlusLighter => s,
    }
}

#[inline]
fn blend_rgb(mode: BlendMode, cb: [f32; 3], cs: [f32; 3]) -> [f32; 3] {
    match mode {
        BlendMode::Hue => blend_set_lum(blend_set_sat(cs, blend_sat(cb)), blend_lum(cb)),
        BlendMode::Saturation => blend_set_lum(blend_set_sat(cb, blend_sat(cs)), blend_lum(cb)),
        BlendMode::Color => blend_set_lum(cs, blend_lum(cb)),
        BlendMode::Luminosity => blend_set_lum(cb, blend_lum(cs)),
        _ => [
            blend_channel(mode, cb[0], cs[0]),
            blend_channel(mode, cb[1], cs[1]),
            blend_channel(mode, cb[2], cs[2]),
        ],
    }
}

// premultiplied source-over compositing after blending unpremultiplied source against backdrop
#[inline]
pub(crate) fn blend_premultiplied_over(
    dst: &mut [u8; 4],
    src: [f32; 4],
    factor: f32,
    mode: BlendMode,
) {
    let sa = (src[3] * factor / 255.0).clamp(0.0, 1.0);
    if sa <= 0.0 || src[3] <= 0.0 {
        return;
    }
    let cs = [
        (src[0] / src[3]).clamp(0.0, 1.0),
        (src[1] / src[3]).clamp(0.0, 1.0),
        (src[2] / src[3]).clamp(0.0, 1.0),
    ];
    let ba = f32::from(dst[3]) / 255.0;
    if mode == BlendMode::PlusLighter {
        let out_a = (sa + ba).min(1.0);
        dst[0] = (sa * cs[0] * 255.0 + f32::from(dst[0]))
            .round()
            .clamp(0.0, 255.0) as u8;
        dst[1] = (sa * cs[1] * 255.0 + f32::from(dst[1]))
            .round()
            .clamp(0.0, 255.0) as u8;
        dst[2] = (sa * cs[2] * 255.0 + f32::from(dst[2]))
            .round()
            .clamp(0.0, 255.0) as u8;
        dst[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
        return;
    }
    if ba <= 0.0 {
        dst[0] = (sa * cs[0] * 255.0).round().clamp(0.0, 255.0) as u8;
        dst[1] = (sa * cs[1] * 255.0).round().clamp(0.0, 255.0) as u8;
        dst[2] = (sa * cs[2] * 255.0).round().clamp(0.0, 255.0) as u8;
        dst[3] = (sa * 255.0).round().clamp(0.0, 255.0) as u8;
        return;
    }
    let dst_a = f32::from(dst[3]);
    let cb = [
        (f32::from(dst[0]) / dst_a).clamp(0.0, 1.0),
        (f32::from(dst[1]) / dst_a).clamp(0.0, 1.0),
        (f32::from(dst[2]) / dst_a).clamp(0.0, 1.0),
    ];
    let blended = blend_rgb(mode, cb, cs);
    let out_a = sa + ba * (1.0 - sa);
    let inv_sa = 1.0 - sa;
    let inv_ba = 1.0 - ba;
    for i in 0..3 {
        let c_eff = inv_ba * cs[i] + ba * blended[i];
        let out_p = sa * c_eff + ba * inv_sa * cb[i];
        dst[i] = (out_p * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    dst[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

const MAX_POOLED_LAYERS: usize = 4;
// a 4k window's worth each, twice for a group in a group
const MAX_POOLED_LAYER_BYTES: usize = 34 * 1024 * 1024;
const MAX_POOLED_LAYER_TOTAL_BYTES: usize = 2 * MAX_POOLED_LAYER_BYTES;

fn clear_layer_buffer(len: usize) -> Vec<u8> {
    take_layer_buffer(len, 0..len)
}

// only the bytes in clear are sure to be zero: the others may hold what an earlier layer left
fn take_layer_buffer(len: usize, clear: std::ops::Range<usize>) -> Vec<u8> {
    let pooled = LAYER_BUFFERS.with(|pool| {
        let mut pool = pool.borrow_mut();
        // the smallest that fits, so small blurs do not claim full-window buffers
        let fits = (pool.iter().enumerate())
            .filter(|(_, buffer)| buffer.capacity() >= len)
            .min_by_key(|(_, buffer)| buffer.capacity())
            .map(|(index, _)| index);
        fits.map(|index| pool.swap_remove(index))
    });
    let Some(mut pixels) = pooled else {
        // the system hands out memory that is zero, and only what is used of it costs time
        return vec![0; len];
    };
    pixels.resize(len, 0);
    pixels[clear].fill(0);
    pixels
}

fn recycle_layer(pixels: impl Into<Vec<u8>>) {
    let pixels = pixels.into();
    let capacity = pixels.capacity();
    if capacity == 0 || capacity > MAX_POOLED_LAYER_BYTES {
        return;
    }
    LAYER_BUFFERS.with(|pool| {
        let mut pool = pool.borrow_mut();
        pool.push(pixels);
        // the smallest are the cheapest to make again
        pool.sort_unstable_by_key(|buffer| std::cmp::Reverse(buffer.capacity()));
        pool.truncate(MAX_POOLED_LAYERS);
        while pool.iter().map(Vec::capacity).sum::<usize>() > MAX_POOLED_LAYER_TOTAL_BYTES {
            pool.pop();
        }
    });
}

pub(crate) fn forget_layer_buffers() {
    LAYER_BUFFERS.with(|pool| std::mem::take(&mut *pool.borrow_mut()));
}

pub(crate) fn forget_layers() {
    forget_layer_buffers();
    SVG_RASTERS.with(|rasters| {
        let mut rasters = rasters.borrow_mut();
        rasters.entries.clear();
        rasters.entries.shrink_to_fit();
    });
    crate::filter::forget_filtered();
    VECTOR_SCENES.with(|scenes| scenes.take());
    TEXT_SHADOWS.with(|shadows| {
        let mut shadows = shadows.borrow_mut();
        shadows.entries.clear();
        shadows.entries.shrink_to_fit();
        shadows.bytes = 0;
    });
    SHADOW_MASKS.with(|masks| {
        let mut masks = masks.borrow_mut();
        masks.entries.clear();
        masks.entries.shrink_to_fit();
        masks.bytes = 0;
    });
}
// a transformed subtree larger than this renders at reduced resolution instead of failing
const MAX_TRANSFORM_LAYER_PIXELS: f32 = 16_000_000.0;
const MAX_FINE_LAYER_PIXELS: f32 = 4_000_000.0;

thread_local! {
    static LAYER_BUFFERS: std::cell::RefCell<Vec<Vec<u8>>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn linear_step_at(
    px: u32,
    corner_x: f32,
    start_x: f32,
    axis_x: f32,
    y_term: f32,
    first: f32,
    steps_per: f32,
    last_idx: usize,
) -> usize {
    let x = px as f32 + 0.5 - corner_x;
    let offset = (x - start_x) * axis_x + y_term;
    (((offset - first) * steps_per) as u32 as usize).min(last_idx)
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn fill_linear_opaque_runs(
    pixels: &mut [[u8; 4]],
    table: &RampTable,
    base_x: u32,
    corner_x: f32,
    start_x: f32,
    axis_x: f32,
    y_term: f32,
    first: f32,
) {
    let n = pixels.len();
    let rgba = &table.rgba;
    let run_start = &table.run_start;
    let run_end = &table.run_end;
    let steps_per = table.steps_per_offset;
    let last_idx = rgba.len() - 1;
    let inv_axis_x = 1.0 / axis_x;
    let inv_steps = 1.0 / steps_per;
    let mut pos = 0usize;
    while pos < n {
        let cur_step = linear_step_at(
            base_x + pos as u32,
            corner_x,
            start_x,
            axis_x,
            y_term,
            first,
            steps_per,
            last_idx,
        );
        let r_lo = usize::from(run_start[cur_step]);
        let r_hi = usize::from(run_end[cur_step]);
        let boundary = if axis_x > 0.0 {
            first + (r_hi + 1) as f32 * inv_steps
        } else {
            first + r_lo as f32 * inv_steps
        };
        let edge_px = (boundary - y_term) * inv_axis_x + start_x + corner_x - 0.5;
        let raw = edge_px as i32 - base_x as i32 + 1;
        let mut end = if raw <= pos as i32 + 1 {
            pos + 1
        } else if raw >= n as i32 {
            n
        } else {
            raw as usize
        };
        while end > pos + 1 {
            let s = linear_step_at(
                base_x + (end - 1) as u32,
                corner_x,
                start_x,
                axis_x,
                y_term,
                first,
                steps_per,
                last_idx,
            );
            if s >= r_lo && s <= r_hi {
                break;
            }
            end -= 1;
        }
        while end < n {
            let s = linear_step_at(
                base_x + end as u32,
                corner_x,
                start_x,
                axis_x,
                y_term,
                first,
                steps_per,
                last_idx,
            );
            if s < r_lo || s > r_hi {
                break;
            }
            end += 1;
        }
        let c = rgba[cur_step];
        if end - pos >= 4 {
            fill_solid_span(
                pixels[pos..end].as_flattened_mut(),
                Color {
                    red: c[0],
                    green: c[1],
                    blue: c[2],
                    alpha: 255,
                },
            );
        } else {
            pixels[pos..end].fill(c);
        }
        pos = end;
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn fill_linear_premul_runs(
    pixels: &mut [[u8; 4]],
    table: &RampTable,
    base_x: u32,
    corner_x: f32,
    start_x: f32,
    axis_x: f32,
    y_term: f32,
    first: f32,
) {
    let n = pixels.len();
    let premul = &table.premul;
    let run_start = &table.run_start;
    let run_end = &table.run_end;
    let steps_per = table.steps_per_offset;
    let last_idx = premul.len() - 1;
    let inv_axis_x = 1.0 / axis_x;
    let inv_steps = 1.0 / steps_per;
    let mut pos = 0usize;
    while pos < n {
        let cur_step = linear_step_at(
            base_x + pos as u32,
            corner_x,
            start_x,
            axis_x,
            y_term,
            first,
            steps_per,
            last_idx,
        );
        let r_lo = usize::from(run_start[cur_step]);
        let r_hi = usize::from(run_end[cur_step]);
        let boundary = if axis_x > 0.0 {
            first + (r_hi + 1) as f32 * inv_steps
        } else {
            first + r_lo as f32 * inv_steps
        };
        let edge_px = (boundary - y_term) * inv_axis_x + start_x + corner_x - 0.5;
        let raw = edge_px as i32 - base_x as i32 + 1;
        let mut end = if raw <= pos as i32 + 1 {
            pos + 1
        } else if raw >= n as i32 {
            n
        } else {
            raw as usize
        };
        while end > pos + 1 {
            let s = linear_step_at(
                base_x + (end - 1) as u32,
                corner_x,
                start_x,
                axis_x,
                y_term,
                first,
                steps_per,
                last_idx,
            );
            if s >= r_lo && s <= r_hi {
                break;
            }
            end -= 1;
        }
        while end < n {
            let s = linear_step_at(
                base_x + end as u32,
                corner_x,
                start_x,
                axis_x,
                y_term,
                first,
                steps_per,
                last_idx,
            );
            if s < r_lo || s > r_hi {
                break;
            }
            end += 1;
        }
        let entry = premul[cur_step];
        if entry.inv == 0 {
            pixels[pos..end].fill(entry.rgba);
        } else if entry.inv < 255 {
            if end - pos >= 8 {
                let c = Color {
                    red: entry.rgba[0],
                    green: entry.rgba[1],
                    blue: entry.rgba[2],
                    alpha: entry.rgba[3],
                };
                fill_solid_span(pixels[pos..end].as_flattened_mut(), c);
            } else {
                let inv = u64::from(entry.inv);
                for pixel in &mut pixels[pos..end] {
                    blend_rgba_premul_biased(pixel, entry.premul_biased, inv);
                }
            }
        }
        pos = end;
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn fill_radial_premul_half(
    pixels: &mut [[u8; 4]],
    half_start: u32,
    increasing: bool,
    ramp: &Ramp,
    table: &RampTable,
    corner_x: f32,
    center_x: f32,
    radius_x: f32,
    dy2: f32,
    vis_sq_hi: f32,
    first: f32,
    last: f32,
) {
    let n = pixels.len();
    if n == 0 {
        return;
    }
    let premul = &table.premul;
    let run_start = &table.run_start;
    let run_end = &table.run_end;
    let steps_per = table.steps_per_offset;
    let inv_steps = 1.0 / steps_per;
    let eval_step = |px: u32| -> (Option<usize>, f32) {
        let x = px as f32 + 0.5 - corner_x;
        let dx = (x - center_x) / radius_x;
        let d2 = dx * dx + dy2;
        if d2 >= vis_sq_hi {
            return (None, -1.0);
        }
        let dist = d2.sqrt();
        if dist >= last {
            return (None, -1.0);
        }
        let step = ((dist - first) * steps_per) as u32 as usize;
        if step < premul.len() {
            (Some(step), dist)
        } else {
            (None, dist)
        }
    };
    let mut pos = 0usize;
    let mut cur_eval = eval_step(half_start);
    let limit_sq = vis_sq_hi.min(last * last);
    while pos < n {
        let (step_opt, dist) = cur_eval;
        let Some(cur_step) = step_opt else {
            if dist < 0.0 {
                if increasing {
                    break;
                }
                if dy2 >= limit_sq {
                    break;
                }
                let enter_x = center_x - (limit_sq - dy2).sqrt() * radius_x;
                let jump = ((enter_x + corner_x - 2.5).floor() as i32 - half_start as i32)
                    .clamp(pos as i32 + 1, n as i32) as usize;
                if jump > pos + 1 && jump < n {
                    let probe = eval_step(half_start + jump as u32);
                    if probe.0.is_none() && probe.1 < 0.0 {
                        pos = jump + 1;
                        if pos < n {
                            cur_eval = eval_step(half_start + pos as u32);
                        }
                        continue;
                    }
                }
                pos += 1;
                if pos < n {
                    cur_eval = eval_step(half_start + pos as u32);
                }
                continue;
            }
            let color = ramp.sample(dist);
            if color.alpha == 255 {
                pixels[pos] = [color.red, color.green, color.blue, 255];
            } else if color.alpha != 0 {
                blend_rgba(&mut pixels[pos], color);
            }
            pos += 1;
            if pos < n {
                cur_eval = eval_step(half_start + pos as u32);
            }
            continue;
        };
        let r_lo = usize::from(run_start[cur_step]);
        let r_hi = usize::from(run_end[cur_step]);
        let mut next_after: Option<(Option<usize>, f32)> = None;
        let mut end = if r_lo == r_hi && pos + 1 < n {
            let next = eval_step(half_start + (pos + 1) as u32);
            if !next.0.is_some_and(|s| s >= r_lo && s <= r_hi) {
                next_after = Some(next);
                pos + 1
            } else {
                let target_dist = if increasing {
                    (first + (r_hi + 1) as f32 * inv_steps).min(last)
                } else {
                    (first + r_lo as f32 * inv_steps).max(0.0)
                };
                let target_dx2 = (target_dist * target_dist - dy2).max(0.0);
                let target_dx = target_dx2.sqrt() * radius_x;
                let target_x = if increasing {
                    center_x + target_dx
                } else {
                    center_x - target_dx
                };
                let raw = (target_x + corner_x - 0.5) as i32 - half_start as i32 + 1;
                if raw <= pos as i32 + 2 {
                    pos + 2
                } else if raw >= n as i32 {
                    n
                } else {
                    raw as usize
                }
            }
        } else {
            let target_dist = if increasing {
                (first + (r_hi + 1) as f32 * inv_steps).min(last)
            } else {
                (first + r_lo as f32 * inv_steps).max(0.0)
            };
            let target_dx2 = (target_dist * target_dist - dy2).max(0.0);
            let target_dx = target_dx2.sqrt() * radius_x;
            let target_x = if increasing {
                center_x + target_dx
            } else {
                center_x - target_dx
            };
            let raw = (target_x + corner_x - 0.5) as i32 - half_start as i32 + 1;
            if raw <= pos as i32 + 1 {
                pos + 1
            } else if raw >= n as i32 {
                n
            } else {
                raw as usize
            }
        };
        if next_after.is_none() {
            while end > pos + 1 {
                let probe = eval_step(half_start + (end - 1) as u32);
                if probe.0.is_some_and(|s| s >= r_lo && s <= r_hi) {
                    break;
                }
                next_after = Some(probe);
                end -= 1;
            }
            if next_after.is_none() {
                while end < n {
                    let probe = eval_step(half_start + end as u32);
                    if !probe.0.is_some_and(|s| s >= r_lo && s <= r_hi) {
                        next_after = Some(probe);
                        break;
                    }
                    end += 1;
                }
            }
        }
        let entry = premul[cur_step];
        if entry.inv == 0 {
            if end - pos >= 4 {
                fill_solid_span(
                    pixels[pos..end].as_flattened_mut(),
                    Color {
                        red: entry.rgba[0],
                        green: entry.rgba[1],
                        blue: entry.rgba[2],
                        alpha: 255,
                    },
                );
            } else {
                pixels[pos..end].fill(entry.rgba);
            }
        } else if entry.inv < 255 {
            if end - pos >= 8 {
                fill_solid_span(
                    pixels[pos..end].as_flattened_mut(),
                    Color {
                        red: entry.rgba[0],
                        green: entry.rgba[1],
                        blue: entry.rgba[2],
                        alpha: entry.rgba[3],
                    },
                );
            } else {
                let inv = u64::from(entry.inv);
                for pixel in &mut pixels[pos..end] {
                    blend_rgba_premul_biased(pixel, entry.premul_biased, inv);
                }
            }
        }
        pos = end;
        if pos < n {
            cur_eval = next_after.unwrap_or_else(|| eval_step(half_start + pos as u32));
        }
    }
}

#[inline(always)]
fn pack_swar_premul(red: u8, green: u8, blue: u8, alpha: u8) -> u64 {
    let a = u64::from(alpha);
    let src = u64::from(red) | (u64::from(blue) << 16) | (u64::from(green) << 32) | (255_u64 << 48);
    src * a
}

#[inline(always)]
fn blend_rgba_premul(pixel: &mut [u8; 4], src_premul: u64, inverse: u64) {
    let d32 = u64::from(u32::from_le_bytes(*pixel));
    let dst = (d32 & 0x00FF_00FF) | ((d32 & 0xFF00_FF00) << 24);
    let s = src_premul + dst * inverse;
    let t = s + 0x0001_0001_0001_0001 + ((s >> 8) & 0x00FF_00FF_00FF_00FF);
    let out = ((t >> 8) & 0x00FF_00FF) | ((t >> 32) & 0xFF00_FF00);
    *pixel = (out as u32).to_le_bytes();
}

// callers fold +0x0001_0001_0001_0001 into src_premul_biased once outside the pixel loop
#[inline(always)]
fn blend_rgba_premul_biased(pixel: &mut [u8; 4], src_premul_biased: u64, inverse: u64) {
    let d32 = u64::from(u32::from_le_bytes(*pixel));
    let dst = (d32 & 0x00FF_00FF) | ((d32 & 0xFF00_FF00) << 24);
    let s = src_premul_biased + dst * inverse;
    let t = s + ((s >> 8) & 0x00FF_00FF_00FF_00FF);
    let out = ((t >> 8) & 0x00FF_00FF) | ((t >> 32) & 0xFF00_FF00);
    *pixel = (out as u32).to_le_bytes();
}

#[inline(always)]
fn composite_premul_pixel(target: &mut [u8; 4], source: [u8; 4], inverse: u64) {
    let d32 = u64::from(u32::from_le_bytes(*target));
    let dst = (d32 & 0x00FF_00FF) | ((d32 & 0xFF00_FF00) << 24);
    let prod = dst * inverse + 0x0001_0001_0001_0001;
    let div = ((prod + ((prod >> 8) & 0x00FF_00FF_00FF_00FF)) >> 8) & 0x00FF_00FF_00FF_00FF;
    let s32 = u64::from(u32::from_le_bytes(source));
    let src = (s32 & 0x00FF_00FF) | ((s32 & 0xFF00_FF00) << 24);
    let sum = src + div;
    if (sum & 0xFF00_FF00_FF00_FF00) == 0 {
        let out = (sum & 0x00FF_00FF) | ((sum >> 24) & 0xFF00_FF00);
        *target = (out as u32).to_le_bytes();
    } else {
        for (t, s) in target.iter_mut().zip(source) {
            let p = u32::from(*t) * inverse as u32;
            let d = (p + 1 + (p >> 8)) >> 8;
            *t = (u32::from(s) + d).min(255) as u8;
        }
    }
}

#[inline(always)]
fn blend_rgba(pixel: &mut [u8; 4], color: Color) {
    if color.alpha == 255 {
        *pixel = [color.red, color.green, color.blue, 255];
        return;
    }
    let inverse = 255 - u64::from(color.alpha);
    let src_premul =
        pack_swar_premul(color.red, color.green, color.blue, color.alpha) + 0x0001_0001_0001_0001;
    blend_rgba_premul_biased(pixel, src_premul, inverse);
}

#[inline(always)]
fn pack_two_pixels(pixel: [u8; 4]) -> u64 {
    let p = u64::from(u32::from_ne_bytes(pixel));
    p | (p << 32)
}

#[cfg_attr(debug_assertions, inline(never))]
#[cfg_attr(not(debug_assertions), inline(always))]
fn blend_const_step_row<const STEP: usize>(
    span: &mut [[u8; 4]],
    last_in: &mut u32,
    last_out: &mut [u8; 4],
    mut lookup: impl FnMut([u8; 4]) -> [u8; 4],
) {
    let mut cur_in = *last_in;
    let mut cur_out = *last_out;
    let (chunks, rem) = span.as_chunks_mut::<STEP>();
    let (blocks, tail) = chunks.as_chunks_mut::<8>();
    for block in blocks {
        let p0 = u32::from_ne_bytes(block[0][0]);
        let p1 = u32::from_ne_bytes(block[1][0]);
        let p2 = u32::from_ne_bytes(block[2][0]);
        let p3 = u32::from_ne_bytes(block[3][0]);
        let p4 = u32::from_ne_bytes(block[4][0]);
        let p5 = u32::from_ne_bytes(block[5][0]);
        let p6 = u32::from_ne_bytes(block[6][0]);
        let p7 = u32::from_ne_bytes(block[7][0]);
        if ((p0 ^ cur_in)
            | (p1 ^ cur_in)
            | (p2 ^ cur_in)
            | (p3 ^ cur_in)
            | (p4 ^ cur_in)
            | (p5 ^ cur_in)
            | (p6 ^ cur_in)
            | (p7 ^ cur_in))
            == 0
        {
            block[0][0] = cur_out;
            block[1][0] = cur_out;
            block[2][0] = cur_out;
            block[3][0] = cur_out;
            block[4][0] = cur_out;
            block[5][0] = cur_out;
            block[6][0] = cur_out;
            block[7][0] = cur_out;
        } else {
            for chunk in block {
                let pixel = &mut chunk[0];
                let current = u32::from_ne_bytes(*pixel);
                if current != cur_in {
                    cur_in = current;
                    cur_out = lookup(*pixel);
                }
                *pixel = cur_out;
            }
        }
    }
    for chunk in tail {
        let pixel = &mut chunk[0];
        let current = u32::from_ne_bytes(*pixel);
        if current != cur_in {
            cur_in = current;
            cur_out = lookup(*pixel);
        }
        *pixel = cur_out;
    }
    if let Some(pixel) = rem.first_mut() {
        let current = u32::from_ne_bytes(*pixel);
        if current != cur_in {
            cur_in = current;
            cur_out = lookup(*pixel);
        }
        *pixel = cur_out;
    }
    *last_in = cur_in;
    *last_out = cur_out;
}

#[cfg_attr(debug_assertions, inline(never))]
#[cfg_attr(not(debug_assertions), inline(always))]
fn blend_strided_row(
    span: &mut [[u8; 4]],
    step: usize,
    last_in: &mut u32,
    last_out: &mut [u8; 4],
    mut lookup: impl FnMut([u8; 4]) -> [u8; 4],
) {
    let mut cur_in = *last_in;
    let mut cur_out = *last_out;
    let len = span.len();
    let stride8 = step * 8;
    let mut idx = 0;
    while idx + stride8 <= len {
        let i1 = idx + step;
        let i2 = i1 + step;
        let i3 = i2 + step;
        let i4 = i3 + step;
        let i5 = i4 + step;
        let i6 = i5 + step;
        let i7 = i6 + step;
        let p0 = u32::from_ne_bytes(span[idx]);
        let p1 = u32::from_ne_bytes(span[i1]);
        let p2 = u32::from_ne_bytes(span[i2]);
        let p3 = u32::from_ne_bytes(span[i3]);
        let p4 = u32::from_ne_bytes(span[i4]);
        let p5 = u32::from_ne_bytes(span[i5]);
        let p6 = u32::from_ne_bytes(span[i6]);
        let p7 = u32::from_ne_bytes(span[i7]);
        if ((p0 ^ cur_in)
            | (p1 ^ cur_in)
            | (p2 ^ cur_in)
            | (p3 ^ cur_in)
            | (p4 ^ cur_in)
            | (p5 ^ cur_in)
            | (p6 ^ cur_in)
            | (p7 ^ cur_in))
            == 0
        {
            span[idx] = cur_out;
            span[i1] = cur_out;
            span[i2] = cur_out;
            span[i3] = cur_out;
            span[i4] = cur_out;
            span[i5] = cur_out;
            span[i6] = cur_out;
            span[i7] = cur_out;
        } else {
            let mut k = idx;
            for _ in 0..8 {
                let pixel = &mut span[k];
                let current = u32::from_ne_bytes(*pixel);
                if current != cur_in {
                    cur_in = current;
                    cur_out = lookup(*pixel);
                }
                *pixel = cur_out;
                k += step;
            }
        }
        idx += stride8;
    }
    while idx < len {
        let pixel = &mut span[idx];
        let current = u32::from_ne_bytes(*pixel);
        if current != cur_in {
            cur_in = current;
            cur_out = lookup(*pixel);
        }
        *pixel = cur_out;
        idx += step;
    }
    *last_in = cur_in;
    *last_out = cur_out;
}

// caches the previous unblended row so identical vertical spans copy the already-blended row via memcpy
#[cfg_attr(debug_assertions, inline(never))]
#[cfg_attr(not(debug_assertions), inline(always))]
fn paint_rows_with_repeat(
    canvas: &mut Canvas,
    y_range: std::ops::Range<u32>,
    first_x: usize,
    last_x: usize,
    stride: usize,
    mut blend_row: impl FnMut(&mut [[u8; 4]]),
) {
    let byte_start = first_x * 4;
    let byte_end = (last_x + 1) * 4;
    let span_bytes = byte_end - byte_start;
    if y_range.len() < 3 || span_bytes < 128 {
        for pixel_y in y_range {
            let row_base = pixel_y as usize * stride;
            let span = canvas.pixels[row_base + byte_start..row_base + byte_end]
                .as_chunks_mut::<4>()
                .0;
            blend_row(span);
        }
        return;
    }
    let mut prev_src = clear_layer_buffer(span_bytes);
    let y0 = y_range.start;
    let base0 = y0 as usize * stride;
    prev_src.copy_from_slice(&canvas.pixels[base0 + byte_start..base0 + byte_end]);
    blend_row(
        canvas.pixels[base0 + byte_start..base0 + byte_end]
            .as_chunks_mut::<4>()
            .0,
    );
    let mut prev_blended_y = y0;
    let mut consecutive_misses = 0_u32;
    for pixel_y in y0 + 1..y_range.end {
        let row_base = pixel_y as usize * stride;
        let try_match = consecutive_misses < 4 || (pixel_y & 7) == 0;
        if try_match && canvas.pixels[row_base + byte_start..row_base + byte_end] == prev_src[..] {
            consecutive_misses = 0;
            let prev_base = prev_blended_y as usize * stride;
            let (before, after) = canvas.pixels.split_at_mut(row_base);
            after[byte_start..byte_end]
                .copy_from_slice(&before[prev_base + byte_start..prev_base + byte_end]);
            continue;
        }
        let reseed = consecutive_misses < 2 || (pixel_y & 7) == 0;
        consecutive_misses = consecutive_misses.saturating_add(1);
        if reseed {
            prev_src.copy_from_slice(&canvas.pixels[row_base + byte_start..row_base + byte_end]);
            prev_blended_y = pixel_y;
        }
        blend_row(
            canvas.pixels[row_base + byte_start..row_base + byte_end]
                .as_chunks_mut::<4>()
                .0,
        );
    }
    recycle_layer(prev_src);
}

enum BlendLut {
    Gray(Box<[[u8; 256]; 2]>),
    Rgba(Box<[[u8; 256]; 4]>),
}

struct DownColumns {
    non_zero: Vec<(u32, Color)>,
    uniform: Option<Color>,
    stride_step: Option<usize>,
    blend_lut: Option<BlendLut>,
}

impl DownColumns {
    fn build(paint: &Paint, range: std::ops::Range<u32>, row: f32, rows: usize) -> Self {
        let non_zero: Vec<(u32, Color)> = range
            .filter_map(|px| {
                let color = paint.color_at((px as f32 + 0.5, row));
                (color.alpha != 0).then_some((px, color))
            })
            .collect();
        let uniform = non_zero.first().and_then(|&(_, first)| {
            non_zero
                .iter()
                .all(|&(_, color)| color == first)
                .then_some(first)
        });
        // detect constant horizontal stride (e.g. repeating 90deg stripe gradients)
        let stride_step = (uniform.is_some() && non_zero.len() >= 2)
            .then(|| {
                let step = non_zero[1].0 - non_zero[0].0;
                (step > 0
                    && non_zero
                        .windows(2)
                        .all(|pair| pair[1].0 - pair[0].0 == step))
                .then_some(step as usize)
            })
            .flatten();
        // precompute exact 256-entry blend tables when blending many strided pixels
        let blend_lut = uniform.and_then(|color| {
            if color.alpha == 255 || non_zero.len().saturating_mul(rows) < 256 {
                return None;
            }
            let alpha = u16::from(color.alpha);
            let inverse = 255 - alpha;
            let make_lut = |src: u16| -> [u8; 256] {
                std::array::from_fn(|dst| {
                    let sum = src + dst as u16 * inverse;
                    ((sum + 1 + (sum >> 8)) >> 8) as u8
                })
            };
            let a_lut = make_lut(alpha * 255);
            if color.red == color.green && color.green == color.blue {
                let rgb_lut = make_lut(u16::from(color.red) * alpha);
                Some(BlendLut::Gray(Box::new([rgb_lut, a_lut])))
            } else {
                Some(BlendLut::Rgba(Box::new([
                    make_lut(u16::from(color.red) * alpha),
                    make_lut(u16::from(color.green) * alpha),
                    make_lut(u16::from(color.blue) * alpha),
                    a_lut,
                ])))
            }
        });
        Self {
            non_zero,
            uniform,
            stride_step,
            blend_lut,
        }
    }

    fn slice_range(
        &self,
        range: std::ops::Range<u32>,
        span_bounds: std::ops::Range<u32>,
    ) -> &[(u32, Color)] {
        if range.is_empty() || self.non_zero.is_empty() {
            return &[];
        }
        if range.start == span_bounds.start && range.end == span_bounds.end {
            return &self.non_zero;
        }
        let lo = self.non_zero.partition_point(|&(px, _)| px < range.start);
        let hi = lo + self.non_zero[lo..].partition_point(|&(px, _)| px < range.end);
        &self.non_zero[lo..hi]
    }

    fn stride_bounds(&self, range: std::ops::Range<u32>, step: usize) -> Option<(usize, usize)> {
        if self.non_zero.is_empty() || range.is_empty() {
            return None;
        }
        let base = self.non_zero[0].0;
        let max_x = self.non_zero[self.non_zero.len() - 1].0;
        let step = step as u32;
        let first = if range.start <= base {
            base
        } else {
            base + (range.start - base).div_ceil(step) * step
        };
        if first >= range.end || first > max_x {
            return None;
        }
        let hi = max_x.min(range.end - 1);
        let last = base + ((hi - base) / step) * step;
        (first <= last).then_some((first as usize, last as usize))
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_row(
        &self,
        canvas: &mut Canvas,
        pixel_y: u32,
        row: f32,
        span_bounds: std::ops::Range<u32>,
        whole: std::ops::Range<u32>,
        unmasked_all: bool,
        stride: usize,
    ) {
        if self.non_zero.is_empty() || whole.is_empty() {
            return;
        }
        let unmasked = if unmasked_all {
            whole.clone()
        } else {
            canvas.masks_whole_run(row, whole.clone())
        };
        if whole.start < unmasked.start {
            for &(pixel_x, color) in
                self.slice_range(whole.start..unmasked.start, span_bounds.clone())
            {
                canvas.blend_pixel(pixel_x, pixel_y, color);
            }
        }
        if unmasked.end < whole.end {
            for &(pixel_x, color) in self.slice_range(unmasked.end..whole.end, span_bounds.clone())
            {
                canvas.blend_pixel(pixel_x, pixel_y, color);
            }
        }
        self.paint_unmasked_rows(canvas, pixel_y..pixel_y + 1, unmasked, span_bounds, stride);
    }

    fn paint_unmasked_rows(
        &self,
        canvas: &mut Canvas,
        y_range: std::ops::Range<u32>,
        x_range: std::ops::Range<u32>,
        span_bounds: std::ops::Range<u32>,
        stride: usize,
    ) {
        if self.non_zero.is_empty() || y_range.is_empty() || x_range.is_empty() {
            return;
        }
        if let Some(color) = self.uniform {
            if let Some(step) = self.stride_step {
                let Some((first_x, last_x)) = self.stride_bounds(x_range, step) else {
                    return;
                };
                if color.alpha == 255 {
                    let rgba = [color.red, color.green, color.blue, 255];
                    for pixel_y in y_range {
                        let row_pixels = &mut canvas.pixels
                            [pixel_y as usize * stride..(pixel_y as usize + 1) * stride];
                        let pixels = row_pixels.as_chunks_mut::<4>().0;
                        for pixel in pixels[first_x..=last_x].iter_mut().step_by(step) {
                            *pixel = rgba;
                        }
                    }
                    return;
                }
                if let Some(lut) = self.blend_lut.as_ref() {
                    let seed = &canvas.pixels[y_range.start as usize * stride + first_x * 4
                        ..y_range.start as usize * stride + first_x * 4 + 4];
                    let seed = [seed[0], seed[1], seed[2], seed[3]];
                    let mut last_in = u32::from_ne_bytes(seed);
                    match lut {
                        BlendLut::Gray(tables) => {
                            let [rgb, a] = tables.as_ref();
                            let mut last_out = [
                                rgb[usize::from(seed[0])],
                                rgb[usize::from(seed[1])],
                                rgb[usize::from(seed[2])],
                                a[usize::from(seed[3])],
                            ];
                            let lut_fn = |pixel: [u8; 4]| {
                                [
                                    rgb[usize::from(pixel[0])],
                                    rgb[usize::from(pixel[1])],
                                    rgb[usize::from(pixel[2])],
                                    a[usize::from(pixel[3])],
                                ]
                            };
                            if step == 3 {
                                paint_rows_with_repeat(
                                    canvas,
                                    y_range,
                                    first_x,
                                    last_x,
                                    stride,
                                    |span| {
                                        blend_const_step_row::<3>(
                                            span,
                                            &mut last_in,
                                            &mut last_out,
                                            lut_fn,
                                        )
                                    },
                                );
                            } else if step >= 8 {
                                let byte_start = first_x * 4;
                                let byte_end = (last_x + 1) * 4;
                                for pixel_y in y_range {
                                    let row_base = pixel_y as usize * stride;
                                    let span = canvas.pixels
                                        [row_base + byte_start..row_base + byte_end]
                                        .as_chunks_mut::<4>()
                                        .0;
                                    blend_strided_row(
                                        span,
                                        step,
                                        &mut last_in,
                                        &mut last_out,
                                        lut_fn,
                                    );
                                }
                            } else {
                                paint_rows_with_repeat(
                                    canvas,
                                    y_range,
                                    first_x,
                                    last_x,
                                    stride,
                                    |span| {
                                        blend_strided_row(
                                            span,
                                            step,
                                            &mut last_in,
                                            &mut last_out,
                                            lut_fn,
                                        )
                                    },
                                );
                            }
                        }
                        BlendLut::Rgba(tables) => {
                            let [r, g, b, a] = tables.as_ref();
                            let mut last_out = [
                                r[usize::from(seed[0])],
                                g[usize::from(seed[1])],
                                b[usize::from(seed[2])],
                                a[usize::from(seed[3])],
                            ];
                            let lut_fn = |pixel: [u8; 4]| {
                                [
                                    r[usize::from(pixel[0])],
                                    g[usize::from(pixel[1])],
                                    b[usize::from(pixel[2])],
                                    a[usize::from(pixel[3])],
                                ]
                            };
                            if step == 3 {
                                paint_rows_with_repeat(
                                    canvas,
                                    y_range,
                                    first_x,
                                    last_x,
                                    stride,
                                    |span| {
                                        blend_const_step_row::<3>(
                                            span,
                                            &mut last_in,
                                            &mut last_out,
                                            lut_fn,
                                        )
                                    },
                                );
                            } else if step >= 8 {
                                let byte_start = first_x * 4;
                                let byte_end = (last_x + 1) * 4;
                                for pixel_y in y_range {
                                    let row_base = pixel_y as usize * stride;
                                    let span = canvas.pixels
                                        [row_base + byte_start..row_base + byte_end]
                                        .as_chunks_mut::<4>()
                                        .0;
                                    blend_strided_row(
                                        span,
                                        step,
                                        &mut last_in,
                                        &mut last_out,
                                        lut_fn,
                                    );
                                }
                            } else {
                                paint_rows_with_repeat(
                                    canvas,
                                    y_range,
                                    first_x,
                                    last_x,
                                    stride,
                                    |span| {
                                        blend_strided_row(
                                            span,
                                            step,
                                            &mut last_in,
                                            &mut last_out,
                                            lut_fn,
                                        )
                                    },
                                );
                            }
                        }
                    }
                    return;
                }
                let alpha = u16::from(color.alpha);
                let inverse = 255 - alpha;
                let (sr, sg, sb, sa) = (
                    u16::from(color.red) * alpha,
                    u16::from(color.green) * alpha,
                    u16::from(color.blue) * alpha,
                    alpha * 255,
                );
                for pixel_y in y_range {
                    let row_pixels = &mut canvas.pixels
                        [pixel_y as usize * stride..(pixel_y as usize + 1) * stride];
                    let pixels = row_pixels.as_chunks_mut::<4>().0;
                    for pixel in pixels[first_x..=last_x].iter_mut().step_by(step) {
                        let r = sr + u16::from(pixel[0]) * inverse;
                        let g = sg + u16::from(pixel[1]) * inverse;
                        let b = sb + u16::from(pixel[2]) * inverse;
                        let a = sa + u16::from(pixel[3]) * inverse;
                        pixel[0] = ((r + 1 + (r >> 8)) >> 8) as u8;
                        pixel[1] = ((g + 1 + (g >> 8)) >> 8) as u8;
                        pixel[2] = ((b + 1 + (b >> 8)) >> 8) as u8;
                        pixel[3] = ((a + 1 + (a >> 8)) >> 8) as u8;
                    }
                }
                return;
            }
            let active = self.slice_range(x_range, span_bounds);
            if active.is_empty() {
                return;
            }
            if color.alpha == 255 {
                let rgba = [color.red, color.green, color.blue, 255];
                for pixel_y in y_range {
                    let row_pixels = &mut canvas.pixels
                        [pixel_y as usize * stride..(pixel_y as usize + 1) * stride];
                    let pixels = row_pixels.as_chunks_mut::<4>().0;
                    for &(pixel_x, _) in active {
                        pixels[pixel_x as usize] = rgba;
                    }
                }
            } else if let Some(lut) = self.blend_lut.as_ref() {
                let first_x = active[0].0 as usize;
                let seed = &canvas.pixels[y_range.start as usize * stride + first_x * 4
                    ..y_range.start as usize * stride + first_x * 4 + 4];
                let seed = [seed[0], seed[1], seed[2], seed[3]];
                let mut last_in = u32::from_ne_bytes(seed);
                match lut {
                    BlendLut::Gray(tables) => {
                        let [rgb, a] = tables.as_ref();
                        let mut last_out = [
                            rgb[usize::from(seed[0])],
                            rgb[usize::from(seed[1])],
                            rgb[usize::from(seed[2])],
                            a[usize::from(seed[3])],
                        ];
                        for pixel_y in y_range {
                            let row_pixels = &mut canvas.pixels
                                [pixel_y as usize * stride..(pixel_y as usize + 1) * stride];
                            let pixels = row_pixels.as_chunks_mut::<4>().0;
                            for &(pixel_x, _) in active {
                                let pixel = &mut pixels[pixel_x as usize];
                                let current = u32::from_ne_bytes(*pixel);
                                if current != last_in {
                                    last_in = current;
                                    last_out = [
                                        rgb[usize::from(pixel[0])],
                                        rgb[usize::from(pixel[1])],
                                        rgb[usize::from(pixel[2])],
                                        a[usize::from(pixel[3])],
                                    ];
                                }
                                *pixel = last_out;
                            }
                        }
                    }
                    BlendLut::Rgba(tables) => {
                        let [r, g, b, a] = tables.as_ref();
                        let mut last_out = [
                            r[usize::from(seed[0])],
                            g[usize::from(seed[1])],
                            b[usize::from(seed[2])],
                            a[usize::from(seed[3])],
                        ];
                        for pixel_y in y_range {
                            let row_pixels = &mut canvas.pixels
                                [pixel_y as usize * stride..(pixel_y as usize + 1) * stride];
                            let pixels = row_pixels.as_chunks_mut::<4>().0;
                            for &(pixel_x, _) in active {
                                let pixel = &mut pixels[pixel_x as usize];
                                let current = u32::from_ne_bytes(*pixel);
                                if current != last_in {
                                    last_in = current;
                                    last_out = [
                                        r[usize::from(pixel[0])],
                                        g[usize::from(pixel[1])],
                                        b[usize::from(pixel[2])],
                                        a[usize::from(pixel[3])],
                                    ];
                                }
                                *pixel = last_out;
                            }
                        }
                    }
                }
            } else {
                let alpha = u16::from(color.alpha);
                let inverse = 255 - alpha;
                let (sr, sg, sb, sa) = (
                    u16::from(color.red) * alpha,
                    u16::from(color.green) * alpha,
                    u16::from(color.blue) * alpha,
                    alpha * 255,
                );
                for pixel_y in y_range {
                    let row_pixels = &mut canvas.pixels
                        [pixel_y as usize * stride..(pixel_y as usize + 1) * stride];
                    let pixels = row_pixels.as_chunks_mut::<4>().0;
                    for &(pixel_x, _) in active {
                        let pixel = &mut pixels[pixel_x as usize];
                        let r = sr + u16::from(pixel[0]) * inverse;
                        let g = sg + u16::from(pixel[1]) * inverse;
                        let b = sb + u16::from(pixel[2]) * inverse;
                        let a = sa + u16::from(pixel[3]) * inverse;
                        pixel[0] = ((r + 1 + (r >> 8)) >> 8) as u8;
                        pixel[1] = ((g + 1 + (g >> 8)) >> 8) as u8;
                        pixel[2] = ((b + 1 + (b >> 8)) >> 8) as u8;
                        pixel[3] = ((a + 1 + (a >> 8)) >> 8) as u8;
                    }
                }
            }
            return;
        }
        let active = self.slice_range(x_range, span_bounds);
        if active.is_empty() {
            return;
        }
        for pixel_y in y_range {
            let row_pixels =
                &mut canvas.pixels[pixel_y as usize * stride..(pixel_y as usize + 1) * stride];
            let pixels = row_pixels.as_chunks_mut::<4>().0;
            for &(pixel_x, color) in active {
                blend_rgba(&mut pixels[pixel_x as usize], color);
            }
        }
    }
}

fn fill_solid_span(row: &mut [u8], color: Color) {
    if color.alpha == 255 {
        let px = [color.red, color.green, color.blue, 255];
        if row.len() >= 16 {
            let pair = pack_two_pixels(px).to_ne_bytes();
            let (pairs, rem) = row.as_chunks_mut::<8>();
            pairs.fill(pair);
            if rem.len() >= 4 {
                rem[..4].copy_from_slice(&px);
            }
        } else {
            row.as_chunks_mut::<4>().0.fill(px);
        }
        return;
    }
    let inverse = 255 - u64::from(color.alpha);
    let src_premul =
        pack_swar_premul(color.red, color.green, color.blue, color.alpha) + 0x0001_0001_0001_0001;
    if row.len() >= 32 {
        let mut seed = [row[0], row[1], row[2], row[3]];
        let mut out = seed;
        blend_rgba_premul_biased(&mut out, src_premul, inverse);
        let mut src64 = pack_two_pixels(seed);
        let mut out_bytes = pack_two_pixels(out).to_ne_bytes();
        let (pairs, rem) = row.as_chunks_mut::<8>();
        let (blocks, tail) = pairs.as_chunks_mut::<4>();
        for block in blocks {
            if ((u64::from_ne_bytes(block[0]) ^ src64)
                | (u64::from_ne_bytes(block[1]) ^ src64)
                | (u64::from_ne_bytes(block[2]) ^ src64)
                | (u64::from_ne_bytes(block[3]) ^ src64))
                == 0
            {
                block[0] = out_bytes;
                block[1] = out_bytes;
                block[2] = out_bytes;
                block[3] = out_bytes;
            } else {
                let bytes: &mut [u8] = block.as_flattened_mut();
                let pixels = bytes.as_chunks_mut::<4>().0;
                seed = pixels[7];
                for pixel in pixels.iter_mut() {
                    blend_rgba_premul_biased(pixel, src_premul, inverse);
                }
                out = pixels[7];
                src64 = pack_two_pixels(seed);
                out_bytes = pack_two_pixels(out).to_ne_bytes();
            }
        }
        for pair in tail {
            if u64::from_ne_bytes(*pair) == src64 {
                *pair = out_bytes;
            } else {
                for pixel in pair.as_chunks_mut::<4>().0 {
                    blend_rgba_premul_biased(pixel, src_premul, inverse);
                }
            }
        }
        for pixel in rem.as_chunks_mut::<4>().0 {
            blend_rgba_premul_biased(pixel, src_premul, inverse);
        }
        return;
    }
    for pixel in row.as_chunks_mut::<4>().0 {
        blend_rgba_premul_biased(pixel, src_premul, inverse);
    }
}

fn glyph_bounds(width: u32, height: u32, clip: Option<Rect>) -> (i32, i32, i32, i32) {
    let (mut min_x, mut max_x) = (0_i32, width as i32);
    let (mut min_y, mut max_y) = (0_i32, height as i32);
    if let Some(clip) = clip {
        min_x = min_x.max(clip.x.round().clamp(0.0, width as f32) as i32);
        max_x = max_x.min((clip.x + clip.width).round().clamp(0.0, width as f32) as i32);
        min_y = min_y.max(clip.y.round().clamp(0.0, height as f32) as i32);
        max_y = max_y.min((clip.y + clip.height).round().clamp(0.0, height as f32) as i32);
    }
    (min_x, max_x, min_y, max_y)
}

fn narrow_axis(range: std::ops::Range<u32>, origin: f32, length: f32) -> std::ops::Range<u32> {
    if range.is_empty() {
        return range;
    }
    let holds = |pixel: u32| {
        let at = pixel as f32 + 0.5;
        origin - at < 0.5 && at - origin - length < 0.5
    };
    let mut start = (origin - 1.0)
        .floor()
        .clamp(range.start as f32, range.end as f32) as u32;
    let mut end = (origin + length + 1.0)
        .ceil()
        .clamp(range.start as f32, range.end as f32) as u32;
    while start < end && !holds(start) {
        start += 1;
    }
    while end > start && !holds(end - 1) {
        end -= 1;
    }
    start..end
}

// keeps a loop to the exact pixels whose centers have positive coverage under a square device clip
fn narrow(bounds: [u32; 4], clip: Option<Shape>) -> [u32; 4] {
    let Some(clip) = clip else { return bounds };
    let [left, top, right, bottom] = bounds;
    let xs = narrow_axis(left..right, clip.x, clip.width);
    let ys = narrow_axis(top..bottom, clip.y, clip.height);
    [xs.start, ys.start, xs.end, ys.end]
}

#[derive(Clone, Copy, Debug)]
struct DeviceBounds {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl DeviceBounds {
    fn of(canvas: &Canvas, rect: Rect, clip: Option<Rect>) -> Option<Self> {
        let rect = intersect_clip(clip, rect)?;
        let rect = Rect {
            x: rect.x - canvas.shift.0,
            y: rect.y - canvas.shift.1,
            ..rect
        };
        let left = (rect.x * canvas.scale)
            .floor()
            .clamp(0.0, canvas.width as f32) as u32;
        let top = (rect.y * canvas.scale)
            .floor()
            .clamp(0.0, canvas.height as f32) as u32;
        let right = ((rect.x + rect.width) * canvas.scale)
            .ceil()
            .clamp(0.0, canvas.width as f32) as u32;
        let bottom = ((rect.y + rect.height) * canvas.scale)
            .ceil()
            .clamp(0.0, canvas.height as f32) as u32;
        (right > left && bottom > top).then_some(Self {
            left,
            top,
            right,
            bottom,
        })
    }
}

// a subtree's painted bounds and whether every transformed descendant stays finite
type Extent = (Rect, bool);
type Extents = crate::hashing::HashMap<(usize, u64), Extent>;

#[derive(Default)]
struct ExtentsCache {
    active: bool,
    map: Extents,
}

thread_local! {
    // the extent of each box asked about while one layout paints, by the box's address and
    // the offset it was asked at: the paint asks at every box on its way down, and each
    // answer walks the whole subtree
    static EXTENTS: RefCell<ExtentsCache> = RefCell::new(ExtentsCache::default());
}

struct MemoizedExtents {
    began: bool,
}

impl Drop for MemoizedExtents {
    fn drop(&mut self) {
        if self.began {
            EXTENTS.with(|extents| {
                let mut cache = extents.borrow_mut();
                cache.active = false;
                cache.map.clear();
            });
        }
    }
}

// the boxes asked about must stay where and as they are while the guard lives
fn memoize_extents() -> MemoizedExtents {
    EXTENTS.with(|extents| {
        let mut cache = extents.borrow_mut();
        let began = !cache.active;
        if began {
            cache.active = true;
            cache.map.clear();
        }
        MemoizedExtents { began }
    })
}

// everything a subtree can paint: its boxes, shadows and text, in layout space
fn subtree_bounds(layout_box: &LayoutBox, ancestor_offset: Around) -> Rect {
    subtree_extent(layout_box, ancestor_offset).0
}

fn subtree_extent(layout_box: &LayoutBox, ancestor_offset: Around) -> Extent {
    EXTENTS.with(|extents| {
        let mut cache = extents.borrow_mut();
        let active = cache.active;
        let kept = active.then_some(&mut cache.map);
        subtree_extent_with(layout_box, ancestor_offset, kept)
    })
}

// how far a subtree reaches is kept as it is where layout placed it, and is the same where what is
// around it carries it to, unless something in it stays behind
fn subtree_extent_with(
    layout_box: &LayoutBox,
    ancestor_offset: Around,
    mut extents: Option<&mut Extents>,
) -> Extent {
    let zero_offset = ancestor_offset == Around::NOTHING;
    if zero_offset && let Some(extent) = layout_box.cached_extent.get() {
        return extent;
    }
    let stands = layout_box.stands_in_viewport();
    if !zero_offset && (stands || !layout_box.holds_standing()) {
        let (reach, finite) = subtree_extent_with(layout_box, Around::NOTHING, extents);
        let Around(x, y) = ancestor_offset;
        let carried = if stands { (0.0, 0.0) } else { (x, y) };
        return (translate_rect(reach, carried), finite);
    }
    if layout_box.children.is_empty() {
        let extent = measure_subtree_extent_with(layout_box, ancestor_offset, extents);
        if zero_offset {
            layout_box.cached_extent.set(extent);
        }
        return extent;
    }
    // dual-axis clipping box with no outset decorations bounds its whole subtree without walking or caching
    if !layout_box.preserve_3d
        && (layout_box.is_document()
            || (layout_box.overflow_axes[0].clips()
                && layout_box.overflow_axes[1].clips()
                && !layout_box.holds_escaping()))
        && layout_box.outline.is_none()
        && layout_box.control.is_none()
        && layout_box.control_value.is_none()
        && layout_box.shadows.is_empty()
        && layout_box.filters.own().is_empty()
        && layout_box.border.widths.left + layout_box.border.widths.right <= layout_box.rect.width
        && layout_box.border.widths.top + layout_box.border.widths.bottom <= layout_box.rect.height
    {
        return (
            translate_rect(
                layout_box.rect,
                visual_offset_for(layout_box, ancestor_offset),
            ),
            true,
        );
    }
    if zero_offset {
        let extent =
            measure_subtree_extent_with(layout_box, ancestor_offset, extents.as_deref_mut());
        layout_box.cached_extent.set(extent);
        return extent;
    }
    let key = (
        std::ptr::from_ref(layout_box) as usize,
        u64::from(ancestor_offset.0.to_bits()) | (u64::from(ancestor_offset.1.to_bits()) << 32),
    );
    if let Some(map) = extents.as_deref()
        && let Some(&extent) = map.get(&key)
    {
        return extent;
    }
    let extent = measure_subtree_extent_with(layout_box, ancestor_offset, extents.as_deref_mut());
    if let Some(map) = extents {
        map.insert(key, extent);
    }
    extent
}

fn text_run_ink(run: &TextRun, offset: (f32, f32)) -> Rect {
    let builtin_height = text_advance(run.font_size) / 6.0 * 7.0;
    let cross = (run.font_size * 1.5).max(builtin_height);
    let base = if run.writing_mode.is_vertical() {
        Rect {
            x: run.x + offset.0,
            y: run.y + offset.1,
            width: cross,
            height: run.width,
        }
    } else {
        Rect {
            x: run.x + offset.0,
            y: run.y + offset.1,
            width: run.width,
            height: cross,
        }
    };
    let stroke = run.decoration.stroke.width.max(0.0);
    // glyphs, accents and italic slants can slightly overhang their advance box
    let mut h_pad = (run.font_size * 0.5).max(2.0) + stroke;
    let mut v_top = (run.font_size * 0.4).max(2.0) + stroke;
    let deco = if run.decoration.has_lines() {
        let l4 = run.decoration.l4_data();
        let thick = match l4.thickness {
            crate::css::DecorationThickness::Length(len) => len
                .resolve(run.font_size, run.font_size)
                .unwrap_or_else(|| auto_decoration_thickness(run.font_size))
                .max(0.0),
            _ => auto_decoration_thickness(run.font_size),
        };
        let u_off = match l4.underline_offset {
            crate::css::UnderlineOffset::Auto => (run.font_size * 0.1).max(1.0),
            crate::css::UnderlineOffset::Length(len) => len
                .resolve(run.font_size, run.font_size)
                .unwrap_or(0.0)
                .abs(),
        };
        thick * 4.0 + u_off
    } else {
        0.0
    };
    let mut v_bot = stroke + deco;
    if run.decoration.has_emphasis() {
        let l4 = run.decoration.l4_data();
        let em_pad = (run.font_size * 0.5).max(4.0) + l4.emphasis_clearance + 4.0;
        h_pad += em_pad;
        v_top += em_pad;
        v_bot += em_pad;
    }
    let mut bounds = Rect {
        x: base.x - h_pad,
        y: base.y - v_top,
        width: base.width + h_pad * 2.0,
        height: base.height + v_top + v_bot,
    };
    if !run.decoration.shadows.is_empty() {
        let base_bounds = bounds;
        run.decoration.shadows.with_slice(|shadows| {
            for shadow in shadows {
                let color = shadow.color.unwrap_or(run.color);
                if color.alpha == 0 {
                    continue;
                }
                if shadow.blur > 0.0 {
                    let reach = shadow.blur * 2.0;
                    let shadow_base = Rect {
                        x: run.x + offset.0 + shadow.x,
                        y: run.y + offset.1 + shadow.y,
                        width: run.width,
                        height: run.font_size * 1.5,
                    };
                    bounds = union_rect(bounds, outset_rect(shadow_base, reach));
                } else {
                    bounds = union_rect(bounds, translate_rect(base_bounds, (shadow.x, shadow.y)));
                }
            }
        });
    }
    bounds
}

#[inline(always)]
fn expand_bounds(b: &mut [f32; 4], r: Rect) {
    if r.x < b[0] {
        b[0] = r.x;
    }
    if r.y < b[1] {
        b[1] = r.y;
    }
    let rx = r.x + r.width;
    if rx > b[2] {
        b[2] = rx;
    }
    let ry = r.y + r.height;
    if ry > b[3] {
        b[3] = ry;
    }
}

// how far a box's own surface is drawn, without its text and what is in it
fn own_reach(layout_box: &LayoutBox, box_rect: Rect) -> [f32; 4] {
    let mut b = [
        box_rect.x,
        box_rect.y,
        box_rect.x + box_rect.width,
        box_rect.y + box_rect.height,
    ];
    if let Some(outline) = layout_box.outline.as_ref() {
        let reach = outline.width + outline.offset.max(0.0) + 1.0;
        expand_bounds(&mut b, outset_rect(box_rect, reach));
    }
    if layout_box.control.is_some() {
        expand_bounds(&mut b, outset_rect(box_rect, 2.0));
    }
    if let Some([left, top, right, bottom]) = layout_box.svg.as_ref().and_then(|scene| scene.spill)
    {
        expand_bounds(
            &mut b,
            Rect {
                x: box_rect.x + left,
                y: box_rect.y + top,
                width: right - left,
                height: bottom - top,
            },
        );
    }
    if layout_box.control_value.is_some() {
        expand_bounds(&mut b, outset_rect(box_rect, layout_box.font_size * 0.5));
    }
    if !layout_box.shadows.is_empty() {
        for shadow in layout_box.shadows.iter().filter(|shadow| !shadow.inset) {
            let reach = shadow.blur + shadow.spread.max(0.0) + 1.0;
            expand_bounds(
                &mut b,
                Rect {
                    x: box_rect.x + shadow.offset_x - reach,
                    y: box_rect.y + shadow.offset_y - reach,
                    width: box_rect.width + reach * 2.0,
                    height: box_rect.height + reach * 2.0,
                },
            );
        }
    }
    b
}

fn measure_subtree_extent_with(
    layout_box: &LayoutBox,
    ancestor_offset: Around,
    mut extents: Option<&mut Extents>,
) -> Extent {
    let offset = visual_offset_for(layout_box, ancestor_offset);
    let box_rect = translate_rect(layout_box.rect, offset);
    let own_filters = layout_box.filters.own();
    if layout_box.children.is_empty()
        && layout_box.text.is_empty()
        && layout_box.outline.is_none()
        && layout_box.control.is_none()
        && layout_box.control_value.is_none()
        && layout_box.shadows.is_empty()
        && own_filters.is_empty()
        && layout_box
            .svg
            .as_ref()
            .is_none_or(|scene| scene.spill.is_none())
    {
        return (box_rect, true);
    }
    let mut b = own_reach(layout_box, box_rect);
    let content_clip =
        bounds_children(layout_box).then(|| translate_rect(overflow_clip_rect(layout_box), offset));
    // when a clip rectangle lies completely inside bounds, children and text cannot expand bounds
    if let Some(clip) = content_clip
        && !layout_box.preserve_3d
        && clip.x >= b[0]
        && clip.y >= b[1]
        && clip.x + clip.width <= b[2]
        && clip.y + clip.height <= b[3]
    {
        let mut bounds = Rect {
            x: b[0],
            y: b[1],
            width: b[2] - b[0],
            height: b[3] - b[1],
        };
        if !own_filters.is_empty() {
            bounds = outset_rect(bounds, crate::filter::reach(own_filters));
        }
        return (bounds, true);
    }
    let mut finite = true;
    let inside = layout_box.inside(offset);
    if let Some(clip) = content_clip {
        for run in &layout_box.text {
            let glyphs = text_run_ink(run, (inside.0, inside.1));
            if let Some(visible) = intersect_clip(Some(clip), glyphs) {
                expand_bounds(&mut b, visible);
            }
        }
        for child in &layout_box.children {
            let (child_bounds, child_finite) =
                placed_extent_with(child, inside, extents.as_deref_mut());
            finite &= child_finite;
            if let Some(visible) = intersect_clip(Some(clip), child_bounds) {
                expand_bounds(&mut b, visible);
            }
        }
    } else {
        for run in &layout_box.text {
            expand_bounds(&mut b, text_run_ink(run, (inside.0, inside.1)));
        }
        for child in &layout_box.children {
            let (child_bounds, child_finite) =
                placed_extent_with(child, inside, extents.as_deref_mut());
            finite &= child_finite;
            expand_bounds(&mut b, child_bounds);
        }
    }
    let mut bounds = Rect {
        x: b[0],
        y: b[1],
        width: b[2] - b[0],
        height: b[3] - b[1],
    };
    if !own_filters.is_empty() {
        bounds = outset_rect(bounds, crate::filter::reach(own_filters));
    }
    (bounds, finite)
}

// a subtree's extent where it lands in its parent's space: a transformed one paints inside
// where its corners land, as paint maps it about the border box corner, and one that turns
// away from the viewer is out of reach
fn placed_extent(layout_box: &LayoutBox, ancestor_offset: Around) -> Extent {
    EXTENTS.with(|extents| {
        let mut cache = extents.borrow_mut();
        if cache.active {
            placed_extent_with(layout_box, ancestor_offset, Some(&mut cache.map))
        } else {
            placed_extent_with(layout_box, ancestor_offset, None)
        }
    })
}

fn placed_extent_with(
    layout_box: &LayoutBox,
    ancestor_offset: Around,
    extents: Option<&mut Extents>,
) -> Extent {
    if layout_box.preserve_3d {
        return placed_3d_extent_with(layout_box, ancestor_offset, extents);
    }
    let (bounds, finite) = subtree_extent_with(layout_box, ancestor_offset, extents);
    let Some(transform) = layout_box.transform.as_deref() else {
        return (bounds, finite);
    };
    if !finite {
        return (bounds, false);
    }
    let corner = visual_rect_for(layout_box, ancestor_offset);
    let full = transform.about(corner.x, corner.y);
    let mut left = f32::INFINITY;
    let mut top = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;
    let mut bottom = f32::NEG_INFINITY;
    for (x, y) in [
        (bounds.x, bounds.y),
        (bounds.x + bounds.width, bounds.y),
        (bounds.x, bounds.y + bounds.height),
        (bounds.x + bounds.width, bounds.y + bounds.height),
    ] {
        let Some((mx, my)) = full.map_point(x, y) else {
            return (bounds, false);
        };
        left = left.min(mx);
        top = top.min(my);
        right = right.max(mx);
        bottom = bottom.max(my);
    }
    (
        Rect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        },
        true,
    )
}

fn own_surface_extent(layout_box: &LayoutBox, ancestor_offset: Around) -> Extent {
    EXTENTS.with(|extents| {
        let mut cache = extents.borrow_mut();
        if cache.active {
            own_surface_extent_with(layout_box, ancestor_offset, Some(&mut cache.map))
        } else {
            own_surface_extent_with(layout_box, ancestor_offset, None)
        }
    })
}

fn own_surface_extent_with(
    layout_box: &LayoutBox,
    ancestor_offset: Around,
    mut extents: Option<&mut Extents>,
) -> Extent {
    let offset = visual_offset_for(layout_box, ancestor_offset);
    let box_rect = visual_rect_for(layout_box, ancestor_offset);
    let mut bounds = box_rect;
    if let Some(outline) = layout_box.outline.as_ref() {
        let reach = outline.width + outline.offset.max(0.0) + 1.0;
        bounds = union_rect(bounds, outset_rect(box_rect, reach));
    }
    if layout_box.control.is_some() {
        bounds = union_rect(bounds, outset_rect(box_rect, 2.0));
    }
    if layout_box.control_value.is_some() {
        bounds = union_rect(bounds, outset_rect(box_rect, layout_box.font_size * 0.5));
    }
    for shadow in layout_box.shadows.iter().filter(|shadow| !shadow.inset) {
        let reach = shadow.blur + shadow.spread.max(0.0) + 1.0;
        bounds = union_rect(
            bounds,
            Rect {
                x: box_rect.x + shadow.offset_x - reach,
                y: box_rect.y + shadow.offset_y - reach,
                width: box_rect.width + reach * 2.0,
                height: box_rect.height + reach * 2.0,
            },
        );
    }
    let inside = layout_box.inside(offset);
    for run in &layout_box.text {
        bounds = union_rect(bounds, text_run_ink(run, (inside.0, inside.1)));
    }
    let mut finite = true;
    for child in layout_box.children.iter().filter(|child| child.inline) {
        let (child_bounds, child_finite) =
            placed_extent_with(child, inside, extents.as_deref_mut());
        finite &= child_finite;
        bounds = union_rect(bounds, child_bounds);
    }
    let own_filters = layout_box.filters.own();
    if !own_filters.is_empty() {
        bounds = outset_rect(bounds, crate::filter::reach(own_filters));
    }
    (bounds, finite)
}

fn placed_3d_extent_with(
    layout_box: &LayoutBox,
    ancestor_offset: Around,
    mut extents: Option<&mut Extents>,
) -> Extent {
    let planes = collect_3d_planes(layout_box, ancestor_offset);
    let mut combined: Option<Rect> = None;
    for plane in planes {
        if plane.backface_hidden && plane.matrix.shows_back() {
            continue;
        }
        let (bounds, finite) = if plane.own_surface_only {
            own_surface_extent_with(plane.layout, plane.ancestor_offset, extents.as_deref_mut())
        } else {
            subtree_extent_with(plane.layout, plane.ancestor_offset, extents.as_deref_mut())
        };
        if !finite {
            return (combined.unwrap_or(bounds), false);
        }
        let corners = [
            (bounds.x, bounds.y),
            (bounds.x + bounds.width, bounds.y),
            (bounds.x, bounds.y + bounds.height),
            (bounds.x + bounds.width, bounds.y + bounds.height),
        ]
        .map(|(x, y)| plane.matrix.map_point(x, y));
        let Some(corners) = corners.into_iter().collect::<Option<Vec<_>>>() else {
            return (combined.unwrap_or(bounds), false);
        };
        let (left, top, right, bottom) = corners.iter().fold(
            (
                f32::INFINITY,
                f32::INFINITY,
                f32::NEG_INFINITY,
                f32::NEG_INFINITY,
            ),
            |(left, top, right, bottom), &(x, y)| {
                (left.min(x), top.min(y), right.max(x), bottom.max(y))
            },
        );
        let projected = Rect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        };
        combined = Some(match combined {
            Some(current) => union_rect(current, projected),
            None => projected,
        });
    }
    let fallback = visual_rect_for(layout_box, ancestor_offset);
    (
        combined.unwrap_or(Rect {
            x: fallback.x,
            y: fallback.y,
            width: 0.0,
            height: 0.0,
        }),
        true,
    )
}

fn outset_rect(rect: Rect, amount: f32) -> Rect {
    Rect {
        x: rect.x - amount,
        y: rect.y - amount,
        width: rect.width + amount * 2.0,
        height: rect.height + amount * 2.0,
    }
}

fn union_rect(first: Rect, second: Rect) -> Rect {
    let x = first.x.min(second.x);
    let y = first.y.min(second.y);
    Rect {
        x,
        y,
        width: (first.x + first.width).max(second.x + second.width) - x,
        height: (first.y + first.height).max(second.y + second.height) - y,
    }
}

// a box whose own paint cannot overlap itself fades correctly without a layer
fn fades_without_layer(layout_box: &LayoutBox) -> bool {
    layout_box.children.is_empty()
        && layout_box.text.is_empty()
        && layout_box.shadows.is_empty()
        && layout_box.mix_blend_mode == BlendMode::Normal
        && !layout_box.has_blend_descendant
        && layout_box.filters.backdrop().is_empty()
        && !layout_box.has_backdrop_filter
        && usize::from(!layout_box.border.is_none())
            + usize::from(layout_box.background.alpha > 0)
            + layout_box.backgrounds.len()
            <= 1
        && !matches!(
            layout_box.tag.as_str(),
            "img" | "canvas" | "video" | "svg" | "frame" | "iframe"
        )
        && layout_box.overflow == Overflow::Visible
}

fn has_backdrop_descendant(layout_box: &LayoutBox) -> bool {
    layout_box.has_backdrop_filter
        && (layout_box.filters.backdrop().is_empty()
            || layout_box
                .children
                .iter()
                .any(|child| child.has_backdrop_filter))
}

#[derive(Clone, Copy)]
enum CurveEdge {
    Outer,
    Inner,
    Clip,
}

#[derive(Clone, Copy, Debug)]
struct Shape {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    radii: CornerRadii,
}

impl Shape {
    fn from_rect(rect: Rect, radii: CornerRadii) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            radii: crate::layout::fit_corner_radii(radii, rect.width, rect.height),
        }
    }

    fn square(rect: Rect) -> Self {
        Self::from_rect(rect, SQUARE_CORNERS)
    }

    fn is_square(&self) -> bool {
        self.radii
            .iter()
            .all(|(horizontal, vertical)| *horizontal <= 0.0 || *vertical <= 0.0)
    }

    fn to_device(self, scale: f32) -> Self {
        Self {
            x: self.x * scale,
            y: self.y * scale,
            width: self.width * scale,
            height: self.height * scale,
            radii: self
                .radii
                .map(|(horizontal, vertical)| (horizontal * scale, vertical * scale)),
        }
    }

    // each side moves in by its own width, and each corner curve shrinks with its two sides
    fn inset(self, edges: ResolvedEdges) -> Self {
        let [top_left, top_right, bottom_right, bottom_left] = self.radii;
        let shrink = |(horizontal, vertical): (f32, f32), across: f32, down: f32| {
            ((horizontal - across).max(0.0), (vertical - down).max(0.0))
        };
        Self {
            x: self.x + edges.left,
            y: self.y + edges.top,
            width: (self.width - edges.left - edges.right).max(0.0),
            height: (self.height - edges.top - edges.bottom).max(0.0),
            radii: [
                shrink(top_left, edges.left, edges.top),
                shrink(top_right, edges.right, edges.top),
                shrink(bottom_right, edges.right, edges.bottom),
                shrink(bottom_left, edges.left, edges.bottom),
            ],
        }
    }

    // grows every side, and every rounded corner with it, as spread shadows and outlines do
    fn outset(self, amount: f32) -> Self {
        Self {
            x: self.x - amount,
            y: self.y - amount,
            width: (self.width + amount * 2.0).max(0.0),
            height: (self.height + amount * 2.0).max(0.0),
            radii: self.radii.map(|(horizontal, vertical)| {
                if horizontal > 0.0 && vertical > 0.0 {
                    ((horizontal + amount).max(0.0), (vertical + amount).max(0.0))
                } else {
                    (0.0, 0.0)
                }
            }),
        }
    }

    // one pixel of feathering along the edge, which reads as antialiasing
    fn coverage(self, point: (f32, f32)) -> f32 {
        (0.5 - self.signed_distance(point)).clamp(0.0, 1.0)
    }

    fn contains_whole_rect(self, left: u32, top: u32, right: u32, bottom: u32) -> bool {
        if left >= right || top >= bottom {
            return true;
        }
        let (x0, x1) = (left as f32 + 0.5, (right - 1) as f32 + 0.5);
        let (y0, y1) = (top as f32 + 0.5, (bottom - 1) as f32 + 0.5);
        if self.x - x0 > -0.5
            || x1 - self.x - self.width > -0.5
            || self.y - y0 > -0.5
            || y1 - self.y - self.height > -0.5
        {
            return false;
        }
        for (corner, &(rx, ry)) in self.radii.iter().enumerate() {
            let (rx, ry) = (rx.min(self.width), ry.min(self.height));
            if rx <= 0.0 || ry <= 0.0 {
                continue;
            }
            let clear = match corner {
                0 => x0 >= self.x + rx || y0 >= self.y + ry,
                1 => x1 <= self.x + self.width - rx || y0 >= self.y + ry,
                2 => x1 <= self.x + self.width - rx || y1 <= self.y + self.height - ry,
                _ => x0 >= self.x + rx || y1 <= self.y + self.height - ry,
            };
            if !clear {
                return false;
            }
        }
        true
    }

    // the pixels of a row, by the height of their centers, that the shape covers whole: half
    // a pixel inside every edge and clear of the corner curves, by the arithmetic of the
    // signed distance, so coverage there is exactly one
    fn whole_run(self, row: f32, pixels: std::ops::Range<u32>) -> std::ops::Range<u32> {
        if pixels.is_empty() || self.y - row > -0.5 || row - self.y - self.height > -0.5 {
            return pixels.start..pixels.start;
        }
        let top = row - self.y;
        let bottom = self.height - top;
        let radius = |i: usize, distance: f32| {
            let (rx, ry) = self.radii[i];
            if ry > distance && rx > 0.0 { rx } else { 0.0 }
        };
        let near = radius(0, top).max(radius(3, bottom));
        let far = radius(1, top).max(radius(2, bottom));
        let right_bound = self.x + self.width;
        if near == 0.0 && far == 0.0 {
            let lo = (self.x)
                .floor()
                .clamp(pixels.start as f32, pixels.end as f32) as u32;
            let hi = (right_bound - 1.0)
                .ceil()
                .clamp(pixels.start as f32, pixels.end as f32) as u32;
            let mut start = lo.saturating_sub(1).max(pixels.start).min(pixels.end);
            let mut end = hi.saturating_add(2).min(pixels.end);
            while start < end {
                let x = start as f32 + 0.5;
                if self.x - x <= -0.5 && x - self.x - self.width <= -0.5 {
                    break;
                }
                start += 1;
            }
            while end > start {
                let x = (end - 1) as f32 + 0.5;
                if self.x - x <= -0.5 && x - self.x - self.width <= -0.5 {
                    break;
                }
                end -= 1;
            }
            return if start >= end {
                pixels.start..pixels.start
            } else {
                start..end
            };
        }
        let left_edge = self.x + near.max(0.5);
        let right_edge = right_bound - far.max(0.5);
        if left_edge > right_edge {
            return pixels.start..pixels.start;
        }
        let holds = |pixel: u32| {
            let x = pixel as f32 + 0.5;
            self.x - x <= -0.5
                && x - self.x - self.width <= -0.5
                && x - self.x >= near
                && self.width - (x - self.x) >= far
        };
        let lo = (left_edge - 0.5)
            .floor()
            .clamp(pixels.start as f32, pixels.end as f32) as u32;
        let hi = (right_edge - 0.5)
            .ceil()
            .clamp(pixels.start as f32, pixels.end as f32) as u32;
        let mut start = lo.saturating_sub(1).max(pixels.start).min(pixels.end);
        let mut end = hi.saturating_add(2).min(pixels.end);
        while start < end && !holds(start) {
            start += 1;
        }
        while end > start && !holds(end - 1) {
            end -= 1;
        }
        if start >= end {
            return pixels.start..pixels.start;
        }
        start..end
    }

    // the pixels of a row the shape touches at all, and those among them it covers whole. the
    // distance to an edge only grows away from it, corners included, so where a curve takes up
    // much of the row both runs end where a search finds them
    fn runs(
        self,
        row: f32,
        pixels: std::ops::Range<u32>,
    ) -> (std::ops::Range<u32>, std::ops::Range<u32>) {
        const FEW: usize = 64;
        let whole = self.whole_run(row, pixels.clone());
        if pixels.len() - whole.len() <= FEW {
            return (pixels, whole);
        }
        let first = |from: u32, holds: &dyn Fn(f32) -> bool| {
            let (mut start, mut end) = (from, pixels.end);
            while start < end {
                let middle = start + (end - start) / 2;
                if holds(middle as f32 + 0.5) {
                    end = middle;
                } else {
                    start = middle + 1;
                }
            }
            start
        };
        let within = |most: f32| {
            let start = first(pixels.start, &|x| self.side_distance((x, row), 0) <= most);
            let end = first(start, &|x| self.side_distance((x, row), 1) > most);
            start..end
        };
        let touched = within(0.5);
        let whole = within(-0.5);
        if whole.is_empty() {
            return (touched.clone(), touched.start..touched.start);
        }
        (touched, whole)
    }

    // the signed distance as far as the left side (0) or the right side (1) has a say in it
    fn side_distance(self, (x, y): (f32, f32), side: usize) -> f32 {
        let offsets = crate::layout::corner_offsets(shape_rect(self), x, y);
        let (top, bottom) = (offsets[0].1, offsets[2].1);
        [side, 3 - side]
            .into_iter()
            .fold(
                -offsets[side].0.min(top).min(bottom),
                |edge, corner| match corner_distance(
                    self.radii[corner],
                    offsets[corner],
                    CurveEdge::Outer,
                ) {
                    Some(distance) => edge.max(distance),
                    None => edge,
                },
            )
    }

    fn signed_distance(self, point: (f32, f32)) -> f32 {
        self.edge_distance(point, CurveEdge::Outer)
    }

    fn inner_coverage(self, point: (f32, f32)) -> f32 {
        (0.5 - self.edge_distance(point, CurveEdge::Inner)).clamp(0.0, 1.0)
    }

    fn edge_distance(self, (x, y): (f32, f32), kind: CurveEdge) -> f32 {
        let offsets = crate::layout::corner_offsets(shape_rect(self), x, y);
        let [(left, top), _, (right, bottom), _] = offsets;
        let side = -left.min(right).min(top).min(bottom);
        let mut edge = side;
        for (index, (radii, offset)) in self.radii.into_iter().zip(offsets).enumerate() {
            let Some(distance) = corner_distance(radii, offset, kind) else {
                continue;
            };
            if matches!(kind, CurveEdge::Inner)
                && radii.0 != radii.1
                && (if index % 2 == 0 { offset.1 } else { offset.0 }) >= 0.0
            {
                edge = distance;
            } else {
                edge = edge.max(distance);
            }
        }
        edge
    }
}

// the signed distance to a corner's curve, for a point that lies in the corner
#[inline(always)]
fn corner_distance((rx, ry): (f32, f32), (dx, dy): (f32, f32), kind: CurveEdge) -> Option<f32> {
    if rx <= 0.0 || ry <= 0.0 || dx >= rx || dy >= ry {
        return None;
    }
    let clipped = matches!(kind, CurveEdge::Clip);
    let (u, v) = (rx - dx, ry - dy);
    // the ellipse equation divided by its gradient gives distance along the normal
    Some(if rx == ry && !clipped {
        let rr = u * u + v * v;
        (rr - rx * rx) / (2.0 * rr.sqrt().max(f32::MIN_POSITIVE))
    } else {
        let (nx, ny) = (u / rx, v / ry);
        let (gx, gy) = (nx / rx, ny / ry);
        let gradient = match kind {
            CurveEdge::Outer => (gx * gx + gy * gy).sqrt(),
            CurveEdge::Inner | CurveEdge::Clip => gx + gy,
        };
        (nx * nx + ny * ny - 1.0) / (2.0 * gradient.max(f32::MIN_POSITIVE))
    })
}

enum Paint {
    Solid(Color),
    Ramp(Ramp),
}

// where a paint repeats itself, which spares working every pixel out: the same color along
// each row of its tile, or the same down each column
#[derive(Clone, Copy)]
enum Steady {
    AlongRows,
    DownColumns,
    Nowhere,
}

impl Paint {
    fn color_at(&self, point: (f32, f32)) -> Color {
        match self {
            Self::Solid(color) => *color,
            Self::Ramp(ramp) => ramp.color_at(point),
        }
    }

    // a paint asked at every pixel takes its colors from a table, one asked once a row or a
    // column works each out
    fn pixel_color(&self, steady: Steady, point: (f32, f32)) -> Color {
        match (self, steady) {
            (Self::Ramp(ramp), Steady::Nowhere) => ramp.tabled_color_at(point),
            _ => self.color_at(point),
        }
    }

    fn steady(&self) -> Steady {
        match self {
            Self::Solid(_) => Steady::AlongRows,
            Self::Ramp(ramp) => match ramp.shape {
                RampShape::Linear(_, (0.0, _)) => Steady::AlongRows,
                RampShape::Linear(_, (_, 0.0)) => Steady::DownColumns,
                _ => Steady::Nowhere,
            },
        }
    }

    // whether the paint's tile, or a repeat of it, covers the row at this height
    fn covers_row(&self, row: f32) -> bool {
        match self {
            Self::Solid(_) => true,
            Self::Ramp(ramp) => {
                ramp.repeat.1 || (0.0..ramp.size.1).contains(&((row - ramp.corner.1) / ramp.scale))
            }
        }
    }

    fn covers_all_rows(&self) -> bool {
        match self {
            Self::Solid(_) => true,
            Self::Ramp(ramp) => ramp.repeat.1,
        }
    }
}

// a gradient laid out over its tile, in layout pixels from the tile's corner; stops are
// offsets along the gradient line or ray with premultiplied colors, as gradients blend
struct Ramp {
    corner: (f32, f32),
    scale: f32,
    size: (f32, f32),
    repeat: (bool, bool),
    shape: RampShape,
    repeating: bool,
    stops: Vec<(f32, [f32; 4])>,
    interpolation: Option<crate::css::ColorInterpolation>,
    // the length of the gradient line or ray in device pixels
    reach: f32,
    // the colors a few times a device pixel apart along it, made when a fill first asks for
    // one at every pixel
    table: std::cell::OnceCell<Option<Box<RampTable>>>,
}

#[derive(Clone, Copy)]
struct RampPremul {
    premul_biased: u64,
    rgba: [u8; 4],
    inv: u16,
}

// a ramp's colors at even steps between its first and last stop, each as at its step's middle,
// with valid empty when no stop falls strictly inside any step
struct RampTable {
    steps_per_offset: f32,
    rgba: Box<[[u8; 4]]>,
    valid: Box<[u8]>,
    invalid_steps: Box<[u32]>,
    premul: Box<[RampPremul]>,
    // maximal contiguous valid step bounds sharing identical rgba for each step
    run_start: Box<[u16]>,
    run_end: Box<[u16]>,
    distinct_runs: usize,
    last_vis_step: Option<usize>,
    all_opaque: bool,
}

impl RampTable {
    // a quarter of a device pixel moves no smooth ramp a whole level of any channel
    const STEPS_PER_PIXEL: f32 = 4.0;
    const MOST_STEPS: f32 = 65_536.0;

    fn new(ramp: &Ramp) -> Option<Self> {
        let (first, last) = (ramp.stops[0].0, ramp.stops[ramp.stops.len() - 1].0);
        let span = last - first;
        let count = (span * ramp.reach * Self::STEPS_PER_PIXEL).ceil();
        if !(1.0..=Self::MOST_STEPS).contains(&count) {
            return None;
        }
        let steps_per_offset = count / span;
        let n = count as usize;
        let mut rgba = Vec::with_capacity(n);
        let mut valid_flags = Vec::new();
        let mut invalid_steps = Vec::new();
        let mut all_opaque = true;
        let mut last_vis_step = None;
        for step in 0..n {
            let (low, high) = (
                first + step as f32 / steps_per_offset,
                first + (step + 1) as f32 / steps_per_offset,
            );
            let inside = ramp.stops.iter().any(|stop| low < stop.0 && stop.0 < high);
            if inside {
                if valid_flags.is_empty() {
                    valid_flags.resize(n, 1_u8);
                }
                valid_flags[step] = 0;
                invalid_steps.push(step as u32);
                rgba.push([0, 0, 0, 0]);
                last_vis_step = Some(step);
            } else {
                let c = ramp.sample(first + (step as f32 + 0.5) / steps_per_offset);
                all_opaque &= c.alpha == 255;
                if c.alpha != 0 {
                    last_vis_step = Some(step);
                }
                rgba.push([c.red, c.green, c.blue, c.alpha]);
            }
        }
        let mut run_start = vec![0_u16; n];
        let mut run_end = vec![0_u16; n];
        let mut distinct_runs = 0_usize;
        let mut idx = 0_usize;
        while idx < n {
            if !valid_flags.is_empty() && valid_flags[idx] == 0 {
                run_start[idx] = idx as u16;
                run_end[idx] = idx as u16;
                distinct_runs += 1;
                idx += 1;
                continue;
            }
            let c = rgba[idx];
            let mut end = idx + 1;
            while end < n && (valid_flags.is_empty() || valid_flags[end] != 0) && rgba[end] == c {
                end += 1;
            }
            let lo = idx as u16;
            let hi = (end - 1) as u16;
            for k in idx..end {
                run_start[k] = lo;
                run_end[k] = hi;
            }
            distinct_runs += 1;
            idx = end;
        }
        let premul = if all_opaque {
            Vec::new()
        } else {
            rgba.iter()
                .map(|&c| RampPremul {
                    premul_biased: pack_swar_premul(c[0], c[1], c[2], c[3]) + 0x0001_0001_0001_0001,
                    rgba: c,
                    inv: 255_u16 - u16::from(c[3]),
                })
                .collect()
        };
        Some(Self {
            steps_per_offset,
            rgba: rgba.into_boxed_slice(),
            valid: valid_flags.into_boxed_slice(),
            invalid_steps: invalid_steps.into_boxed_slice(),
            premul: premul.into_boxed_slice(),
            run_start: run_start.into_boxed_slice(),
            run_end: run_end.into_boxed_slice(),
            distinct_runs,
            last_vis_step,
            all_opaque,
        })
    }

    #[inline(always)]
    fn get(&self, step: usize) -> Option<Color> {
        let c = *self.rgba.get(step)?;
        if !self.valid.is_empty() && self.valid[step] == 0 {
            return None;
        }
        Some(Color {
            red: c[0],
            green: c[1],
            blue: c[2],
            alpha: c[3],
        })
    }
}

enum RampShape {
    // the start of the line, and its direction over its length
    Linear((f32, f32), (f32, f32)),
    // the center and the radii of the ending shape
    Radial((f32, f32), (f32, f32)),
    // the center and the starting angle in radians clockwise from up
    Conic((f32, f32), f32),
}

// how far round a conic gradient's turn a point lies from its starting angle
fn conic_offset(dx: f32, dy: f32, from: f32) -> f32 {
    ((dx.atan2(-dy) - from) / std::f32::consts::TAU).rem_euclid(1.0)
}

impl Ramp {
    fn new(
        canvas: &Canvas,
        gradient: &Gradient,
        tile: Rect,
        repeat: (bool, bool),
        font_size: f32,
        opacity: f32,
    ) -> Option<Self> {
        let (width, height) = (tile.width, tile.height);
        if width <= 0.0 || height <= 0.0 {
            return None;
        }
        let (shape, length) = match gradient.kind {
            GradientKind::Linear(degrees) => linear_ramp(degrees.to_radians(), width, height),
            GradientKind::Corner(x, y) => {
                linear_ramp((x * height).atan2(-y * width), width, height)
            }
            GradientKind::Between(ref ends) => {
                let [from, to] = ends.each_ref().map(|(x, y)| {
                    let at = |length: &Length, size| length.resolve(size, font_size).unwrap_or(0.0);
                    (at(x, width), at(y, height))
                });
                let along = (to.0 - from.0, to.1 - from.1);
                let squared = along.0 * along.0 + along.1 * along.1;
                let axis = match squared > 0.0 {
                    true => (along.0 / squared, along.1 / squared),
                    false => (0.0, 0.0),
                };
                (RampShape::Linear(from, axis), squared.sqrt())
            }
            GradientKind::Radial(ref radial) => {
                let Radial {
                    circle,
                    size,
                    center,
                } = **radial;
                let center = (
                    center.0.resolve(width, font_size).unwrap_or(width / 2.0),
                    center.1.resolve(height, font_size).unwrap_or(height / 2.0),
                );
                let radii = radial_radii(circle, size, center, (width, height), font_size);
                let radii = (radii.0.max(0.001), radii.1.max(0.001));
                (RampShape::Radial(center, radii), radii.0)
            }
            GradientKind::Conic(ref conic) => {
                let (from, center) = **conic;
                let center = (
                    center.0.resolve(width, font_size).unwrap_or(width / 2.0),
                    center.1.resolve(height, font_size).unwrap_or(height / 2.0),
                );
                (RampShape::Conic(center, from), 1.0)
            }
        };
        // an ellipse's ramp runs fastest along its longer radius
        let reach = match shape {
            RampShape::Radial(_, radii) => radii.0.max(radii.1),
            RampShape::Linear(..) => length,
            // the turn is longest around the farthest corner
            RampShape::Conic(center, _) => {
                let far_x = center.0.abs().max((width - center.0).abs());
                let far_y = center.1.abs().max((height - center.1).abs());
                far_x.hypot(far_y) * std::f32::consts::TAU
            }
        } * canvas.scale;
        let mut stops = ramp_stops(gradient, length, font_size, opacity);
        let (first, last) = (stops[0].0, stops[stops.len() - 1].0);
        let mut repeating = gradient.repeating;
        // a repeat too short to draw paints the average of its stops spread evenly, and a
        // conic's offsets count turns, so its repeat is measured round its widest circle
        let drawn_length = match shape {
            RampShape::Conic(..) => reach,
            _ => length * canvas.scale,
        };
        if repeating && last - first < 1.0 / drawn_length.max(1.0) {
            let segments = (stops.len() - 1) as f32;
            let mut average = [0.0; 4];
            for pair in stops.windows(2) {
                for (channel, sum) in average.iter_mut().enumerate() {
                    *sum += (pair[0].1[channel] + pair[1].1[channel]) / 2.0 / segments;
                }
            }
            stops = vec![(0.0, average)];
            repeating = false;
        }
        let device = canvas.device_shape(Shape::square(tile));
        Some(Self {
            corner: (device.x, device.y),
            scale: canvas.scale,
            size: (width, height),
            repeat,
            shape,
            repeating,
            stops,
            interpolation: gradient.interpolation,
            reach,
            table: std::cell::OnceCell::new(),
        })
    }

    fn color_at(&self, point: (f32, f32)) -> Color {
        self.offset_at(point)
            .map_or(Color::transparent(), |offset| self.sample(offset))
    }

    #[inline(always)]
    fn lookup_non_repeating(
        &self,
        offset: f32,
        table: Option<&RampTable>,
        first: f32,
        last: f32,
        before_first: Color,
        at_or_after_last: Color,
    ) -> Color {
        if offset < first {
            before_first
        } else if offset >= last {
            at_or_after_last
        } else if let Some(table) = table {
            let step = ((offset - first) * table.steps_per_offset) as usize;
            table.get(step).unwrap_or_else(|| self.sample(offset))
        } else {
            self.sample(offset)
        }
    }

    // as color_at, from the table of the ramp's colors where it has one
    fn tabled_color_at(&self, point: (f32, f32)) -> Color {
        let Some(offset) = self.offset_at(point) else {
            return Color::transparent();
        };
        let (first, last) = (self.stops[0].0, self.stops[self.stops.len() - 1].0);
        let offset = if self.repeating {
            first + (offset - first).rem_euclid(last - first)
        } else {
            if offset < first {
                return premul_to_color(self.stops[0].1);
            }
            if offset >= last {
                return premul_to_color(self.stops[self.stops.len() - 1].1);
            }
            offset
        };
        let table = self
            .table
            .get_or_init(|| RampTable::new(self).map(Box::new))
            .as_deref();
        match table {
            Some(table) if (first..last).contains(&offset) => {
                let step = ((offset - first) * table.steps_per_offset) as usize;
                table.get(step).unwrap_or_else(|| self.sample(offset))
            }
            _ => self.sample(offset),
        }
    }

    // where along the ramp a point lies, or none outside a tile that does not repeat
    fn offset_at(&self, point: (f32, f32)) -> Option<f32> {
        let mut x = (point.0 - self.corner.0) / self.scale;
        let mut y = (point.1 - self.corner.1) / self.scale;
        if self.repeat.0 {
            x = x.rem_euclid(self.size.0);
        } else if !(0.0..self.size.0).contains(&x) {
            return None;
        }
        if self.repeat.1 {
            y = y.rem_euclid(self.size.1);
        } else if !(0.0..self.size.1).contains(&y) {
            return None;
        }
        Some(match self.shape {
            RampShape::Linear(start, axis) => (x - start.0) * axis.0 + (y - start.1) * axis.1,
            // hypot's guard against overflow costs more than the rest of the pixel, and a
            // tile is far too small to need it
            RampShape::Radial(center, radii) => {
                let (dx, dy) = ((x - center.0) / radii.0, (y - center.1) / radii.1);
                (dx * dx + dy * dy).sqrt()
            }
            RampShape::Conic(center, from) => conic_offset(x - center.0, y - center.1, from),
        })
    }

    #[inline]
    fn sample(&self, offset: f32) -> Color {
        let stops = &self.stops;
        let (first, last) = (stops[0].0, stops[stops.len() - 1].0);
        let offset = if self.repeating {
            first + (offset - first).rem_euclid(last - first)
        } else {
            offset
        };
        let next = stops.partition_point(|stop| stop.0 <= offset);
        let color = match (
            next.checked_sub(1).map(|index| stops[index]),
            stops.get(next).copied(),
        ) {
            (Some(before), Some(after)) => {
                let ratio = (offset - before.0) / (after.0 - before.0);
                if let Some(interp) = self.interpolation {
                    return sample_ramp_in_space(before.1, after.1, ratio, interp);
                }
                std::array::from_fn(|channel| {
                    before.1[channel] + (after.1[channel] - before.1[channel]) * ratio
                })
            }
            (Some(stop), None) | (None, Some(stop)) => stop.1,
            (None, None) => return Color::transparent(),
        };
        premul_to_color(color)
    }
}

#[cold]
#[inline(never)]
fn sample_ramp_in_space(
    before: [f32; 4],
    after: [f32; 4],
    ratio: f32,
    interp: crate::css::ColorInterpolation,
) -> Color {
    crate::css::mix_srgb_colors_in_space(
        premul_to_color(before),
        premul_to_color(after),
        ratio,
        interp,
    )
}

#[inline]
fn round_channel(value: f32) -> u8 {
    let clamped = value.clamp(0.0, 255.0);
    let floor = clamped as u8;
    floor + u8::from(clamped - f32::from(floor) >= 0.5)
}

fn premul_to_color(color: [f32; 4]) -> Color {
    let alpha = color[3];
    if alpha <= 0.0 {
        return Color::transparent();
    }
    let channel = |value: f32| {
        let raw = if alpha == 1.0 { value } else { value / alpha };
        round_channel(raw)
    };
    Color {
        red: channel(color[0]),
        green: channel(color[1]),
        blue: channel(color[2]),
        alpha: round_channel(alpha * 255.0),
    }
}

// the line through the tile's center whose ends meet the corners, and its length
fn linear_ramp(angle: f32, width: f32, height: f32) -> (RampShape, f32) {
    // the sine and cosine of a straight direction come out a hair off zero, which would
    // tilt a gradient that runs straight down or across
    let straight = |part: f32| if part.abs() < 1e-6 { 0.0 } else { part };
    let direction = (straight(angle.sin()), straight(-angle.cos()));
    let length = (width * direction.0).abs() + (height * direction.1).abs();
    let start = (
        width / 2.0 - direction.0 * length / 2.0,
        height / 2.0 - direction.1 * length / 2.0,
    );
    let axis = if length > 0.0 {
        (direction.0 / length, direction.1 / length)
    } else {
        (0.0, 0.0)
    };
    (RampShape::Linear(start, axis), length)
}

// an ellipse sized to corners keeps the shape it has at the matching sides, scaled by root two
fn radial_radii(
    circle: bool,
    size: RadialSize,
    center: (f32, f32),
    (width, height): (f32, f32),
    font_size: f32,
) -> (f32, f32) {
    let horizontal = (center.0.abs(), (width - center.0).abs());
    let vertical = (center.1.abs(), (height - center.1).abs());
    let closest = (horizontal.0.min(horizontal.1), vertical.0.min(vertical.1));
    let farthest = (horizontal.0.max(horizontal.1), vertical.0.max(vertical.1));
    let both = |radius: f32| (radius, radius);
    match (size, circle) {
        (RadialSize::Explicit(horizontal, vertical), _) => (
            horizontal.resolve(width, font_size).unwrap_or(0.0),
            vertical.resolve(height, font_size).unwrap_or(0.0),
        ),
        (RadialSize::ClosestSide, true) => both(closest.0.min(closest.1)),
        (RadialSize::FarthestSide, true) => both(farthest.0.max(farthest.1)),
        (RadialSize::ClosestCorner, true) => both(closest.0.hypot(closest.1)),
        (RadialSize::FarthestCorner, true) => both(farthest.0.hypot(farthest.1)),
        (RadialSize::ClosestSide, false) => closest,
        (RadialSize::FarthestSide, false) => farthest,
        (RadialSize::ClosestCorner, false) => (
            closest.0 * std::f32::consts::SQRT_2,
            closest.1 * std::f32::consts::SQRT_2,
        ),
        (RadialSize::FarthestCorner, false) => (
            farthest.0 * std::f32::consts::SQRT_2,
            farthest.1 * std::f32::consts::SQRT_2,
        ),
    }
}

// stop offsets as fractions of the line: the ends default to its ends, a stop never sits
// before an earlier one, and stops without a position spread evenly between their neighbors
fn ramp_stops(
    gradient: &Gradient,
    length: f32,
    font_size: f32,
    opacity: f32,
) -> Vec<(f32, [f32; 4])> {
    let stops = &gradient.stops;
    let mut offsets: Vec<Option<f32>> = stops
        .iter()
        .map(|stop| {
            let position = stop.position?.resolve(length, font_size)?;
            Some(if length > 0.0 { position / length } else { 0.0 })
        })
        .collect();
    let last = offsets.len() - 1;
    offsets[0].get_or_insert(0.0);
    offsets[last].get_or_insert(1.0);
    let mut floor = f32::MIN;
    for offset in offsets.iter_mut().flatten() {
        *offset = offset.max(floor);
        floor = *offset;
    }
    let mut index = 1;
    while index < last {
        if offsets[index].is_none() {
            let end = (index..=last)
                .find(|&next| offsets[next].is_some())
                .unwrap_or(last);
            let from = offsets[index - 1].unwrap_or(0.0);
            let to = offsets[end].unwrap_or(1.0);
            let gaps = (end - index + 1) as f32;
            for (step, offset) in offsets[index..end].iter_mut().enumerate() {
                *offset = Some(from + (to - from) * (step + 1) as f32 / gaps);
            }
            index = end;
        }
        index += 1;
    }
    let placed = |at: usize| {
        let color = stops[at].color.unwrap_or(Color::transparent());
        (
            offsets[at].unwrap_or(0.0),
            premultiplied(color, opacity.clamp(0.0, 1.0)),
        )
    };
    let mut ramp = Vec::with_capacity(stops.len());
    for (at, stop) in stops.iter().enumerate() {
        if stop.color.is_some() {
            ramp.push(placed(at));
        } else {
            let (before, halfway, after) = (placed(at - 1), placed(at).0, placed(at + 1));
            bend_ramp(&mut ramp, before, halfway, after, gradient.interpolation);
        }
    }
    ramp
}

fn premultiplied(color: Color, opacity: f32) -> [f32; 4] {
    let alpha = f32::from(color.alpha) / 255.0 * opacity;
    [
        f32::from(color.red) * alpha,
        f32::from(color.green) * alpha,
        f32::from(color.blue) * alpha,
        alpha,
    ]
}

// the curve between two stops whose colors are mixed half and half elsewhere than in the middle,
// drawn through as many stops, at the same spots, as in chromium
fn bend_ramp(
    ramp: &mut Vec<(f32, [f32; 4])>,
    before: (f32, [f32; 4]),
    halfway: f32,
    after: (f32, [f32; 4]),
    interpolation: Option<crate::css::ColorInterpolation>,
) {
    const NEAR: f32 = 1e-5;
    let (left, right) = (halfway - before.0, after.0 - halfway);
    if (left - right).abs() < NEAR {
        return;
    }
    if left < NEAR || right < NEAR {
        ramp.push((halfway, if left < NEAR { after.1 } else { before.1 }));
        return;
    }
    let offsets: [f32; 9] = std::array::from_fn(|step| {
        let step = step as f32;
        match left > right {
            true if step < 7.0 => before.0 + left * (7.0 + step) / 13.0,
            true => halfway + right * (step - 6.0) / 3.0,
            false if step < 2.0 => before.0 + left * (step + 1.0) / 3.0,
            false => halfway + right * (step - 2.0) / 13.0,
        }
    });
    let span = left + right;
    let power = 0.5_f32.ln() / (left / span).ln();
    for offset in offsets {
        let share = ((offset - before.0) / span).powf(power);
        let color = match interpolation {
            Some(space) => {
                premultiplied(sample_ramp_in_space(before.1, after.1, share, space), 1.0)
            }
            None => std::array::from_fn(|channel| {
                before.1[channel] + (after.1[channel] - before.1[channel]) * share
            }),
        };
        ramp.push((offset, color));
    }
}

struct ShadowFill {
    shape: Shape,
    blur: f32,
    // the border box an outer shadow stays outside of, or the padding box an inset one fills
    frame: Shape,
    inset: bool,
    color: Color,
}

// how much of each pixel a shape covers once blurred by a gaussian of deviation `sigma`, in
// device pixels, asked a row of pixel centers at a time. a blurred edge is the error function
// of the distance to it, exact axis by axis for a square shape, and an unblurred square
// covers each pixel by its overlap. a rounded shape blurs row by row, as gpui draws shadows:
// each row is a span whose ends follow the corner curve and blurs exactly across, and four
// rows under the gaussian sum the blur down. what the pixels of a row share is worked out
// once a row, and what stays the same from row to row once a column
struct Blurred {
    shape: Shape,
    sigma: f32,
    scale: f32,
    half_width: f32,
    left: u32,
    columns: u32,
    // columns where a square shape's horizontal blur coverage is exactly one
    square_settled: std::ops::Range<u32>,
    // by column: a square shape's coverage across, or a rounded one's span on the rows clear
    // of its corners, with the reach the span was worked out for
    across: Vec<Option<(u32, f32)>>,
}

#[derive(Clone)]
enum BlurredRow {
    // a square shape's coverage down, at the row's height
    Square(f32),
    Sharp {
        y: f32,
        y_outside: bool,
        whole: std::ops::Range<u32>,
    },
    // for the left half and the right, then the step between the four rows summed
    Rounded([BlurredHalf; 2], f32),
}

#[derive(Clone)]
struct BlurredHalf {
    // the reach and the weight of each of the four rows summed
    samples: [(f32, f32); 4],
    // whether all four reach the same
    level: bool,
    // the pixels so far inside every reach that each row's span is exactly one, and the
    // coverage they all then have
    settled: (std::ops::Range<u32>, f32),
}

fn blurred_axis(start: f32, length: f32, at: f32, sigma: f32) -> f32 {
    if length <= 0.0 {
        0.0
    } else if sigma < 0.5 {
        ((start + length).min(at + 0.5) - start.max(at - 0.5)).clamp(0.0, 1.0)
    } else {
        let scale = sigma * std::f32::consts::SQRT_2;
        0.5 * (erf((at - start) / scale) - erf((at - start - length) / scale))
    }
}

impl Blurred {
    fn new(shape: Shape, sigma: f32, columns: std::ops::Range<u32>) -> Self {
        let is_square = shape.is_square();
        let needs_cache = is_square || sigma >= 0.5;
        let square_settled = if is_square {
            let margin = if sigma < 0.5 {
                0.5
            } else {
                4.5 * sigma * std::f32::consts::SQRT_2
            };
            let from =
                ((shape.x + margin).ceil().max(columns.start as f32) as u32).min(columns.end);
            let to = ((shape.x + shape.width - margin).floor().max(0.0) as u32).min(columns.end);
            let one =
                |pixel: u32| blurred_axis(shape.x, shape.width, pixel as f32 + 0.5, sigma) == 1.0;
            if from < to && one(from) && one(to - 1) {
                from..to
            } else {
                0..0
            }
        } else {
            0..0
        };
        Self {
            shape,
            sigma,
            scale: sigma * std::f32::consts::SQRT_2,
            half_width: shape.width / 2.0,
            left: columns.start,
            columns: columns.len() as u32,
            square_settled,
            across: if needs_cache {
                vec![None; columns.len()]
            } else {
                Vec::new()
            },
        }
    }

    fn row(&self, y: f32) -> BlurredRow {
        let (shape, sigma) = (self.shape, self.sigma);
        let columns = self.left..self.left + self.columns;
        if shape.is_square() {
            return BlurredRow::Square(blurred_axis(shape.y, shape.height, y, sigma));
        }
        if sigma < 0.5 {
            let y_outside = shape.y - y >= 0.5 || y - shape.y - shape.height >= 0.5;
            let whole = if y_outside {
                columns.start..columns.start
            } else {
                shape.whole_run(y, columns)
            };
            return BlurredRow::Sharp {
                y,
                y_outside,
                whole,
            };
        }
        let half = (shape.width / 2.0, shape.height / 2.0);
        let local = y - shape.y - half.1;
        let start = (-3.0 * sigma).clamp(local - half.1, local + half.1);
        let end = (3.0 * sigma).clamp(local - half.1, local + half.1);
        let step = (end - start) / 4.0;
        let scale = sigma * std::f32::consts::SQRT_2;
        let middle = shape.x + half.0;
        let corners = if local > 0.0 {
            [(3, false), (2, true)]
        } else {
            [(0, false), (1, true)]
        };
        let halves = corners.map(|(corner, right)| {
            let (radius_x, radius_y) = shape.radii[corner];
            let radius = ((radius_x + radius_y) / 2.0).min(half.0).min(half.1);
            let samples: [(f32, f32); 4] = std::array::from_fn(|sample| {
                let offset = start + step * (sample as f32 + 0.5);
                let row = (half.1 - radius - (local - offset).abs()).min(0.0);
                let reach = half.0 - radius + (radius * radius - row * row).max(0.0).sqrt();
                let weight = (-offset * offset / (2.0 * sigma * sigma)).exp()
                    / (sigma * (2.0 * std::f32::consts::PI).sqrt());
                (reach, weight)
            });
            let level = samples
                .iter()
                .all(|sample| sample.0.to_bits() == samples[0].0.to_bits());
            // the error function comes out as exactly one a little past four deviations, so
            // well inside the shortest reach every span is one; the ends are checked by the
            // arithmetic `at` uses, and what lies between them is further inside still
            let inside = samples
                .iter()
                .fold(f32::INFINITY, |least, sample| least.min(sample.0))
                - 4.5 * scale;
            let whole = |pixel: u32| {
                let local = pixel as f32 + 0.5 - shape.x - shape.width / 2.0;
                (local > 0.0) == right
                    && samples.iter().all(|&(reach, _)| {
                        0.5 * (erf((local + reach) / scale) - erf((local - reach) / scale)) == 1.0
                    })
            };
            let (from, to) = if right {
                (middle, middle + inside)
            } else {
                (middle - inside, middle)
            };
            let from = (from.ceil().max(columns.start as f32) as u32).min(columns.end);
            let to = (to.floor().max(0.0) as u32).min(columns.end);
            let run = if from < to && whole(from) && whole(to - 1) {
                from..to
            } else {
                0..0
            };
            BlurredHalf {
                samples,
                level,
                settled: (run, samples.iter().map(|&(_, weight)| weight * step).sum()),
            }
        });
        BlurredRow::Rounded(halves, step)
    }

    fn at(&mut self, row: &BlurredRow, pixel_x: u32) -> f32 {
        let (shape, sigma) = (self.shape, self.sigma);
        let x = pixel_x as f32 + 0.5;
        match row {
            BlurredRow::Square(down) => {
                let kept = &mut self.across[(pixel_x - self.left) as usize];
                let across = match *kept {
                    Some((_, across)) => across,
                    None => {
                        let across = blurred_axis(shape.x, shape.width, x, sigma);
                        *kept = Some((0, across));
                        across
                    }
                };
                across * down
            }
            BlurredRow::Sharp {
                y,
                y_outside,
                whole,
            } => {
                if *y_outside || shape.x - x >= 0.5 || x - shape.x - shape.width >= 0.5 {
                    return 0.0;
                }
                if whole.contains(&pixel_x) {
                    return 1.0;
                }
                (0.5 - shape.signed_distance((x, *y))).clamp(0.0, 1.0)
            }
            BlurredRow::Rounded(halves, step) => {
                let scale = self.scale;
                let local = x - shape.x - self.half_width;
                let BlurredHalf {
                    samples,
                    level,
                    settled,
                } = &halves[usize::from(local > 0.0)];
                if settled.0.contains(&pixel_x) {
                    return settled.1;
                }
                let span = |reach: f32| {
                    if reach == 0.0 {
                        0.0
                    } else {
                        0.5 * (erf((local + reach) / scale) - erf((local - reach) / scale))
                    }
                };
                if !level {
                    let mut sum = 0.0_f32;
                    let mut prev_bits = u32::MAX;
                    let mut prev_span = 0.0_f32;
                    for &(reach, weight) in samples {
                        let bits = reach.to_bits();
                        let s = if bits == prev_bits {
                            prev_span
                        } else {
                            let computed = span(reach);
                            prev_bits = bits;
                            prev_span = computed;
                            computed
                        };
                        sum += s * weight * step;
                    }
                    return sum;
                }
                let reach = samples[0].0;
                let kept = &mut self.across[(pixel_x - self.left) as usize];
                let across = match *kept {
                    Some((known, across)) if known == reach.to_bits() => across,
                    _ => {
                        let across = span(reach);
                        *kept = Some((reach.to_bits(), across));
                        across
                    }
                };
                across * settled.1
            }
        }
    }
}

#[derive(PartialEq, Eq)]
struct ShadowMaskKey {
    dims: [u32; 2],
    inset: bool,
    color_alpha: u8,
    floats: [u32; 25],
}

impl ShadowMaskKey {
    fn fast_hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = crate::hashing::Fast::default();
        self.dims.hash(&mut h);
        self.inset.hash(&mut h);
        self.color_alpha.hash(&mut h);
        self.floats.hash(&mut h);
        h.finish()
    }
}

struct ShadowMaskEntry {
    hash: u64,
    key: ShadowMaskKey,
    alpha: Rc<[u8]>,
    used: u64,
}

#[derive(Default)]
struct ShadowMasks {
    entries: Vec<ShadowMaskEntry>,
    bytes: usize,
    clock: u64,
}

impl ShadowMasks {
    const MAX_MASK_PIXELS: u64 = 65_536;
    const MAX_ENTRIES: usize = 64;
    const MAX_BYTES: usize = 1024 * 1024;

    fn find(&mut self, key: &ShadowMaskKey) -> Option<Rc<[u8]>> {
        self.clock += 1;
        let clock = self.clock;
        let hash = key.fast_hash();
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.hash == hash && entry.key == *key)?;
        entry.used = clock;
        Some(entry.alpha.clone())
    }

    fn insert(&mut self, key: ShadowMaskKey, alpha: Rc<[u8]>) {
        let hash = key.fast_hash();
        while self.entries.len() >= Self::MAX_ENTRIES
            || self.bytes.saturating_add(alpha.len()) > Self::MAX_BYTES
        {
            let Some(oldest) = (0..self.entries.len()).min_by_key(|&i| self.entries[i].used) else {
                break;
            };
            self.bytes -= self.entries.swap_remove(oldest).alpha.len();
        }
        self.bytes += alpha.len();
        self.clock += 1;
        self.entries.push(ShadowMaskEntry {
            hash,
            key,
            alpha,
            used: self.clock,
        });
    }
}

thread_local! {
    static SHADOW_MASKS: RefCell<ShadowMasks> = RefCell::new(ShadowMasks::default());
}

fn shadow_mask_key(
    shape: Shape,
    frame: Shape,
    sigma: f32,
    inset: bool,
    color_alpha: u8,
    width: u32,
    height: u32,
) -> ShadowMaskKey {
    ShadowMaskKey {
        dims: [width, height],
        inset,
        color_alpha,
        floats: [
            shape.x,
            shape.y,
            shape.width,
            shape.height,
            shape.radii[0].0,
            shape.radii[0].1,
            shape.radii[1].0,
            shape.radii[1].1,
            shape.radii[2].0,
            shape.radii[2].1,
            shape.radii[3].0,
            shape.radii[3].1,
            frame.x,
            frame.y,
            frame.width,
            frame.height,
            frame.radii[0].0,
            frame.radii[0].1,
            frame.radii[1].0,
            frame.radii[1].1,
            frame.radii[2].0,
            frame.radii[2].1,
            frame.radii[3].0,
            frame.radii[3].1,
            sigma,
        ]
        .map(f32::to_bits),
    }
}

fn render_shadow_mask(
    shape: Shape,
    frame: Shape,
    sigma: f32,
    inset: bool,
    color_alpha: u8,
    width: u32,
    height: u32,
) -> Rc<[u8]> {
    let mut out = vec![0_u8; width as usize * height as usize];
    let frame_square = frame.is_square();
    let frame_touch_x = narrow_axis(0..width, frame.x, frame.width);
    let mut blurred = Blurred::new(shape, sigma, 0..width);
    let scale_color = Color::rgba(0, 0, 0, color_alpha);
    for pixel_y in 0..height {
        let y = pixel_y as f32 + 0.5;
        let frame_y_cov = if frame_square {
            blurred_axis(frame.y, frame.height, y, 0.0)
        } else {
            1.0
        };
        let frame_y_outside = if frame_square {
            frame_y_cov <= 0.0
        } else {
            frame.y - y >= 0.5 || y - frame.y - frame.height >= 0.5
        };
        if inset && frame_y_outside {
            continue;
        }
        let frame_whole = if frame_y_outside {
            0..0
        } else {
            frame.whole_run(y, 0..width)
        };
        if !inset && frame_whole.start == 0 && frame_whole.end >= width {
            continue;
        }
        let blurred_row = blurred.row(y);
        let (row_start, row_end) = if inset {
            (frame_touch_x.start, frame_touch_x.end)
        } else {
            (0, width)
        };
        let row_base = pixel_y as usize * width as usize;
        for px in row_start..row_end {
            if !inset && frame_whole.contains(&px) {
                continue;
            }
            let x = px as f32 + 0.5;
            let inside = if frame_y_outside {
                0.0
            } else if frame_whole.contains(&px) {
                1.0
            } else if frame_square {
                frame_y_cov * blurred_axis(frame.x, frame.width, x, 0.0)
            } else if frame.x - x >= 0.5 || x - frame.x - frame.width >= 0.5 {
                0.0
            } else {
                frame.coverage((x, y))
            };
            let shade = if inset { inside } else { 1.0 - inside };
            if shade <= 0.0 {
                continue;
            }
            let covered = blurred.at(&blurred_row, px);
            let alpha = shade * if inset { 1.0 - covered } else { covered };
            if alpha > 0.0 {
                out[row_base + px as usize] = scale_color.scale_alpha(alpha.min(1.0)).alpha;
            }
        }
    }
    Rc::from(out)
}

// abramowitz and stegun 7.1.26, within 1.5e-7
fn erf(x: f32) -> f32 {
    if x.abs() >= 5.0 {
        return 1.0_f32.copysign(x);
    }
    let t = 1.0 / (1.0 + 0.327_591_1 * x.abs());
    let poly = t
        * (0.254_829_6
            + t * (-0.284_496_74 + t * (1.421_413_7 + t * (-1.453_152 + t * 1.061_405_4))));
    (1.0 - poly * (-x * x).exp()).copysign(x)
}

// an outer shadow grows from the border box and an inset one shrinks from the padding box
fn paint_shadow(
    canvas: &mut Canvas,
    shadow: &crate::layout::ResolvedShadow,
    border_box: Shape,
    padding_box: Shape,
    opacity: f32,
    clip: Option<Rect>,
) {
    let _profile = crate::profile::scope("paint: shadow");
    let (frame, mut base) = if shadow.inset {
        (padding_box, padding_box.outset(-shadow.spread))
    } else {
        (border_box, border_box.outset(shadow.spread))
    };
    base.x += shadow.offset_x;
    base.y += shadow.offset_y;
    if shadow.inset {
        let [left, right] = shadow.open;
        let past_left = if left {
            shadow.blur + shadow.offset_x.max(0.0)
        } else {
            0.0
        };
        let past_right = if right {
            shadow.blur - shadow.offset_x.min(0.0)
        } else {
            0.0
        };
        base.x -= past_left;
        base.width += past_left + past_right;
    }
    canvas.fill_shadow(
        ShadowFill {
            shape: base,
            blur: shadow.blur,
            frame,
            inset: shadow.inset,
            color: shadow.color.scale_alpha(opacity),
        },
        clip,
    );
}

struct BorderSides {
    // top, right, bottom and left, in layout pixels
    widths: [f32; 4],
    styles: [BorderStyle; 4],
    colors: [Color; 4],
}

// where a pixel sits on its border side, in device pixels
struct BorderSpot {
    along: f32,
    // from the outer edge inward
    across: f32,
    width: f32,
    length: f32,
}

// the lit and the shaded color of a carved border, as blink picks them: black, which can get no
// darker, is lightened for both, and a color near white keeps its own for the lit one
fn edge_colors(color: Color) -> (Color, Color) {
    let [red, green, blue] = [color.red, color.green, color.blue];
    let brightest = f32::from(red.max(green).max(blue)) / 255.0;
    let scaled = |color: Color, factor: f32| {
        let part = |value: u8| (f32::from(value) / 255.0 * factor * 255.999).min(255.0) as u8;
        Color {
            red: part(color.red),
            green: part(color.green),
            blue: part(color.blue),
            ..color
        }
    };
    let lighter = |color: Color| {
        let brightest = f32::from(color.red.max(color.green).max(color.blue)) / 255.0;
        if brightest == 0.0 {
            return Color {
                red: 84,
                green: 84,
                blue: 84,
                ..color
            };
        }
        scaled(color, (brightest + 0.33).min(1.0) / brightest)
    };
    let distance = |from: i32| {
        [red, green, blue]
            .map(|value| (i32::from(value) - from).pow(2))
            .iter()
            .sum::<i32>()
    };
    if distance(0) <= 3 * 32 * 32 {
        let shade = lighter(color);
        return (lighter(shade), shade);
    }
    let lit = if distance(255) > 3 * 25 * 25 {
        lighter(color)
    } else {
        color
    };
    (lit, scaled(color, (brightest - 0.33).max(0.0) / brightest))
}

// the gap that fits whole dashes along a side with one at each end, of the two dash counts
// around the usual gap the one whose gap is nearest it, as chromium picks
fn fitted_gap(length: f32, dash: f32, usual: f32) -> f32 {
    let fewer = ((length + usual) / (dash + usual)).floor();
    let gap = |dashes: f32| (length - dashes * dash) / (dashes - 1.0);
    let more = gap(fewer + 1.0);
    if fewer >= 2.0 && (more <= 0.0 || (gap(fewer) - usual).abs() < (more - usual).abs()) {
        gap(fewer)
    } else {
        more
    }
}

// a dashed or dotted border the same all round with round corners, which chromium strokes as one
// loop along its center line, starting where the top edge leaves the top left corner and fitting
// whole dashes with even gaps all the way round
struct DashedLoop {
    // center line edges: left, top, right, bottom
    edges: [f32; 4],
    // center line corner radii from the top left, clockwise
    radii: [f32; 4],
    // where each part starts along the loop: top, top right, right, bottom right, bottom, bottom
    // left, left, top left, and the whole length
    starts: [f32; 9],
    width: f32,
    dash: f32,
    period: f32,
    round_dots: bool,
}

impl DashedLoop {
    fn new(outer: &Shape, width: f32, style: BorderStyle) -> Option<Self> {
        let (dash, gap) = match style {
            BorderStyle::Dashed if width >= 3.0 => (width * 2.0, width),
            BorderStyle::Dashed => ((width * 3.0).max(1.0), width * 2.0),
            BorderStyle::Dotted => (width.max(1.0), width.max(1.0)),
            _ => return None,
        };
        // a square corner gets a dash through it, as when sides are dashed one by one
        if outer
            .radii
            .iter()
            .any(|&(x, y)| x <= 0.0 || (x - y).abs() > 0.01)
        {
            return None;
        }
        // chromium insets the line the dashes follow by whole pixels
        let inset = (width / 2.0).floor();
        let edges = [
            outer.x + inset,
            outer.y + inset,
            outer.x + outer.width - inset,
            outer.y + outer.height - inset,
        ];
        let radii = outer.radii.map(|(radius, _)| (radius - inset).max(0.0));
        let [left, top, right, bottom] = edges;
        let arc = |radius: f32| radius * std::f32::consts::FRAC_PI_2;
        let parts = [
            right - radii[1] - left - radii[0],
            arc(radii[1]),
            bottom - radii[2] - top - radii[1],
            arc(radii[2]),
            right - radii[2] - left - radii[3],
            arc(radii[3]),
            bottom - radii[3] - top - radii[0],
            arc(radii[0]),
        ];
        let mut starts = [0.0; 9];
        for (index, part) in parts.iter().enumerate() {
            starts[index + 1] = starts[index] + part.max(0.0);
        }
        let length = starts[8].floor();
        let fewer = (length / (dash + gap)).floor().max(1.0);
        let more = fewer + 1.0;
        let dashes = if (length / fewer - dash - gap).abs() <= (length / more - dash - gap).abs() {
            fewer
        } else {
            more
        };
        // the square dots of a border under 4px keep their spacing and leave a seam at the start
        let period = if style == BorderStyle::Dotted && width < 4.0 {
            dash + gap
        } else {
            length / dashes
        };
        Some(Self {
            edges,
            radii,
            starts,
            width,
            dash,
            period,
            round_dots: style == BorderStyle::Dotted && width >= 4.0,
        })
    }

    fn corner(&self, corner: usize) -> (f32, f32) {
        let [left, top, right, bottom] = self.edges;
        let radius = self.radii[corner];
        match corner {
            0 => (left + radius, top + radius),
            1 => (right - radius, top + radius),
            2 => (right - radius, bottom - radius),
            _ => (left + radius, bottom - radius),
        }
    }

    // how far along the loop the center line point nearest a pixel is
    fn along(&self, (x, y): (f32, f32)) -> f32 {
        for corner in 0..4 {
            let radius = self.radii[corner];
            let (cx, cy) = self.corner(corner);
            let (dx, dy) = (x - cx, y - cy);
            let outside = match corner {
                0 => dx < 0.0 && dy < 0.0,
                1 => dx > 0.0 && dy < 0.0,
                2 => dx > 0.0 && dy > 0.0,
                _ => dx < 0.0 && dy > 0.0,
            };
            if radius > 0.0 && outside {
                // the angle swept clockwise from where this corner's arc begins
                let swept = match corner {
                    0 => (-dy).atan2(-dx),
                    1 => dx.atan2(-dy),
                    2 => dy.atan2(dx),
                    _ => (-dx).atan2(dy),
                };
                return self.starts[[7, 1, 3, 5][corner]] + radius * swept;
            }
        }
        let [left, top, right, bottom] = self.edges;
        let nearest = [y - top, right - x, bottom - y, x - left]
            .iter()
            .enumerate()
            .min_by(|first, second| first.1.abs().total_cmp(&second.1.abs()))
            .map_or(0, |(side, _)| side);
        let run = |from: f32, part: usize| {
            self.starts[part] + from.clamp(0.0, self.starts[part + 1] - self.starts[part])
        };
        match nearest {
            0 => run(x - left - self.radii[0], 0),
            1 => run(y - top - self.radii[1], 2),
            2 => run(right - self.radii[2] - x, 4),
            _ => run(bottom - self.radii[3] - y, 6),
        }
    }

    // the center line point a distance along the loop
    fn point(&self, along: f32) -> (f32, f32) {
        let along = along.rem_euclid(self.starts[8]);
        let part = (0..8)
            .find(|&part| along < self.starts[part + 1])
            .unwrap_or(7);
        let into = along - self.starts[part];
        let [left, top, right, bottom] = self.edges;
        if part % 2 == 0 {
            return match part {
                0 => (left + self.radii[0] + into, top),
                2 => (right, top + self.radii[1] + into),
                4 => (right - self.radii[2] - into, bottom),
                _ => (left, bottom - self.radii[3] - into),
            };
        }
        let corner = (part / 2 + 1) % 4;
        let radius = self.radii[corner];
        let (cx, cy) = self.corner(corner);
        let swept = into / radius.max(f32::EPSILON);
        let (sin, cos) = swept.sin_cos();
        match corner {
            0 => (cx - cos * radius, cy - sin * radius),
            1 => (cx + sin * radius, cy - cos * radius),
            2 => (cx + cos * radius, cy + sin * radius),
            _ => (cx - sin * radius, cy + cos * radius),
        }
    }

    fn coverage(&self, center: (f32, f32)) -> f32 {
        let along = self.along(center);
        if self.round_dots {
            // round caps on a dash of no length, so each dot is centered where its dash starts
            let dot = self.point((along / self.period).round() * self.period);
            let distance = ((center.0 - dot.0).powi(2) + (center.1 - dot.1).powi(2)).sqrt();
            return (self.width / 2.0 - distance + 0.5).clamp(0.0, 1.0);
        }
        let phase = along.rem_euclid(self.period);
        ((self.dash - phase + 0.5).clamp(0.0, 1.0) * (phase + 0.5).clamp(0.0, 1.0))
            .max((phase - self.period + 0.5).clamp(0.0, 1.0))
    }
}

// the color and pattern coverage a border style gives one pixel of a side
fn border_pixel(style: BorderStyle, color: Color, side: usize, spot: BorderSpot) -> (Color, f32) {
    let BorderSpot {
        along,
        across,
        width,
        length,
    } = spot;
    let (color, shade) = match style {
        BorderStyle::Inset | BorderStyle::Outset | BorderStyle::Groove | BorderStyle::Ridge => {
            edge_colors(color)
        }
        _ => (color, color),
    };
    // light falls on the bottom and right of an outset box
    let lit = side == 1 || side == 2;
    let inner_half = across > width / 2.0;
    match style {
        BorderStyle::Dashed => {
            // chromium's dashes: twice the width and a gap of one width from 3px up, three and
            // two widths below, and a side too short for two dashes stays solid
            let (dash_ratio, gap_ratio) = if width >= 3.0 { (2.0, 1.0) } else { (3.0, 2.0) };
            let dash = (width * dash_ratio).max(1.0);
            if length <= dash * 2.0 {
                return (color, 1.0);
            }
            let period = dash + fitted_gap(length, dash, width * gap_ratio);
            let phase = along.rem_euclid(period);
            let coverage = ((dash - phase + 0.5).clamp(0.0, 1.0) * (phase + 0.5).clamp(0.0, 1.0))
                .max((phase - period + 0.5).clamp(0.0, 1.0));
            (color, coverage)
        }
        // chromium squares the dots of a border under 4px: one in each corner, and between them one
        // every two widths, with what is left over shared by the gaps next to the corners
        BorderStyle::Dotted if (2.0..4.0).contains(&width) => {
            if length <= width * 2.0 {
                return (color, 1.0);
            }
            let period = width * 2.0;
            let over = (length - width).rem_euclid(period);
            let (corner, shift) = if over == 3.0 && width == 3.0 {
                (4.0, 1.0)
            } else if over < width {
                (width, (over / 2.0).ceil())
            } else {
                (width, -((period - over) / 2.0).ceil())
            };
            let first = period + shift;
            let start = first + ((along - first) / period).floor() * period;
            let between =
                start >= first && along < start + width && start + width <= length - width;
            let covered = along < corner || along >= length - corner || between;
            (color, if covered { 1.0 } else { 0.0 })
        }
        BorderStyle::Dotted if width >= 4.0 => {
            if length <= width * 2.0 {
                return (color, 1.0);
            }
            let period = width + fitted_gap(length, width, width);
            let dot = (along / period).floor() * period + width / 2.0;
            let distance = ((along - dot).powi(2) + (across - width / 2.0).powi(2)).sqrt();
            (color, (width / 2.0 - distance + 0.5).clamp(0.0, 1.0))
        }
        BorderStyle::Dotted => {
            let phase = along.rem_euclid(width.max(1.0) * 2.0);
            (color, if phase < width.max(1.0) { 1.0 } else { 0.0 })
        }
        BorderStyle::Double if width >= 3.0 => {
            let third = width / 3.0;
            let coverage = (third - across + 0.5)
                .clamp(0.0, 1.0)
                .max((across - third * 2.0 + 0.5).clamp(0.0, 1.0));
            (color, coverage)
        }
        BorderStyle::Inset => (if lit { color } else { shade }, 1.0),
        BorderStyle::Outset => (if lit { shade } else { color }, 1.0),
        BorderStyle::Groove => (if lit == inner_half { shade } else { color }, 1.0),
        BorderStyle::Ridge => (if lit == inner_half { color } else { shade }, 1.0),
        _ => (color, 1.0),
    }
}

// the device pixels a span covers once its edges snap, never thinner than one pixel
fn snap_span(start: f32, length: f32, limit: u32) -> (u32, u32) {
    let first = layout_units(start).round();
    let last = layout_units(start + length).round().max(first + 1.0);
    (
        (first.max(0.0) as u32).min(limit),
        (last.max(0.0) as u32).min(limit),
    )
}

// a fieldset paints its border and background from the middle of its legend down: the rect
// that starts there, and the parts of it the border paints in, which leave out the top
// border behind the legend; a table paints them without its captions
fn border_area(layout_box: &LayoutBox, rect: Rect) -> (Rect, Option<[Rect; 3]>) {
    let Some((shift, left, right)) = layout_box.legend_gap() else {
        return (layout_box.without_captions(rect), None);
    };
    let rect = Rect {
        y: rect.y + shift,
        height: (rect.height - shift).max(0.0),
        ..rect
    };
    let top = layout_box.border.widths.top;
    let band = |x: f32, width: f32| Rect {
        x,
        y: rect.y,
        width: width.max(0.0),
        height: top,
    };
    let below = Rect {
        y: rect.y + top,
        height: (rect.height - top).max(0.0),
        ..rect
    };
    (
        rect,
        Some([
            below,
            band(rect.x, left),
            band(rect.x + right, rect.width - right),
        ]),
    )
}

// the tiles a stretch of an image makes of some room: where the first starts, how far each is
// from the next, how large they are and how many
fn border_tiles(fit: TileFit, size: f32, room: f32) -> (f32, f32, f32, usize) {
    const MOST: f32 = 4096.0;
    let whole = (0.0, room, room, 1);
    if size <= 0.0 || room / size > MOST {
        return whole;
    }
    match fit {
        TileFit::Stretch => whole,
        TileFit::Repeat => {
            let before = ((room - size) / 2.0 / size).ceil().max(0.0);
            let start = (room - size) / 2.0 - before * size;
            (start, size, size, 2 * before as usize + 1)
        }
        TileFit::Round => {
            let count = (room / size).round().max(1.0);
            (0.0, room / count, room / count, count as usize)
        }
        TileFit::Space => {
            let count = (room / size).floor();
            let gap = (room - count * size) / (count + 1.0);
            (gap, size + gap, size, count as usize)
        }
    }
}

// draws the border image in nine parts, the corners first, and tells whether there was one to
// draw, which takes the place of the border's lines
fn paint_border_image(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    outer: Shape,
    opacity: f32,
    clip: Option<Rect>,
) -> bool {
    let Some(border) = layout_box.border_image() else {
        return false;
    };
    let layers = border.image.map(|image| image.layers()).unwrap_or_default();
    let Some(layer) = layers.first() else {
        return false;
    };
    let found = match &layer.image {
        LayerImage::Url(source) => {
            let of_box = |image: &&ImageLayer| {
                image.background == Some(*source) && image.node == layout_box.node
            };
            match images.iter().find(of_box) {
                Some(found) => Some(&found.image),
                None => return false,
            }
        }
        LayerImage::Gradient(_) => None,
        _ => return false,
    };
    let font_size = layout_box.font_size;
    let widths = layout_box.border.widths;
    let widths = [widths.top, widths.right, widths.bottom, widths.left];
    let outsets: [f32; 4] = std::array::from_fn(|side| match border.outsets[side] {
        Reach::Auto => 0.0,
        Reach::Times(times) => times * widths[side],
        Reach::Length(length) => length.resolve(0.0, font_size).unwrap_or(0.0),
    });
    let area = inset_rect_by(shape_rect(outer), outsets.map(|outset| -outset));
    let (width, height) = found
        .and_then(|image| image.natural(layer.resolution.max(1e-3)).size)
        .unwrap_or((area.width, area.height));
    if width <= 0.0 || height <= 0.0 || area.width <= 0.0 || area.height <= 0.0 {
        return true;
    }
    let across = |side: usize, size: (f32, f32)| if side % 2 == 1 { size.0 } else { size.1 };
    let slices: [f32; 4] = std::array::from_fn(|side| {
        let extent = across(side, (width, height));
        let slice = match border.slices[side] {
            Length::Px(pixels) if found.is_some() => pixels / layer.resolution.max(1e-3),
            length => length.resolve(extent, font_size).unwrap_or(0.0),
        };
        slice.clamp(0.0, extent)
    });
    let mut edges: [f32; 4] = std::array::from_fn(|side| match border.widths[side] {
        Reach::Auto => slices[side],
        Reach::Times(times) => times * widths[side],
        Reach::Length(length) => length
            .resolve(across(side, (area.width, area.height)), font_size)
            .unwrap_or(0.0),
    });
    let shrink = (area.width / (edges[1] + edges[3]))
        .min(area.height / (edges[0] + edges[2]))
        .min(1.0);
    edges = edges.map(|edge| edge * shrink);
    let from = [
        [
            (0.0, slices[3]),
            (slices[3], width - slices[1] - slices[3]),
            (width - slices[1], slices[1]),
        ],
        [
            (0.0, slices[0]),
            (slices[0], height - slices[0] - slices[2]),
            (height - slices[2], slices[2]),
        ],
    ];
    let to = [
        [
            (area.x, edges[3]),
            (area.x + edges[3], area.width - edges[1] - edges[3]),
            (area.right() - edges[1], edges[1]),
        ],
        [
            (area.y, edges[0]),
            (area.y + edges[0], area.height - edges[0] - edges[2]),
            (area.bottom() - edges[2], edges[2]),
        ],
    ];
    let scale =
        |edge: usize| (slices[edge] > 0.0 && edges[edge] > 0.0).then(|| edges[edge] / slices[edge]);
    for (column, row) in [
        (0, 0),
        (2, 0),
        (0, 2),
        (2, 2),
        (1, 0),
        (1, 2),
        (0, 1),
        (2, 1),
        (1, 1),
    ] {
        let ((left, slice_width), (top, slice_height)) = (from[0][column], from[1][row]);
        let ((x, room_x), (y, room_y)) = (to[0][column], to[1][row]);
        let unseen = [slice_width, slice_height, room_x, room_y]
            .iter()
            .any(|side| *side <= 0.0);
        if unseen || (column, row) == (1, 1) && !border.fill {
            continue;
        }
        // a side keeps the image's proportions, and the middle takes the scale of the sides by it
        let tile_x = match (column, row) {
            (1, 1) => scale(0).or(scale(2)).unwrap_or(1.0),
            (1, _) => room_y / slice_height,
            _ => room_x / slice_width,
        };
        let tile_y = match (column, row) {
            (1, 1) => scale(3).or(scale(1)).unwrap_or(1.0),
            (_, 1) => room_x / slice_width,
            _ => room_y / slice_height,
        };
        let fit = |middle: bool, axis: usize| match middle {
            true => border.fits[axis],
            false => TileFit::Stretch,
        };
        let tiles_x = border_tiles(fit(column == 1, 0), tile_x * slice_width, room_x);
        let tiles_y = border_tiles(fit(row == 1, 1), tile_y * slice_height, room_y);
        let Some(clip) = intersect_clip(
            clip,
            Rect {
                x,
                y,
                width: room_x,
                height: room_y,
            },
        ) else {
            continue;
        };
        for (at_y, at_x) in (0..tiles_y.3).flat_map(|y| (0..tiles_x.3).map(move |x| (y, x))) {
            let tile = Rect {
                x: x + tiles_x.0 + tiles_x.1 * at_x as f32,
                y: y + tiles_y.0 + tiles_y.1 * at_y as f32,
                width: tiles_x.2,
                height: tiles_y.2,
            };
            let (scale_x, scale_y) = (tile.width / slice_width, tile.height / slice_height);
            let placement = Rect {
                x: tile.x - left * scale_x,
                y: tile.y - top * scale_y,
                width: width * scale_x,
                height: height * scale_y,
            };
            let shape = Shape::square(tile);
            match (&layer.image, found) {
                (_, Some(image)) => paint_image(
                    canvas,
                    ImageDraw {
                        image,
                        placement,
                        area: shape,
                        clip: Some(clip),
                        opacity,
                        repeat: (false, false),
                        video: None,
                        nearest: layout_box.pixelated,
                    },
                ),
                (LayerImage::Gradient(gradient), _) => {
                    let once = (false, false);
                    let ramp = Ramp::new(canvas, gradient, placement, once, font_size, opacity);
                    if let Some(ramp) = ramp {
                        canvas.fill_shape(shape, &Paint::Ramp(ramp), Some(clip));
                    }
                }
                _ => {}
            }
        }
    }
    true
}

fn paint_border(
    canvas: &mut Canvas,
    outer: Shape,
    inner: Shape,
    border: &BoxBorder,
    opacity: f32,
    clip: Option<Rect>,
) {
    // a collapsed table and its cells hold border room whose lines are painted apart
    if border.is_none() || border.styles == [BorderStyle::None; 4] {
        return;
    }
    let look = border.styles[0];
    if look != look.plain() {
        // the look of a control is a line a pixel wide however much room its border takes
        let widths = ResolvedEdges {
            top: 1.0,
            right: 1.0,
            bottom: 1.0,
            left: 1.0,
        };
        let line = BoxBorder {
            widths,
            styles: [BorderStyle::Solid; 4],
            colors: border.colors,
        };
        paint_border(canvas, outer, outer.inset(widths), &line, opacity, clip);
        return;
    }
    let widths = border.widths;
    let sides = BorderSides {
        widths: [widths.top, widths.right, widths.bottom, widths.left],
        styles: border.styles,
        colors: border.colors.map(|color| color.scale_alpha(opacity)),
    };
    let mut drawn = (0..4).filter(|side| sides.widths[*side] > 0.0);
    let first = drawn.clone().next().unwrap_or(0);
    let color = sides.colors[first];
    let plain =
        drawn.all(|side| sides.styles[side] == BorderStyle::Solid && sides.colors[side] == color);
    if plain && outer.is_square() && canvas.grid.is_none() {
        // square solid borders paint as four edges, so the interior is never touched
        let paint = Paint::Solid(color);
        for edge in [
            Rect {
                x: outer.x,
                y: outer.y,
                width: outer.width,
                height: widths.top,
            },
            Rect {
                x: outer.x,
                y: outer.y + outer.height - widths.bottom,
                width: outer.width,
                height: widths.bottom,
            },
            Rect {
                x: outer.x,
                y: outer.y + widths.top,
                width: widths.left,
                height: (outer.height - widths.top - widths.bottom).max(0.0),
            },
            Rect {
                x: outer.x + outer.width - widths.right,
                y: outer.y + widths.top,
                width: widths.right,
                height: (outer.height - widths.top - widths.bottom).max(0.0),
            },
        ] {
            canvas.fill_shape(Shape::square(edge), &paint, clip);
        }
        return;
    }
    canvas.fill_border(outer, inner, &sides, clip);
}

// the marks a form control draws over its box: a check, a dot, an arrow, a slider, a bar
fn paint_control(
    canvas: &mut Canvas,
    control: ControlPaint,
    rect: Rect,
    opacity: f32,
    clip: Option<Rect>,
) {
    let round = |radius: f32| [(radius, radius); 4];
    let line = ResolvedEdges {
        top: 1.0,
        right: 1.0,
        bottom: 1.0,
        left: 1.0,
    };
    // the frame of a checkbox or radio button, and what is inside its line
    let mut frame = |(fill, edge): (Color, Color), radius: f32, solid: bool| {
        let size = rect.width.min(rect.height);
        let square = Rect {
            x: rect.x + (rect.width - size) / 2.0,
            y: rect.y + (rect.height - size) / 2.0,
            width: size,
            height: size,
        };
        let outer = Shape::from_rect(square, round(radius.min(size / 2.0)));
        let solid = solid || size <= 2.0;
        if !solid || edge.alpha < 255 {
            canvas.fill_shape(outer, &Paint::Solid(fill.scale_alpha(opacity)), clip);
        }
        if solid {
            canvas.fill_shape(outer, &Paint::Solid(edge.scale_alpha(opacity)), clip);
        } else {
            let border = BoxBorder {
                widths: line,
                styles: [BorderStyle::Solid; 4],
                colors: [edge; 4],
            };
            paint_border(canvas, outer, outer.inset(line), &border, opacity, clip);
        }
        square
    };
    match control {
        #[cfg(feature = "media")]
        ControlPaint::Media(state) => paint_media_controls(canvas, rect, state, opacity, clip),
        ControlPaint::Checkbox {
            checked,
            indeterminate,
            colors,
        } => {
            let filled = checked || indeterminate;
            let square = frame(colors, 2.0, filled);
            let size = square.width;
            if !filled || size <= 2.0 {
                return;
            }
            let mark = colors.0.scale_alpha(opacity);
            let point = |x: f32, y: f32| (square.x + size * x, square.y + size * y);
            if indeterminate {
                let (x, y) = point(2.5 / 13.0, 5.5 / 13.0);
                canvas.fill_shape(
                    Shape::square(Rect {
                        x,
                        y,
                        width: size * 8.0 / 13.0,
                        height: size * 2.0 / 13.0,
                    }),
                    &Paint::Solid(mark),
                    clip,
                );
            } else {
                let corner = point(0.4, 0.7);
                for ends in [(point(0.2, 0.5), corner), (corner, point(0.8, 0.2))] {
                    canvas.fill_segment(ends, size * 0.16, mark, clip);
                }
            }
        }
        ControlPaint::Radio { checked, colors } => {
            let square = frame(colors, f32::INFINITY, false);
            if checked && square.width > 2.0 {
                let size = square.width * 0.6;
                let dot = Rect {
                    x: square.x + (square.width - size) / 2.0,
                    y: square.y + (square.height - size) / 2.0,
                    width: size,
                    height: size,
                };
                let dot = Shape::from_rect(dot, round(size / 2.0));
                canvas.fill_shape(dot, &Paint::Solid(colors.1.scale_alpha(opacity)), clip);
            }
        }
        ControlPaint::Select { color } => {
            let center = (rect.x + rect.width - 8.0, rect.y + rect.height / 2.0);
            let color = color.scale_alpha(opacity);
            canvas.fill_segment(
                ((center.0 - 4.0, center.1 - 2.0), (center.0, center.1 + 2.0)),
                1.5,
                color,
                clip,
            );
            canvas.fill_segment(
                ((center.0, center.1 + 2.0), (center.0 + 4.0, center.1 - 2.0)),
                1.5,
                color,
                clip,
            );
        }
        ControlPaint::Range {
            fraction,
            accent,
            disabled,
            styled: false,
            travel: (start, length),
            thumb,
            dark,
        } => {
            // chromium's slider: an 8px bordered track inset a pixel from each end, filled with
            // the accent up to a 16px thumb whose position snaps to whole pixels
            let thumb_x = rect.x + start + (length * fraction).round();
            let track = Rect {
                x: rect.x + start + 1.0,
                y: rect.y + (rect.height - 8.0) / 2.0,
                width: (length + thumb - 2.0).max(0.0),
                height: 8.0,
            };
            let (filled, filled_border, empty, empty_border, knob) = if dark {
                let (empty, border) = EMPTY_BAR[1];
                let accent = if disabled { border } else { accent };
                (accent, accent, empty, border, accent)
            } else if disabled {
                let gray = Color::opaque(203, 203, 203);
                let border = Color::opaque(177, 177, 177);
                let empty = Color::opaque(250, 250, 250);
                (gray, border, empty, Color::opaque(210, 210, 210), gray)
            } else {
                let border = accent.mix(Color::opaque(117, 117, 117), 0.5);
                let (empty, empty_border) = EMPTY_BAR[0];
                (accent, border, empty, empty_border, accent)
            };
            let mut bar = |width: f32, (fill, border): (Color, Color)| {
                let outer = Rect { width, ..track };
                let inner = Rect {
                    x: outer.x + 1.0,
                    y: outer.y + 1.0,
                    width: (width - 2.0).max(0.0),
                    height: 6.0,
                };
                canvas.fill_shape(
                    Shape::from_rect(outer, round(4.0)),
                    &Paint::Solid(border.scale_alpha(opacity)),
                    clip,
                );
                canvas.fill_shape(
                    Shape::from_rect(inner, round(3.0)),
                    &Paint::Solid(fill.scale_alpha(opacity)),
                    clip,
                );
            };
            bar(track.width, (empty, empty_border));
            bar(
                (thumb_x + thumb / 2.0 - track.x).max(0.0),
                (filled, filled_border),
            );
            canvas.fill_shape(
                Shape::from_rect(
                    Rect {
                        x: thumb_x,
                        y: rect.y + (rect.height - thumb) / 2.0,
                        width: thumb,
                        height: thumb,
                    },
                    round(thumb / 2.0),
                ),
                &Paint::Solid(knob.scale_alpha(opacity)),
                clip,
            );
        }
        ControlPaint::Progress {
            fraction,
            accent,
            dark,
        } => {
            let edge = match dark {
                true => accent,
                false => accent.mix(Color::opaque(117, 117, 117), 0.5),
            };
            let span = fraction.map_or((0.01, 0.21), |fraction| (0.0, fraction));
            let colors = [EMPTY_BAR[usize::from(dark)], (accent, edge)];
            paint_bar(canvas, rect, span, colors, opacity, clip);
        }
        ControlPaint::Meter {
            fraction,
            color,
            dark,
        } => {
            let empty = EMPTY_BAR[usize::from(dark)];
            let colors = [empty, (color, empty.1)];
            paint_bar(canvas, rect, (0.0, fraction), colors, opacity, clip);
        }
        ControlPaint::Swatch(color) => {
            let well = Rect {
                x: rect.x + 5.0,
                y: rect.y + 6.0,
                width: (rect.width - 10.0).max(0.0),
                height: (rect.height - 12.0).max(0.0),
            };
            let edge = Paint::Solid(Color::opaque(119, 119, 119).scale_alpha(opacity));
            canvas.fill_shape(Shape::square(well), &edge, clip);
            let inner = Rect {
                x: well.x + 1.0,
                y: well.y + 1.0,
                width: (well.width - 2.0).max(0.0),
                height: (well.height - 2.0).max(0.0),
            };
            let fill = Paint::Solid(color.scale_alpha(opacity));
            canvas.fill_shape(Shape::square(inner), &fill, clip);
        }
        ControlPaint::FileButton { width, dark } => {
            let button = Rect {
                width: width.min(rect.width),
                ..rect
            };
            let outer = Shape::from_rect(button, round(3.0));
            let (face, edge) = match dark {
                true => (Color::opaque(107, 107, 107), Color::opaque(107, 107, 107)),
                false => (Color::opaque(239, 239, 239), Color::opaque(118, 118, 118)),
            };
            canvas.fill_shape(outer, &Paint::Solid(face.scale_alpha(opacity)), clip);
            let edge = edge.scale_alpha(opacity);
            let border = BoxBorder {
                widths: ResolvedEdges {
                    top: 1.0,
                    right: 1.0,
                    bottom: 1.0,
                    left: 1.0,
                },
                styles: [BorderStyle::Solid; 4],
                colors: [edge; 4],
            };
            paint_border(
                canvas,
                outer,
                outer.inset(border.widths),
                &border,
                1.0,
                clip,
            );
        }
        _ => {}
    }
}

// the fill and the edge of what a slider or a bar leaves empty, on a light page and a dark one
const EMPTY_BAR: [(Color, Color); 2] = [
    (Color::opaque(239, 239, 239), Color::opaque(178, 178, 178)),
    (Color::opaque(59, 59, 59), Color::opaque(133, 133, 133)),
];

// a progress or meter bar: a track 8px tall across the middle of its box, filled over a span
fn paint_bar(
    canvas: &mut Canvas,
    rect: Rect,
    (from, to): (f32, f32),
    [empty, filled]: [(Color, Color); 2],
    opacity: f32,
    clip: Option<Rect>,
) {
    let height = rect.height.min(8.0);
    let track = Rect {
        y: rect.y + (rect.height - height) / 2.0,
        height,
        ..rect
    };
    let mut bar = |(fill, edge): (Color, Color), clip: Option<Rect>| {
        let outer = Shape::from_rect(track, [(height / 2.0, height / 2.0); 4]);
        let inner = outer.inset(ResolvedEdges {
            top: 1.0,
            right: 1.0,
            bottom: 1.0,
            left: 1.0,
        });
        for (shape, color) in [(outer, edge), (inner, fill)] {
            canvas.fill_shape(shape, &Paint::Solid(color.scale_alpha(opacity)), clip);
        }
    };
    bar(empty, clip);
    let span = Rect {
        x: track.x + track.width * from.clamp(0.0, 1.0),
        width: track.width * (to - from).clamp(0.0, 1.0),
        ..track
    };
    if let Some(span) = intersect_clip(clip, span) {
        bar(filled, Some(span));
    }
}

// an outline traces the border box, pushed out by its offset, and takes no space
fn paint_outline(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    rect: Rect,
    opacity: f32,
    clip: Option<Rect>,
) {
    let Some(outline) = layout_box
        .outline
        .as_deref()
        .copied()
        .filter(|_| layout_box.visible)
    else {
        return;
    };
    // a focus ring lies on whole pixels, and has round corners even on a square box
    let edge = match outline.around {
        Some(_) => Shape::from_rect(canvas.snap_rect(rect), layout_box.radii),
        None => Shape::from_rect(rect, layout_box.radii),
    };
    let shape = |by: f32| match edge.outset(by) {
        square if outline.around.is_some() && square.is_square() => {
            let radius = by - outline.offset + outline.width / 2.0;
            Shape::from_rect(shape_rect(square), [(radius, radius); 4])
        }
        shape => shape,
    };
    let mut band = |offset: f32, width: f32, color: Color| {
        let border = BoxBorder {
            widths: ResolvedEdges {
                top: width,
                right: width,
                bottom: width,
                left: width,
            },
            styles: [outline.style; 4],
            colors: [color; 4],
        };
        let (outer, inner) = (shape(offset + width), shape(offset));
        paint_border(canvas, outer, inner, &border, opacity, clip);
    };
    band(outline.offset, outline.width, outline.color);
    if let Some(around) = outline.around {
        band(outline.offset + outline.width, outline.width / 2.0, around);
    }
}

// an overflow clip with rounded corners clips to the padding box's curves as well
// the rounded padding box a clipping box masks its content to, snapped as its background is
fn overflow_mask(canvas: &Canvas, layout_box: &LayoutBox, rect: Rect) -> Option<Shape> {
    let clips = layout_box.overflow_axes.iter().all(|axis| axis.clips());
    let padding_box =
        Shape::from_rect(canvas.snap_rect(rect), layout_box.radii).inset(layout_box.border.widths);
    (clips && !padding_box.is_square()).then_some(padding_box)
}

pub(crate) fn paint(document: &LayoutDocument) -> Canvas {
    paint_with_canvases(document, &[], 1.0, false)
}

// canvas elements reach paint as image layers of their own, so drawing on one repaints it
// without a new layout; with planes a video a presenter can show under the canvas leaves a
// transparent box instead, unless a backdrop filter would read through it
pub(crate) fn paint_with_canvases(
    document: &LayoutDocument,
    canvases: &[ImageLayer],
    scale: f32,
    planes: bool,
) -> Canvas {
    paint_frame(document, canvases, scale, planes, document.canvas_base)
}

// transparent windows leave the desktop visible in place of the document's canvas colour
pub(crate) fn paint_frame(
    document: &LayoutDocument,
    canvases: &[ImageLayer],
    scale: f32,
    planes: bool,
    base: Color,
) -> Canvas {
    paint_frame_with_sheet(document, canvases, scale, (planes, base), Vec::new())
}

// the same with these boxes on a sheet over the rest, as far as they can be there
pub(crate) fn paint_frame_with_sheet(
    document: &LayoutDocument,
    canvases: &[ImageLayer],
    scale: f32,
    (planes, base): (bool, Color),
    raised: Vec<Name>,
) -> Canvas {
    let _profile = crate::profile::scope("paint: whole frame");
    let images = &placed_layers(document, canvases);
    let mut canvas = Canvas::scaled(
        document.viewport.width,
        document.viewport.height,
        scale,
        base,
    );
    if planes && !document.root.has_backdrop_filter && !document.root.has_blend_subtree {
        canvas.planes = Some(Vec::new());
    }
    canvas.raise(standing::raisable(document, &raised, scale));
    paint_document(&mut canvas, document, images, None);
    if let Some(sheet) = &mut canvas.sheet {
        let mut areas = standing::areas_of(document, &raised);
        areas.extend(standing::tracks_of(&document.root, Around::NOTHING));
        repaint_areas_beneath(sheet, document, canvases, &merge_rects(areas));
    }
    canvas
}

fn placed_layers<'a>(
    document: &'a LayoutDocument,
    canvases: &[ImageLayer],
) -> std::borrow::Cow<'a, [ImageLayer]> {
    if canvases.is_empty() {
        return document.images.as_slice().into();
    }
    // a frame taken at paint, as of an animated image, comes before the one layout placed
    (canvases.iter().chain(&document.images).cloned())
        .collect::<Vec<_>>()
        .into()
}

// some rows of the picture of a document, whose text is smoothed in gray as paper needs it
pub(crate) fn paint_rows(
    document: &LayoutDocument,
    canvases: &[ImageLayer],
    scale: f32,
    rows: std::ops::Range<u32>,
    base: Color,
) -> Canvas {
    let width = (document.viewport.width.max(1.0) * scale).round().max(1.0) as u32;
    let mut canvas = Canvas::device(width, rows.end - rows.start, scale, base);
    canvas.shift.1 = rows.start as f32 / scale;
    canvas.opaque = false;
    let images = placed_layers(document, canvases);
    let clip = canvas.extent();
    paint_document(&mut canvas, document, &images, Some(clip));
    canvas
}

// the same rows of another document over them
pub(crate) fn paint_rows_over(
    canvas: &mut Canvas,
    document: &LayoutDocument,
    scale: f32,
    rows: std::ops::Range<u32>,
) {
    let over = paint_rows(document, &[], scale, rows, Color::transparent());
    let pixels = canvas.pixels.as_chunks_mut::<4>().0.iter_mut();
    for (pixel, &above) in pixels.zip(over.pixels.as_chunks::<4>().0) {
        composite_premul_pixel(pixel, above, 255 - u64::from(above[3]));
    }
}

// paints a standalone html layout subtree (such as an svg foreignObject) onto a transparent
// straight-alpha image at the requested scale
pub(crate) fn paint_subtree_image(
    layout_box: &LayoutBox,
    origin: (f32, f32),
    width: f32,
    height: f32,
    scale: f32,
) -> Image {
    let mut canvas = Canvas::scaled(
        width.max(1.0),
        height.max(1.0),
        scale.max(1e-3),
        Color::transparent(),
    );
    canvas.shift = origin;
    paint_box(&mut canvas, layout_box, &[], &[], None, Around::NOTHING);
    canvas_image(&canvas)
}

// a frame inside a page, with the picture of it that page shows
pub(crate) struct FramedPicture {
    canvas: Canvas,
    pub(crate) image: std::sync::Arc<Image>,
}

impl FramedPicture {
    pub(crate) fn paint(layout: &LayoutDocument, layers: &[ImageLayer], scale: f32) -> Self {
        let canvas = paint_frame(layout, layers, scale, false, Color::transparent());
        let image = std::sync::Arc::new(canvas_image(&canvas));
        Self { canvas, image }
    }

    // the same frame laid out anew at the same size, painted again only where it changed
    pub(crate) fn repaint(
        mut self,
        before: (&LayoutDocument, &[ImageLayer]),
        after: (&LayoutDocument, &[ImageLayer]),
    ) -> Self {
        let areas = match damage(before, after, &[]) {
            Damage::Nothing => return self,
            Damage::Areas(areas) => areas,
            Damage::Everything => return Self::paint(after.0, after.1, self.canvas.scale),
        };
        let last = self.canvas.revision.id;
        repaint_areas(&mut self.canvas, after.0, after.1, &areas);
        if self.canvas.revision.id == last {
            return self;
        }
        let Some((_, boxes)) = self.canvas.revision.changed else {
            self.image = std::sync::Arc::new(canvas_image(&self.canvas));
            return self;
        };
        let image = std::sync::Arc::make_mut(&mut self.image);
        image.levels = Default::default();
        let width = self.canvas.width() as usize;
        let shown = self.canvas.rgba_pixels().as_chunks::<4>().0;
        for [left, top, right, bottom] in boxes.iter() {
            for row in top as usize..bottom as usize {
                let row = row * width + left as usize..row * width + right as usize;
                for (pixel, &shown) in image.pixels[row.clone()].iter_mut().zip(&shown[row]) {
                    *pixel = straight_color(shown);
                }
            }
        }
        if cfg!(feature = "recheck") {
            let whole = Self::paint(after.0, after.1, self.canvas.scale);
            assert!(
                self.image.pixels == whole.image.pixels,
                "a frame painted over its last picture differs from a whole paint"
            );
        }
        self
    }
}

fn blank_image(canvas: &Canvas) -> Image {
    Image {
        width: canvas.width(),
        height: canvas.height(),
        pixels: Vec::new(),
        levels: Default::default(),
        vector: None,
    }
}

pub(crate) fn canvas_image(canvas: &Canvas) -> Image {
    let shown = canvas.rgba_pixels().as_chunks::<4>().0;
    Image {
        pixels: shown.iter().copied().map(straight_color).collect(),
        ..blank_image(canvas)
    }
}

fn straight_color([r, g, b, a]: [u8; 4]) -> Color {
    if a == 0 {
        Color::transparent()
    } else if a == 255 {
        Color::opaque(r, g, b)
    } else {
        let alpha = u32::from(a);
        let straight = |c: u8| ((u32::from(c) * 255 + alpha / 2) / alpha).min(255) as u8;
        Color::rgba(straight(r), straight(g), straight(b), a)
    }
}

#[cfg(test)]
const BASE: Color = Color::WHITE;

// what a frame has to paint again over the one before it
#[derive(Debug, PartialEq)]
pub(crate) enum Damage {
    Nothing,
    // separate rectangles, so changes far apart do not repaint what lies between them
    Areas(Vec<Rect>),
    Everything,
}

// the rectangles a frame changed; ones that touch or sit close merge where that adds little to
// both, and past a couple of dozen the pair that wastes the least area merges: a repaint culls
// what lies outside its rectangle, so another walk costs less than painting the space between two
// changes
#[derive(Default)]
struct Region {
    rects: Vec<Rect>,
}

impl Region {
    const LIMIT: usize = 24;
    // a repaint reaches a few device pixels past its rectangle, so near neighbours join
    const NEAR: f32 = 8.0;
    // as much as is painted in the time that another walk takes
    const LITTLE: f32 = 16_384.0;

    fn add_coalesced(&mut self, rect: Rect) {
        self.join(rect, |other, rect| {
            let size = |rect: Rect| rect.width * rect.height;
            let both = size(*other) + size(*rect);
            let more = size(union_rect(*other, *rect)) - both;
            Self::near(other, rect) && more <= (both * 0.25).max(Self::LITTLE)
        });
    }

    fn join(&mut self, mut rect: Rect, joins: impl Fn(&Rect, &Rect) -> bool) {
        if rect.width < 0.0 || rect.height < 0.0 {
            return;
        }
        while let Some(index) = (self.rects.iter()).position(|other| joins(other, &rect)) {
            rect = union_rect(rect, self.rects.swap_remove(index));
        }
        self.rects.push(rect);
    }

    fn compact_to(&mut self, limit: usize) {
        while self.rects.len() > limit {
            let area = |rect: Rect| rect.width * rect.height;
            let mut best = (0, 1, f32::INFINITY);
            for first in 0..self.rects.len() {
                for second in first + 1..self.rects.len() {
                    let (a, b) = (self.rects[first], self.rects[second]);
                    let waste = area(union_rect(a, b)) - area(a) - area(b);
                    if waste < best.2 {
                        best = (first, second, waste);
                    }
                }
            }
            let joined = union_rect(self.rects[best.0], self.rects.swap_remove(best.1));
            self.rects.swap_remove(best.0);
            self.add_coalesced(joined);
        }
    }

    // collects rects before final compaction so vertical columns merge before cross-column pairs
    fn add_deferred(&mut self, rect: Rect) {
        self.add_coalesced(rect);
        if self.rects.len() > Self::LIMIT * 2 {
            self.compact_to(Self::LIMIT * 2);
        }
    }

    fn compact(&mut self) {
        self.compact_to(Self::LIMIT);
    }

    // takes in whole every box that reads the pixels beneath it and that a rect comes near,
    // since the frame before shows that box where its backdrop should be; false when such a
    // box cannot be bounded
    fn cover_readers(&mut self, document: &LayoutDocument) -> bool {
        let viewport = Rect {
            x: 0.0,
            y: 0.0,
            width: document.viewport.width,
            height: document.viewport.height,
        };
        let mut found = Vec::new();
        if !readers(&document.root, Around::NOTHING, viewport, &mut found) {
            return false;
        }
        while let Some(index) = found
            .iter()
            .position(|reader| self.rects.iter().any(|rect| Self::near(rect, reader)))
        {
            // painted in two goes it would read what the first left there of itself
            let reader = found.swap_remove(index);
            self.join(reader, Self::near);
        }
        true
    }

    fn near(a: &Rect, b: &Rect) -> bool {
        a.x <= b.x + b.width + Self::NEAR
            && b.x <= a.x + a.width + Self::NEAR
            && a.y <= b.y + b.height + Self::NEAR
            && b.y <= a.y + a.height + Self::NEAR
    }

    #[cfg(test)]
    fn add(&mut self, rect: Rect) {
        self.add_coalesced(rect);
        self.compact();
    }
}

fn add_clipped(area: &mut Region, clip: Rect, rect: Rect) {
    if let Some(visible) = intersect_clip(Some(clip), rect) {
        area.add_deferred(visible);
    }
}

fn add_rect_diff(area: &mut Region, clip: Rect, old: Rect, new: Rect, pad: f32) {
    let mut emit_outside = |source: Rect, cover: Rect| {
        if source.width <= 0.0 || source.height <= 0.0 {
            return;
        }
        let Some(hit) = intersect_clip(Some(source), cover) else {
            add_clipped(area, clip, outset_rect(source, pad));
            return;
        };
        let strips = [
            Rect {
                x: source.x,
                y: source.y,
                width: source.width,
                height: hit.y - source.y,
            },
            Rect {
                x: source.x,
                y: hit.bottom(),
                width: source.width,
                height: source.bottom() - hit.bottom(),
            },
            Rect {
                x: source.x,
                y: hit.y,
                width: hit.x - source.x,
                height: hit.height,
            },
            Rect {
                x: hit.right(),
                y: hit.y,
                width: source.right() - hit.right(),
                height: hit.height,
            },
        ];
        for strip in strips {
            if strip.width > 0.0 && strip.height > 0.0 {
                add_clipped(area, clip, outset_rect(strip, pad));
            }
        }
    };
    emit_outside(old, new);
    emit_outside(new, old);
}

fn add_scrollbar_damage(area: &mut Region, clip: Rect, layout_box: &LayoutBox, offset: (f32, f32)) {
    let metrics = scrollbar_metrics(layout_box);
    if let Some(vertical) = metrics.vertical_track {
        add_clipped(
            area,
            clip,
            outset_rect(translate_rect(vertical, offset), 1.0),
        );
    }
    if let Some(horizontal) = metrics.horizontal_track {
        add_clipped(
            area,
            clip,
            outset_rect(translate_rect(horizontal, offset), 1.0),
        );
    }
    if let (Some(vertical), Some(horizontal)) = (metrics.vertical_track, metrics.horizontal_track) {
        let corner = Rect {
            x: vertical.x,
            y: horizontal.y,
            width: vertical.width,
            height: horizontal.height,
        };
        add_clipped(area, clip, outset_rect(translate_rect(corner, offset), 1.0));
    }
}

fn is_plain_square_solid_border(border: &BoxBorder) -> bool {
    let widths = [
        border.widths.top,
        border.widths.right,
        border.widths.bottom,
        border.widths.left,
    ];
    let mut drawn = (0..4).filter(|&side| widths[side] > 0.0);
    let Some(first) = drawn.next() else {
        return true;
    };
    let color = border.colors[first];
    border.styles[first] == BorderStyle::Solid
        && drawn
            .all(|side| border.styles[side] == BorderStyle::Solid && border.colors[side] == color)
}

fn border_edge_rects(rect: Rect, widths: ResolvedEdges) -> [Rect; 4] {
    let inner_h = (rect.height - widths.top - widths.bottom).max(0.0);
    [
        Rect {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: widths.top,
        },
        Rect {
            x: rect.x,
            y: rect.y + rect.height - widths.bottom,
            width: rect.width,
            height: widths.bottom,
        },
        Rect {
            x: rect.x,
            y: rect.y + widths.top,
            width: widths.left,
            height: inner_h,
        },
        Rect {
            x: rect.x + rect.width - widths.right,
            y: rect.y + widths.top,
            width: widths.right,
            height: inner_h,
        },
    ]
}

fn can_split_rect_or_text(layout_box: &LayoutBox) -> bool {
    layout_box.transform.is_none()
        && layout_box.filters.own().is_empty()
        && layout_box.filters.backdrop().is_empty()
        && layout_box.masks.is_empty()
        && layout_box.clip_path.is_none()
        && layout_box.shadows.is_empty()
        && layout_box.outline.is_none()
        && layout_box.backgrounds.is_empty()
        && layout_box.svg.is_none()
        && layout_box.control.is_none()
        && layout_box.control_value.is_none()
        && !layout_box.background_clip_text
        && layout_box.opacity == 1.0
        && layout_box.radii == SQUARE_CORNERS
        && !layout_box.overflow.clips()
        && !layout_box.is_document()
        && !matches!(
            layout_box.tag.as_str(),
            "img" | "canvas" | "video" | "frame" | "iframe"
        )
        && layout_box.caption_insets() == (0.0, 0.0)
        && layout_box.legend_gap().is_none()
        && is_plain_square_solid_border(&layout_box.border)
}

// true when every cell in a table row shares the same opaque (or empty) background and opaque
// horizontal borders across the exact same contiguous span in both frames, so moving column
// seams changes zero surface pixels
fn uniform_contiguous_cells(old: &[Rc<LayoutBox>], new: &[Rc<LayoutBox>]) -> bool {
    if old.is_empty() || old.len() != new.len() {
        return false;
    }
    let first = &old[0];
    let bg = first.background;
    if bg.alpha != 0 && bg.alpha != 255 {
        return false;
    }
    let border = &first.border;
    if border.widths.left != 0.0 || border.widths.right != 0.0 {
        return false;
    }
    let opaque_solid = |side: usize, width: f32| {
        width == 0.0
            || (border.styles[side] == BorderStyle::Solid && border.colors[side].alpha == 255)
    };
    if !opaque_solid(0, border.widths.top) || !opaque_solid(2, border.widths.bottom) {
        return false;
    }
    let row_y = first.rect.y;
    let row_h = first.rect.height;
    let pos = first.position;
    let vis = first.visual_offset;
    let z = first.z_index;
    let check_slice = |cells: &[Rc<LayoutBox>]| {
        let mut expected_x = cells[0].rect.x;
        for cell in cells {
            if !matches!(cell.tag.as_str(), "td" | "th")
                || !cell.visible
                || cell.background != bg
                || cell.border != *border
                || cell.position != pos
                || cell.visual_offset != vis
                || cell.z_index != z
                || cell.creates_stacking_context
                || cell.scroll_offset != (0.0, 0.0)
                || !can_split_rect_or_text(cell)
                || (cell.rect.y - row_y).abs() > 1e-3
                || (cell.rect.height - row_h).abs() > 1e-3
                || (cell.rect.x - expected_x).abs() > 1e-3
            {
                return false;
            }
            expected_x = cell.rect.right();
        }
        true
    };
    check_slice(old)
        && check_slice(new)
        && (old[0].rect.x - new[0].rect.x).abs() <= 1e-3
        && (old.last().unwrap().rect.right() - new.last().unwrap().rect.right()).abs() <= 1e-3
}

// compares the layout and layers a frame was painted from with the next frame's; a new frame
// of a video shown as one of planes changes nothing painted while its size holds
pub(crate) fn damage(
    before: (&LayoutDocument, &[ImageLayer]),
    after: (&LayoutDocument, &[ImageLayer]),
    planes: &[Plane],
) -> Damage {
    let _profile = crate::profile::scope("paint: damage");
    let _extents = memoize_extents();
    let ((old, old_canvases), (new, new_canvases)) = (before, after);
    let selected = |layout: &LayoutDocument| {
        let mut spans = layout.prose_selections.clone();
        spans.retain(|span| span.caret.is_none());
        spans
    };
    if old.viewport != new.viewport
        || (old.prose_selections != new.prose_selections && selected(old) != selected(new))
    {
        return Damage::Everything;
    }
    let viewport_clip = Rect {
        x: 0.0,
        y: 0.0,
        width: new.viewport.width,
        height: new.viewport.height,
    };
    let mut area = Region::default();
    if canvas_image_tiles(old, old_canvases) != canvas_image_tiles(new, new_canvases) {
        add_clipped(&mut area, viewport_clip, viewport_clip);
    }
    if !changed_area(
        &old.root,
        &new.root,
        (Around::NOTHING, Around::NOTHING),
        0,
        viewport_clip,
        false,
        &mut area,
    ) {
        return Damage::Everything;
    }
    // a layer draws over its node's box wherever it sits in the list, and a box that came,
    // went or moved is in the changed area already, so what is left is a node whose picture
    // is new, changed or gone
    let mut redrawn = changed_layers(
        old_canvases.iter().chain(&old.images),
        new_canvases.iter().chain(&new.images),
        planes,
    );
    if old.prose_selections != new.prose_selections {
        let carets = old.prose_selections.iter().chain(&new.prose_selections);
        redrawn.extend(carets.filter_map(|span| span.caret).map(|(host, _)| host));
    }
    if !redrawn.is_empty()
        && !node_area_clipped(
            &new.root,
            Around::NOTHING,
            &redrawn,
            viewport_clip,
            &mut area,
        )
    {
        return Damage::Everything;
    }
    area.compact();
    if !area.rects.is_empty() && !area.cover_readers(new) {
        return Damage::Everything;
    }
    match area.rects {
        rects if rects.is_empty() => Damage::Nothing,
        rects => Damage::Areas(rects),
    }
}

fn changed_layers<'a>(
    before: impl Iterator<Item = &'a ImageLayer> + Clone,
    after: impl Iterator<Item = &'a ImageLayer> + Clone,
    planes: &[Plane],
) -> HashSet<crate::dom::NodeId> {
    if before.clone().next().is_none() {
        return after.map(|layer| layer.node).collect();
    }
    if after.clone().next().is_none() {
        return before.map(|layer| layer.node).collect();
    }
    let key = |layer: &ImageLayer| (layer.node, layer.background);
    let identity = |layer: &'a ImageLayer| {
        (
            key(layer),
            std::sync::Arc::as_ptr(&layer.image),
            layer.captions.as_deref(),
        )
    };
    if before.clone().map(identity).eq(after.clone().map(identity)) {
        return HashSet::default();
    }

    // paint takes the first match, so an animation frame hides the image placed by layout
    let mut previous = HashMap::with_capacity_and_hasher(before.size_hint().0, Default::default());
    for layer in before {
        previous.entry(key(layer)).or_insert(layer);
    }
    let shown: HashSet<_> = planes
        .iter()
        .map(|plane| (plane.node, plane.size))
        .collect();
    let mut seen = HashSet::with_capacity_and_hasher(after.size_hint().0, Default::default());
    let mut redrawn = HashSet::default();
    for layer in after {
        if !seen.insert(key(layer)) {
            continue;
        }
        let size = (layer.image.width, layer.image.height);
        if previous.remove(&key(layer)).is_none_or(|old| {
            old.captions != layer.captions
                || (!std::sync::Arc::ptr_eq(&old.image, &layer.image)
                    && (layer.background.is_some() || !shown.contains(&(layer.node, size))))
        }) {
            redrawn.insert(layer.node);
        }
    }
    redrawn.extend(previous.keys().map(|&(node, _)| node));
    redrawn
}

// the boxes on screen that draw from the pixels beneath them, through a backdrop filter or a
// blend mode; false when one cannot be bounded, under a transform or a filter
fn readers(
    layout_box: &LayoutBox,
    ancestor_offset: Around,
    viewport: Rect,
    found: &mut Vec<Rect>,
) -> bool {
    if !layout_box.has_backdrop_filter && !layout_box.has_blend_subtree {
        return true;
    }
    if layout_box.transform.is_some()
        || layout_box.preserve_3d
        || !layout_box.filters.own().is_empty()
    {
        return false;
    }
    if layout_box.mix_blend_mode != BlendMode::Normal {
        let Some(ink) = ink(layout_box, ancestor_offset) else {
            return false;
        };
        found.extend(intersect_clip(Some(viewport), ink));
    }
    if !layout_box.filters.backdrop().is_empty() {
        let rect = visual_rect_for(layout_box, ancestor_offset);
        found.extend(intersect_clip(Some(viewport), rect));
    }
    let offset = visual_offset_for(layout_box, ancestor_offset);
    let inside = layout_box.inside(offset);
    (layout_box.children.iter()).all(|child| readers(child, inside, viewport, found))
}

// whether two places on the screen are one but for the float error of the offsets that add up to
// them, and take the same pixels
fn in_place(was: Rect, now: Rect) -> bool {
    let scale = crate::font::device_scale();
    let same = |was: f32, now: f32| {
        let (was, now) = (was * scale, now * scale);
        was == now
            || (was - now).abs() < 1.0 / 128.0
                && layout_units(was).round() == layout_units(now).round()
    };
    same(was.x, now.x)
        && same(was.y, now.y)
        && same(was.right(), now.right())
        && same(was.bottom(), now.bottom())
}

fn run_in_place(was: (&TextRun, Around), now: (&TextRun, Around)) -> bool {
    let corner = |(run, around): (&TextRun, Around)| Rect {
        x: run.x + around.0,
        y: run.y + around.1,
        width: 0.0,
        height: 0.0,
    };
    was.0.draws_like(now.0) && in_place(corner(was), corner(now))
}

// false when a change cannot be bounded: under a transform, or on the boxes that give the
// canvas its background. a box that is somewhere else in the page has not changed when the page
// is scrolled by as much
fn changed_area(
    old: &LayoutBox,
    new: &LayoutBox,
    offsets: (Around, Around),
    depth: usize,
    clip: Rect,
    skip_own_surface: bool,
    area: &mut Region,
) -> bool {
    if std::ptr::eq(old, new) && offsets.0 == offsets.1 {
        return true;
    }
    let same_len = old.children.len() == new.children.len();
    let diff = if same_len {
        old.paint_diff(new)
    } else {
        PaintDiff::Visual
    };
    let own = (
        visual_offset_for(old, offsets.0),
        visual_offset_for(new, offsets.1),
    );
    let inner = (old.inside(own.0), new.inside(own.1));
    let (old_rect, new_rect) = (
        translate_rect(old.rect, own.0),
        translate_rect(new.rect, own.1),
    );
    let stands = in_place(old_rect, new_rect);
    let text_stands = old.text.len() == new.text.len()
        && (old.text.iter().zip(&new.text))
            .all(|(old, new)| run_in_place((old, inner.0), (new, inner.1)));
    let children = |clip: Rect, skip_cells: bool, area: &mut Region| {
        old.children
            .iter()
            .zip(&new.children)
            .all(|(old, new)| changed_area(old, new, inner, depth + 1, clip, skip_cells, area))
    };
    let clips = || {
        (
            translate_rect(overflow_clip_rect(old), own.0),
            translate_rect(overflow_clip_rect(new), own.1),
        )
    };
    // what is in a box that cuts it off shows nowhere else
    let child_clip = || match bounds_children(old) && bounds_children(new) {
        true => {
            let (was, now) = clips();
            intersect_clip(Some(clip), union_rect(was, now))
        }
        false => Some(clip),
    };
    let same_clip = || {
        let (was, now) = clips();
        in_place(was, now)
    };
    match diff {
        PaintDiff::Same | PaintDiff::RectOrTextOnly if stands && text_stands => {
            if old.transform.is_none() && old.filters.own().is_empty() {
                let Some(child_clip) = child_clip() else {
                    return true;
                };
                let skip_cells = old.tag == "tr"
                    && inner.0 == inner.1
                    && uniform_contiguous_cells(&old.children, &new.children);
                return children(child_clip, skip_cells, area);
            }
            // where its parts come out is not where they are laid out
            let everywhere = Rect {
                x: -1.0e9,
                y: -1.0e9,
                width: 2.0e9,
                height: 2.0e9,
            };
            let mut changed = Region::default();
            if children(everywhere, false, &mut changed) && changed.rects.is_empty() {
                return true;
            }
        }
        PaintDiff::ScrollContentOnly
            if old.transform.is_none()
                && old.filters.own().is_empty()
                && stands
                && text_stands
                && same_clip()
                && (user_scroll_span(old) != ScrollSpan::default())
                    == (user_scroll_span(new) != ScrollSpan::default()) =>
        {
            add_scrollbar_damage(area, clip, old, own.0);
            add_scrollbar_damage(area, clip, new, own.1);
            return child_clip().is_none_or(|clip| children(clip, false, area));
        }
        // a solid canvas background stays the same when only the root box grows
        PaintDiff::Same | PaintDiff::RectOrTextOnly if can_split_rect_or_text(old) => {
            if old.visible && !stands && !skip_own_surface {
                if old.background.alpha > 0 {
                    add_rect_diff(area, clip, old_rect, new_rect, 1.0);
                }
                if !old.border.is_none() {
                    let old_edges = border_edge_rects(old_rect, old.border.widths);
                    let new_edges = border_edge_rects(new_rect, new.border.widths);
                    for (old_edge, new_edge) in old_edges.into_iter().zip(new_edges) {
                        if old_edge != new_edge {
                            add_rect_diff(area, clip, old_edge, new_edge, 1.0);
                        }
                    }
                }
            }
            if old.visible && !text_stands {
                let (was, now) = ((inner.0.0, inner.0.1), (inner.1.0, inner.1.1));
                let one_by_one = old.text.len() == new.text.len();
                let stood = |at: usize| {
                    one_by_one && run_in_place((&old.text[at], inner.0), (&new.text[at], inner.1))
                };
                for (at, run) in old.text.iter().enumerate().filter(|(at, _)| !stood(*at)) {
                    add_clipped(area, clip, text_run_ink(run, was));
                    if one_by_one {
                        add_clipped(area, clip, text_run_ink(&new.text[at], now));
                    }
                }
                if !one_by_one {
                    for run in &new.text {
                        add_clipped(area, clip, text_run_ink(run, now));
                    }
                }
            }
            return children(clip, false, area);
        }
        _ => {}
    }
    if depth <= 2 && matches!(new.tag.as_str(), "html" | "body") {
        return false;
    }
    let (Some(old_ink), Some(new_ink)) = (ink(old, offsets.0), ink(new, offsets.1)) else {
        return false;
    };
    add_clipped(area, clip, old_ink);
    add_clipped(area, clip, new_ink);
    true
}

#[cfg(test)]
fn node_area(
    layout_box: &LayoutBox,
    ancestor_offset: Around,
    nodes: &[crate::dom::NodeId],
    area: &mut Region,
) -> bool {
    let huge = Rect {
        x: -1.0e9,
        y: -1.0e9,
        width: 2.0e9,
        height: 2.0e9,
    };
    let nodes = nodes.iter().copied().collect();
    let ok = node_area_clipped(layout_box, ancestor_offset, &nodes, huge, area);
    area.compact();
    ok
}

fn node_area_clipped(
    layout_box: &LayoutBox,
    ancestor_offset: Around,
    nodes: &HashSet<crate::dom::NodeId>,
    clip: Rect,
    area: &mut Region,
) -> bool {
    if nodes.is_empty() {
        return true;
    }
    // a video on screen asks again for each of its frames, and most of a long page is out of
    // sight then
    if !layout_box.children.is_empty()
        && let (bounds, true) = placed_extent(layout_box, ancestor_offset)
        && (bounds.right() < clip.x
            || bounds.bottom() < clip.y
            || bounds.x > clip.right()
            || bounds.y > clip.bottom())
    {
        return true;
    }
    let matched = nodes.contains(&layout_box.node);
    if matched {
        let Some(box_ink) = ink(layout_box, ancestor_offset) else {
            return false;
        };
        if let Some(visible) = intersect_clip(Some(clip), box_ink) {
            area.add_deferred(visible);
        } else if (box_ink.width == 0.0 || box_ink.height == 0.0)
            && box_ink.width >= 0.0
            && box_ink.height >= 0.0
        {
            let left = box_ink.x.max(clip.x);
            let top = box_ink.y.max(clip.y);
            let right = box_ink.right().min(clip.right());
            let bottom = box_ink.bottom().min(clip.bottom());
            if right >= left && bottom >= top {
                area.add_deferred(Rect {
                    x: left,
                    y: top,
                    width: right - left,
                    height: bottom - top,
                });
            }
        }
    }
    if layout_box.children.is_empty() {
        return !(matched && layout_box.transform.is_some());
    }
    if layout_box.transform.is_some() {
        // a transformed layer's ink is out of reach, so a redrawn image under it repaints all
        return !(matched
            || layout_box
                .children
                .iter()
                .any(|child| has_node(child, nodes)));
    }
    let offset = visual_offset_for(layout_box, ancestor_offset);
    let child_clip = if bounds_children(layout_box) {
        let Some(next) = intersect_clip(
            Some(clip),
            translate_rect(overflow_clip_rect(layout_box), offset),
        ) else {
            return true;
        };
        next
    } else {
        clip
    };
    let inside = layout_box.inside(offset);
    layout_box
        .children
        .iter()
        .all(|child| node_area_clipped(child, inside, nodes, child_clip, area))
}

fn has_node(layout_box: &LayoutBox, nodes: &HashSet<crate::dom::NodeId>) -> bool {
    nodes.contains(&layout_box.node)
        || layout_box
            .children
            .iter()
            .any(|child| has_node(child, nodes))
}

// everything a box and its subtree can paint where it lands, none when a transform turns it
// away
pub(crate) fn ink(layout_box: &LayoutBox, ancestor_offset: Around) -> Option<Rect> {
    let (bounds, finite) = placed_extent(layout_box, ancestor_offset);
    finite.then_some(bounds)
}

// whether nothing in a box shows outside of it. one that is placed against something around it can
fn bounds_children(layout_box: &LayoutBox) -> bool {
    layout_box.is_document() || layout_box.overflow.clips() && !layout_box.holds_escaping()
}

// adds an area to few others, which are cheaper to paint than the one around them all: one
// that lies in another goes, and past the most the two that are nearest become one
fn gather(areas: &mut Vec<Rect>, first: usize, area: Rect) {
    const MOST: usize = 12;
    if (areas[first..].iter()).any(|known| contains_rect(*known, area)) {
        return;
    }
    areas.push(area);
    if areas.len() <= first + MOST {
        return;
    }
    let size = |rect: Rect| rect.width * rect.height;
    let mut nearest = (f32::INFINITY, first, first + 1);
    for one in first..areas.len() {
        for other in one + 1..areas.len() {
            let (a, b) = (areas[one], areas[other]);
            let waste = size(union_rect(a, b)) - size(a) - size(b);
            if waste < nearest.0 {
                nearest = (waste, one, other);
            }
        }
    }
    let other = areas.swap_remove(nearest.2);
    areas[nearest.1] = union_rect(areas[nearest.1], other);
}

fn is_replaced(layout_box: &LayoutBox) -> bool {
    matches!(
        layout_box.tag.as_str(),
        "img" | "canvas" | "video" | "frame" | "iframe" | "embed" | "object"
    )
}

fn shows_anything(layout_box: &LayoutBox) -> bool {
    layout_box.opacity > 0.0
        && (crate::layout::has_own_surface(layout_box)
            || layout_box.visible && is_replaced(layout_box)
            || (layout_box.children.iter()).any(|child| shows_anything(child)))
}

// where a subtree draws anything within a clip, which for a box that only holds others is less
// than where it reaches. false when a transform turns it away
fn draws_in(layout_box: &LayoutBox, around: Around, clip: Rect, found: &mut Vec<Rect>) -> bool {
    fn look(
        layout_box: &LayoutBox,
        around: Around,
        mut clip: Rect,
        (found, first): (&mut Vec<Rect>, usize),
    ) -> bool {
        if layout_box.opacity <= 0.0 {
            return true;
        }
        let Some(reach) = ink(layout_box, around) else {
            return !shows_anything(layout_box);
        };
        let seen = intersect_clip(Some(clip), reach);
        // a positioned box in it can reach out of what clips the rest
        if seen.is_none() && !layout_box.has_stacking_descendant {
            return true;
        }
        let offset = visual_offset_for(layout_box, around);
        let holds_all = layout_box.transform.is_some() || !layout_box.filters.own().is_empty();
        let as_one = holds_all
            || layout_box.shows_another()
            || user_scroll_span(layout_box) != ScrollSpan::default();
        if as_one {
            if let Some(seen) = seen
                && shows_anything(layout_box)
            {
                gather(found, first, seen);
            }
            if holds_all || !layout_box.has_stacking_descendant {
                return true;
            }
        } else if crate::layout::has_own_surface(layout_box)
            || layout_box.visible && is_replaced(layout_box)
        {
            let mut own = own_reach(layout_box, translate_rect(layout_box.rect, offset));
            let inside = layout_box.inside(offset);
            for run in &layout_box.text {
                expand_bounds(&mut own, text_run_ink(run, (inside.0, inside.1)));
            }
            let own = Rect {
                x: own[0],
                y: own[1],
                width: own[2] - own[0],
                height: own[3] - own[1],
            };
            if let Some(own) = intersect_clip(Some(clip), own) {
                gather(found, first, own);
            }
        }
        if bounds_children(layout_box) {
            let inner = translate_rect(overflow_clip_rect(layout_box), offset);
            let Some(inner) = intersect_clip(Some(clip), inner) else {
                return true;
            };
            clip = inner;
        }
        let inside = layout_box.inside(offset);
        (layout_box.children.iter()).all(|child| look(child, inside, clip, (found, first)))
    }
    let first = found.len();
    look(layout_box, around, clip, (found, first))
}

// paints area again over the frame before, which already shows the rest; a clip rounds its
// edges and keeps slivers a pixel wide, so the paint reaches a margin past the area and the
// margin's earlier pixels go back afterwards, one pixel wider since the margin's own edges
// can round outward
const REPAINT_MARGIN: u32 = 2;

fn prepare_repaint_region(
    canvas: &Canvas,
    area: Rect,
) -> Option<(DeviceBounds, Rect, DeviceBounds)> {
    let kept = DeviceBounds::of(canvas, area, None)?;
    let scale = canvas.scale;
    let painted = Rect {
        x: (kept.left as f32 - REPAINT_MARGIN as f32) / scale,
        y: (kept.top as f32 - REPAINT_MARGIN as f32) / scale,
        width: (kept.right - kept.left + 2 * REPAINT_MARGIN) as f32 / scale,
        height: (kept.bottom - kept.top + 2 * REPAINT_MARGIN) as f32 / scale,
    };
    let reach = DeviceBounds {
        left: kept.left.saturating_sub(REPAINT_MARGIN + 1),
        top: kept.top.saturating_sub(REPAINT_MARGIN + 1),
        right: (kept.right + REPAINT_MARGIN + 1).min(canvas.width),
        bottom: (kept.bottom + REPAINT_MARGIN + 1).min(canvas.height),
    };
    Some((kept, painted, reach))
}

// saves only the margin border outside kept, leaving the interior untouched
fn save_region_margin(canvas: &Canvas, kept: DeviceBounds, reach: DeviceBounds) -> Vec<u8> {
    let stride = canvas.bytes_per_row();
    let row_bytes = (reach.right - reach.left) as usize * 4;
    let left_bytes = (kept.left - reach.left) as usize * 4;
    let right_bytes = (reach.right - kept.right) as usize * 4;
    let top_rows = (kept.top - reach.top) as usize;
    let mid_rows = (kept.bottom - kept.top) as usize;
    let bot_rows = (reach.bottom - kept.bottom) as usize;
    let mut saved = Vec::with_capacity(
        (top_rows + bot_rows) * row_bytes + mid_rows * (left_bytes + right_bytes),
    );
    let left_off = reach.left as usize * 4;
    let right_off = kept.right as usize * 4;
    for row in reach.top as usize..kept.top as usize {
        let start = row * stride + left_off;
        saved.extend_from_slice(&canvas.pixels[start..start + row_bytes]);
    }
    if left_bytes > 0 && right_bytes > 0 {
        for row in kept.top as usize..kept.bottom as usize {
            let row_start = row * stride;
            saved.extend_from_slice(
                &canvas.pixels[row_start + left_off..row_start + left_off + left_bytes],
            );
            saved.extend_from_slice(
                &canvas.pixels[row_start + right_off..row_start + right_off + right_bytes],
            );
        }
    } else if left_bytes > 0 {
        for row in kept.top as usize..kept.bottom as usize {
            let start = row * stride + left_off;
            saved.extend_from_slice(&canvas.pixels[start..start + left_bytes]);
        }
    } else if right_bytes > 0 {
        for row in kept.top as usize..kept.bottom as usize {
            let start = row * stride + right_off;
            saved.extend_from_slice(&canvas.pixels[start..start + right_bytes]);
        }
    }
    for row in kept.bottom as usize..reach.bottom as usize {
        let start = row * stride + left_off;
        saved.extend_from_slice(&canvas.pixels[start..start + row_bytes]);
    }
    saved
}

fn clear_clip_area(canvas: &mut Canvas, clip: Rect) {
    let base = canvas.background;
    if base.alpha > 0 {
        canvas.fill_rect(clip.x, clip.y, clip.width, clip.height, base);
    } else if let Some(bounds) = DeviceBounds::of(canvas, clip, None) {
        let stride = canvas.bytes_per_row();
        let columns = bounds.left as usize * 4..bounds.right as usize * 4;
        for row in bounds.top..bounds.bottom {
            let start = row as usize * stride;
            canvas.pixels[start + columns.start..start + columns.end].fill(0);
        }
    }
}

// the same but for device pixels that something opaque covers whole before they show
fn clear_around(canvas: &mut Canvas, clip: Rect, covered: Option<DeviceBounds>) {
    let base = canvas.background;
    let Some(covered) = covered.filter(|_| base.alpha > 0) else {
        return clear_clip_area(canvas, clip);
    };
    let (width, height) = (canvas.width, canvas.height);
    for within in [
        [0, width, 0, covered.top],
        [0, width, covered.bottom, height],
        [0, covered.left, covered.top, covered.bottom],
        [covered.right, width, covered.top, covered.bottom],
    ] {
        canvas.fill_snapped(clip.x, clip.y, clip.width, clip.height, base, within);
    }
}

fn restore_region_margin(
    canvas: &mut Canvas,
    kept: DeviceBounds,
    reach: DeviceBounds,
    saved: &[u8],
) {
    let stride = canvas.bytes_per_row();
    let row_bytes = (reach.right - reach.left) as usize * 4;
    let left_bytes = (kept.left - reach.left) as usize * 4;
    let right_bytes = (reach.right - kept.right) as usize * 4;
    let left_off = reach.left as usize * 4;
    let right_off = kept.right as usize * 4;
    let mut cursor = 0;
    for row in reach.top as usize..kept.top as usize {
        let start = row * stride + left_off;
        canvas.pixels[start..start + row_bytes].copy_from_slice(&saved[cursor..cursor + row_bytes]);
        cursor += row_bytes;
    }
    for row in kept.top as usize..kept.bottom as usize {
        let row_start = row * stride;
        canvas.pixels[row_start + left_off..row_start + left_off + left_bytes]
            .copy_from_slice(&saved[cursor..cursor + left_bytes]);
        cursor += left_bytes;
        canvas.pixels[row_start + right_off..row_start + right_off + right_bytes]
            .copy_from_slice(&saved[cursor..cursor + right_bytes]);
        cursor += right_bytes;
    }
    for row in kept.bottom as usize..reach.bottom as usize {
        let start = row * stride + left_off;
        canvas.pixels[start..start + row_bytes].copy_from_slice(&saved[cursor..cursor + row_bytes]);
        cursor += row_bytes;
    }
}

#[cfg(test)]
fn repaint(canvas: &mut Canvas, document: &LayoutDocument, canvases: &[ImageLayer], area: Rect) {
    let layers = canvases
        .iter()
        .chain(&document.images)
        .cloned()
        .collect::<Vec<_>>();
    repaint_with_layers(canvas, document, canvases, &layers, area);
}

fn repaint_with_layers(
    canvas: &mut Canvas,
    document: &LayoutDocument,
    canvases: &[ImageLayer],
    layers: &[ImageLayer],
    area: Rect,
) {
    let _profile = crate::profile::scope("paint: repaint");
    let Some((kept, painted, reach)) = prepare_repaint_region(canvas, area) else {
        return;
    };
    let scale = canvas.scale;
    let saved = save_region_margin(canvas, kept, reach);
    let kept_box = [kept.left, kept.top, kept.right, kept.bottom];
    let before = canvas.planes.clone();
    if let Some(planes) = &mut canvas.planes {
        planes.retain(|plane| !overlaps(plane.bounds, kept_box));
    }
    let base = canvas.background;
    paint_document_inner(canvas, document, layers, Some(painted), true);
    restore_region_margin(canvas, kept, reach, &saved);
    if let Some(before) = before {
        match settled_planes(&before, canvas.planes.take().unwrap_or_default(), kept_box) {
            Some(planes) => canvas.planes = Some(planes),
            None => {
                *canvas = paint_frame(document, canvases, scale, true, base);
                return;
            }
        }
    }
    canvas.revision = Revision {
        id: next_revision(),
        changed: Some((canvas.revision.id, kept_box.into())),
        moved: None,
    };
}

// brings a canvas that shows the frame before the one numbered `front` up to the frame after
// it: the areas that changed from it to `front` paint again along with the areas changing now,
// and the result is numbered as a change to `front`
pub(crate) fn repaint_behind(
    canvas: &mut Canvas,
    document: &LayoutDocument,
    canvases: &[ImageLayer],
    (behind, areas): (&[Rect], &[Rect]),
    front: u64,
) {
    let mut region = Region::default();
    for &area in behind.iter().chain(areas) {
        region.add_deferred(area);
    }
    region.compact();
    if !region.cover_readers(document) {
        region.rects = vec![Rect {
            x: 0.0,
            y: 0.0,
            width: document.viewport.width,
            height: document.viewport.height,
        }];
    }
    let shown = canvas.revision.id;
    repaint_areas(canvas, document, canvases, &region.rects);
    if let Some((base, _)) = &mut canvas.revision.changed
        && *base == shown
    {
        *base = front;
    }
}

// repaints each area and numbers the result as one change to what the canvas showed, so a
// presenter holding that uploads the repainted boxes and nothing between them
pub(crate) fn repaint_areas(
    canvas: &mut Canvas,
    document: &LayoutDocument,
    canvases: &[ImageLayer],
    areas: &[Rect],
) {
    repaint_both(canvas, document, canvases, [(None, areas), (None, areas)]);
}

// moves pixels of a canvas and of the sheet over it and paints areas of each again. the canvas
// then counts as another picture than the one that was shown, even if only its sheet is
fn repaint_both(
    canvas: &mut Canvas,
    document: &LayoutDocument,
    canvases: &[ImageLayer],
    [(moved, areas), (sheet_moved, sheet_areas)]: [(Option<Moved>, &[Rect]); 2],
) {
    let shown = canvas.revision.id;
    let sheet = canvas.sheet.take();
    repaint_moved(canvas, moved, document, canvases, areas);
    canvas.sheet = sheet;
    let Some(sheet) = &mut canvas.sheet else {
        return;
    };
    let last = sheet.revision.id;
    repaint_moved(sheet, sheet_moved, document, canvases, sheet_areas);
    if sheet.revision.id != last && canvas.revision.id == shown {
        canvas.revision = Revision {
            id: next_revision(),
            changed: Some((shown, Boxes::default())),
            moved: None,
        };
    }
}

fn repaint_moved(
    canvas: &mut Canvas,
    moved: Option<Moved>,
    document: &LayoutDocument,
    canvases: &[ImageLayer],
    areas: &[Rect],
) {
    let shown = canvas.revision.id;
    if let Some(moved) = moved {
        let stride = canvas.bytes_per_row();
        canvas.pixels.apply(moved, stride);
    }
    repaint_areas_beneath(canvas, document, canvases, areas);
    let repainted = match canvas.revision {
        Revision { id, .. } if id == shown => Boxes::default(),
        // the repaint fell back to painting everything
        Revision { changed: None, .. } => return,
        Revision {
            changed: Some((_, repainted)),
            ..
        } => repainted,
    };
    if moved.is_some() {
        canvas.revision = Revision {
            id: next_revision(),
            changed: Some((shown, repainted)),
            moved,
        };
    }
}

fn repaint_areas_beneath(
    canvas: &mut Canvas,
    document: &LayoutDocument,
    canvases: &[ImageLayer],
    areas: &[Rect],
) {
    let shown = canvas.revision.id;
    let mut boxes = Boxes::default();
    let _extents = memoize_extents();
    let layers = canvases
        .iter()
        .chain(&document.images)
        .cloned()
        .collect::<Vec<_>>();
    // when multiple damage areas have mutually disjoint margin bands and no video planes,
    // walk the layout tree once while culling each subtree against the individual rects
    if areas.len() > 1 && areas.len() <= Region::LIMIT && canvas.planes.is_none() {
        let regions: Vec<(DeviceBounds, Rect, DeviceBounds)> = areas
            .iter()
            .filter_map(|&area| prepare_repaint_region(canvas, area))
            .collect();
        if regions.is_empty() {
            return;
        }
        let disjoint = regions.len() > 1
            && regions.iter().enumerate().all(|(index, (_, _, first))| {
                regions[index + 1..].iter().all(|(_, _, second)| {
                    first.right <= second.left
                        || second.right <= first.left
                        || first.bottom <= second.top
                        || second.bottom <= first.top
                })
            });
        if disjoint {
            let _profile = crate::profile::scope("paint: repaint");
            let saved: Vec<Vec<u8>> = regions
                .iter()
                .map(|&(kept, _, reach)| save_region_margin(canvas, kept, reach))
                .collect();
            let mut painted_rects = ClipList::default();
            for &(kept, painted, _) in &regions {
                painted_rects.push(painted);
                boxes.push([kept.left, kept.top, kept.right, kept.bottom]);
            }
            paint_document_multi(canvas, document, &layers, painted_rects.as_slice(), true);
            for (&(kept, _, reach), before) in regions.iter().zip(&saved) {
                restore_region_margin(canvas, kept, reach, before);
            }
            if boxes.count > 0 {
                canvas.revision = Revision {
                    id: next_revision(),
                    changed: Some((shown, boxes)),
                    moved: None,
                };
            }
            return;
        }
    }
    for &area in areas {
        let last = canvas.revision.id;
        repaint_with_layers(canvas, document, canvases, &layers, area);
        match canvas.revision.changed {
            _ if canvas.revision.id == last => {}
            Some((_, repainted)) => repainted.iter().for_each(|next| boxes.push(next)),
            // the repaint fell back to painting everything
            None => return,
        }
    }
    if boxes.count > 0 {
        canvas.revision = Revision {
            id: next_revision(),
            changed: Some((shown, boxes)),
            moved: None,
        };
    }
}

// a frame laid out from the last one by moving one scroller's content a whole number of device
// pixels: the pixels already there move with it, and only what scrolls into view, the bars and
// whatever stays put over the scrollport paint again
pub(crate) struct ScrollRepaint {
    moved: DeviceBounds,
    shift: (i32, i32),
    // whether what scrolls is in a box on the sheet over the page
    moves_sheet: bool,
    repairs: Vec<Rect>,
    raised: Vec<Raised>,
    sheet: Vec<Rect>,
}

impl ScrollRepaint {
    // has the boxes on the sheet follow from another layout than the one the plan is for
    pub(crate) fn follow(
        &mut self,
        scale: f32,
        (before, after): (&LayoutDocument, &LayoutDocument),
    ) {
        if let Some((raised, areas)) = standing::stay_raised(&self.raised, scale, (before, after)) {
            self.raised = raised;
            self.repairs.extend(&areas);
            self.sheet.extend(areas);
        }
    }
}

// a box that does not go along with what scrolls, or is on the sheet: where it was drawn and is
struct Stood {
    name: Name,
    stays: bool,
    still: bool,
    was: Vec<Rect>,
    now: Vec<Rect>,
}

// none when moving pixels could show anything a full paint would not: a backdrop that is not
// one flat colour, or transforms, filters, masks and planes on the way. the layouts must be
// one and the same but for where a scroller is
// with sheets, what stands still is taken off the picture that moves
pub(crate) fn scroll_repaint(
    canvas: &Canvas,
    before: &LayoutDocument,
    after: &LayoutDocument,
    sheets: bool,
) -> Option<ScrollRepaint> {
    fn scrolled(
        before: &LayoutBox,
        after: &LayoutBox,
        path: &mut Vec<usize>,
        found: &mut Vec<Vec<usize>>,
    ) {
        if before.scroll_offset != after.scroll_offset {
            found.push(path.clone());
        }
        for (index, (before, after)) in before.children.iter().zip(&after.children).enumerate() {
            if Rc::ptr_eq(before, after) {
                continue;
            }
            path.push(index);
            scrolled(before, after, path, found);
            path.pop();
        }
    }
    // a positioned box may stay put or go another way, and a box may show something else once it
    // moves
    fn settle(
        (old, new): (&LayoutBox, &LayoutBox),
        offsets: (Around, Around),
        (canvas, viewport, delta): (&Canvas, Rect, (f32, f32)),
        stood: &mut Vec<Stood>,
    ) -> bool {
        if std::ptr::eq(old, new)
            && !new.stands_in_viewport()
            && !new.holds_standing()
            && !new.shows_another_moved()
            && !(new.has_sticky && canvas.sheet.is_some())
        {
            return true;
        }
        let positioned = matches!(
            new.position,
            Position::Sticky | Position::Absolute | Position::Fixed
        );
        let (was, now) = (
            visual_rect_for(old, offsets.0),
            visual_rect_for(new, offsets.1),
        );
        let near = |a: f32, b: f32| (a - b).abs() < 1.0e-2;
        let goes_along = near(now.x, was.x - delta.0) && near(now.y, was.y - delta.1);
        let stays = new.shows_another() || positioned && !goes_along;
        if stays || positioned && canvas.leaves_out(new) {
            let mut box_stood = Stood {
                name: Name::of(new),
                stays,
                still: near(now.x, was.x) && near(now.y, was.y),
                was: Vec::new(),
                now: Vec::new(),
            };
            let drawn = draws_in(old, offsets.0, viewport, &mut box_stood.was)
                && draws_in(new, offsets.1, viewport, &mut box_stood.now);
            stood.push(box_stood);
            return drawn;
        }
        let inner = (
            old.inside(visual_offset_for(old, offsets.0)),
            new.inside(visual_offset_for(new, offsets.1)),
        );
        old.children
            .iter()
            .zip(&new.children)
            .all(|(old, new)| settle((old, new), inner, (canvas, viewport, delta), stood))
    }
    if !canvas.planes().is_empty() {
        return None;
    }
    let mut found = Vec::new();
    scrolled(&before.root, &after.root, &mut Vec::new(), &mut found);
    let [path] = found.as_slice() else {
        return None;
    };
    let mut chain = vec![(&after.root, Around::NOTHING)];
    let mut old = &before.root;
    for &index in path {
        let (parent, ancestor_offset) = *chain.last()?;
        chain.push((
            &parent.children[index],
            parent.inside(visual_offset_for(parent, ancestor_offset)),
        ));
        old = &old.children[index];
    }
    let (scroller, scroller_offset) = *chain.last()?;
    // a box on the sheet moves there, where nothing but clear pixels is behind it
    let on_sheet = chain
        .iter()
        .position(|(layout_box, _)| canvas.leaves_out(layout_box));
    let same_canvas = &chain[on_sheet.unwrap_or(0)..];
    let delta = (
        scroller.scroll_offset.0 - old.scroll_offset.0,
        scroller.scroll_offset.1 - old.scroll_offset.1,
    );
    let scale = canvas.scale;
    // far down a page an f32 offset at a fractional scale is a few thousandths off
    let whole = |value: f32| {
        let device = value * scale;
        ((device - device.round()).abs() < 1.0e-2).then_some(device.round() as i32)
    };
    let shift = (whole(delta.0)?, whole(delta.1)?);
    let viewport = Rect {
        x: 0.0,
        y: 0.0,
        width: after.viewport.width,
        height: after.viewport.height,
    };
    // what cuts the boxes in flow, the absolute and the fixed ones as the chain goes down, which
    // is the same as they are painted in
    let (mut flow, mut absolute, mut fixed) = (Some(viewport), Some(viewport), Some(viewport));
    let _extents = memoize_extents();
    for &(layout_box, ancestor_offset) in &chain {
        // what is beneath a see-through scroller stays where it is
        if layout_box.transform.is_some()
            || layout_box.opacity < 1.0
            || layout_box.mix_blend_mode != BlendMode::Normal
            || !layout_box.filters.own().is_empty()
            || !layout_box.masks.is_empty()
            || layout_box.clip_path.is_some()
        {
            return None;
        }
        flow = match layout_box.position {
            Position::Fixed => fixed,
            Position::Absolute => absolute,
            _ => flow,
        };
        if layout_box.overflow.clips() || layout_box.is_document() {
            let offset = visual_offset_for(layout_box, ancestor_offset);
            let own = translate_rect(overflow_clip_rect(layout_box), offset);
            flow = flow.and_then(|clip| intersect_clip(Some(clip), own));
        }
        if layout_box.anchoring.contains_absolute() || layout_box.is_document() {
            absolute = flow;
        }
        if layout_box.creates_stacking_context || layout_box.is_document() {
            fixed = flow;
        }
    }
    let clip = flow?;
    // the backdrop the content scrolls over must be one colour wherever the clip reaches
    let mut flat = false;
    for &(layout_box, ancestor_offset) in same_canvas.iter().rev() {
        if !layout_box.backgrounds.is_empty()
            || layout_box.shadows.iter().any(|shadow| shadow.inset)
            || (!layout_box.text.is_empty() && !std::ptr::eq(layout_box, scroller))
            || layout_box.control.is_some()
            || layout_box.control_value.is_some()
            || layout_box.svg.is_some()
            || layout_box
                .outline
                .as_deref()
                .is_some_and(|outline| outline.offset < 0.0)
        {
            return None;
        }
        if !layout_box.is_document() {
            let rect = visual_rect_for(layout_box, ancestor_offset);
            let border = layout_box.border.widths;
            let padding = Rect {
                x: rect.x + border.left,
                y: rect.y + border.top,
                width: rect.width - border.left - border.right,
                height: rect.height - border.top - border.bottom,
            };
            if !contains_rect(padding, clip) {
                return None;
            }
        }
        if layout_box.background.alpha == 255 {
            // a row's color leaves the spacing between its cells
            if layout_box.anchoring.under_cells() {
                return None;
            }
            flat = true;
            break;
        }
    }
    // the page's own backdrop moves with the page
    if !flat
        && on_sheet.is_none()
        && canvas_background(&after.root).is_some_and(|root| {
            !root.backgrounds.is_empty() && (!scroller.is_document() || root.shows_another())
        })
    {
        return None;
    }
    // a transparent frame only lacks a solid base when ancestors or root paint partial alpha
    if canvas.background.alpha == 0
        && !flat
        && on_sheet.is_none()
        && (chain.iter().any(|&(b, _)| b.background.alpha > 0)
            || canvas_background(&after.root)
                .is_some_and(|root| !matches!(root.background.alpha, 0 | 255)))
    {
        return None;
    }
    let width = canvas.width as f32;
    let height = canvas.height as f32;
    // a pixel the clip's edge crosses blends what lies on both sides, so it paints again; an
    // edge on a pixel boundary blends nothing
    let inward = |edge: f32, toward: f32| {
        let device = edge * scale;
        match (device - device.round()).abs() < 1e-3 {
            true => device.round(),
            false => device.round() + toward,
        }
    };
    let moved = DeviceBounds {
        left: inward(clip.x, 1.0).clamp(0.0, width) as u32,
        top: inward(clip.y, 1.0).clamp(0.0, height) as u32,
        right: inward(clip.right(), -1.0).clamp(0.0, width) as u32,
        bottom: inward(clip.bottom(), -1.0).clamp(0.0, height) as u32,
    };
    if moved.right <= moved.left + shift.0.unsigned_abs()
        || moved.bottom <= moved.top + shift.1.unsigned_abs()
    {
        return None;
    }
    let mut repairs = Vec::new();
    // what stays put over or around the content: the pixels moving carry its old copy along
    let mut stationary = Vec::new();
    for pair in same_canvas.windows(2) {
        let &[(parent, ancestor_offset), (next, _)] = pair else {
            continue;
        };
        let inside = parent.inside(visual_offset_for(parent, ancestor_offset));
        for child in parent
            .children
            .iter()
            .filter(|child| !std::ptr::eq(&***child, next))
        {
            if !draws_in(child, inside, clip, &mut stationary) {
                return None;
            }
        }
    }
    let own = visual_offset_for(scroller, scroller_offset);
    let inner = (
        old.inside(visual_offset_for(old, scroller_offset)),
        scroller.inside(own),
    );
    let mut stood = Vec::new();
    if !old
        .children
        .iter()
        .zip(&scroller.children)
        .all(|(old, new)| settle((old, new), inner, (canvas, viewport, delta), &mut stood))
    {
        return None;
    }
    // a box on the sheet that no longer stands still moves along unchanged with what holds it
    for name in standing::names_of(canvas.raised()) {
        if stood.iter().any(|stood| stood.name == name) {
            continue;
        }
        let looked_for = (std::slice::from_ref(&name), viewport);
        let was = standing::areas_in(old, scroller_offset, looked_for);
        let now = standing::areas_in(scroller, scroller_offset, looked_for);
        if !was.is_empty() || !now.is_empty() {
            stood.push(Stood {
                name,
                stays: false,
                still: false,
                was,
                now,
            });
        }
    }
    let raised = if sheets {
        standing::raised_from(canvas, after, &stood)
    } else {
        Vec::new()
    };
    let (had_sheet, has_sheet) = (!canvas.raised().is_empty(), !raised.is_empty());
    // what else has to be painted on the canvas of the page and on the sheet
    let (mut beneath, mut sheet) = (Vec::new(), Vec::new());
    for Stood {
        name,
        still,
        was,
        now,
        ..
    } in &stood
    {
        // the pixels that moved carried its old copy along
        let carried = (was.iter())
            .map(|rect| translate_rect(*rect, (-delta.0, -delta.1)))
            .filter_map(|rect| intersect_clip(Some(clip), rect));
        let before = standing::find(canvas.raised(), name);
        let after = standing::find(&raised, name);
        match (before, after) {
            (Some(before), Some(after)) if *still && before == after => {}
            (Some(_), Some(_)) => sheet.extend(was.iter().chain(now)),
            (Some(_), None) => {
                repairs.extend(now);
                sheet.extend(was);
            }
            (None, Some(_)) => {
                repairs.extend(carried);
                repairs.extend(was);
                sheet.extend(now);
            }
            (None, None) => {
                repairs.extend(carried);
                repairs.extend(was.iter().chain(now));
            }
        }
    }
    let mut elsewhere = standing::names_of(canvas.raised());
    if on_sheet.is_some() {
        let others: Vec<Name> = (elsewhere.iter())
            .filter(|name| !chain.iter().any(|(layout_box, _)| name.is_of(layout_box)))
            .cloned()
            .collect();
        stationary.extend(standing::areas_of(after, &others));
        stationary.extend(standing::tracks_of(&after.root, Around::NOTHING));
    }
    elsewhere.retain(|name| {
        standing::find(canvas.raised(), name) != standing::find(&raised, name)
            && !stood.iter().any(|stood| stood.name == *name)
    });
    beneath.extend(standing::areas_of(after, &elsewhere));
    sheet.extend(standing::areas_of(before, &elsewhere));
    sheet.extend(standing::areas_of(after, &elsewhere));
    // the bars of the page are on the sheet as long as there is one
    if scroller.is_document() && has_sheet {
        sheet.extend(standing::tracks_of(scroller, scroller_offset));
    }
    if !scroller.is_document() && had_sheet != has_sheet {
        beneath.extend(standing::tracks_of(&after.root, Around::NOTHING));
        sheet.extend(standing::tracks_of(&after.root, Around::NOTHING));
    }
    if !scroller.is_document() || !had_sheet || !has_sheet {
        for track in standing::tracks_of(scroller, scroller_offset) {
            repairs.push(track);
            stationary.push(track);
        }
    }
    for &(layout_box, ancestor_offset) in same_canvas {
        let rect = visual_rect_for(layout_box, ancestor_offset);
        for (corner, (horizontal, vertical)) in layout_box.radii.into_iter().enumerate() {
            if horizontal <= 0.0 && vertical <= 0.0 {
                continue;
            }
            let corner = Rect {
                x: if matches!(corner, 0 | 3) {
                    rect.x
                } else {
                    rect.right() - horizontal
                },
                y: if corner < 2 {
                    rect.y
                } else {
                    rect.bottom() - vertical
                },
                width: horizontal,
                height: vertical,
            };
            stationary.push(corner);
        }
    }
    for rect in stationary {
        repairs.extend(intersect_clip(Some(clip), rect));
        repairs.extend(intersect_clip(
            Some(clip),
            translate_rect(rect, (-delta.0, -delta.1)),
        ));
    }
    let device = |left: u32, top: u32, right: u32, bottom: u32| Rect {
        x: left as f32 / scale,
        y: top as f32 / scale,
        width: right.saturating_sub(left) as f32 / scale,
        height: bottom.saturating_sub(top) as f32 / scale,
    };
    let edge = device(moved.left, moved.top, moved.right, moved.bottom);
    repairs.extend(
        [
            Rect {
                height: edge.y - clip.y,
                ..clip
            },
            Rect {
                y: edge.bottom(),
                height: clip.bottom() - edge.bottom(),
                ..clip
            },
            Rect {
                width: edge.x - clip.x,
                ..clip
            },
            Rect {
                x: edge.right(),
                width: clip.right() - edge.right(),
                ..clip
            },
        ]
        .into_iter()
        .filter(|band| band.width > 0.0 && band.height > 0.0),
    );
    let (dx, dy) = (shift.0.unsigned_abs(), shift.1.unsigned_abs());
    if shift.1 > 0 {
        repairs.push(device(
            moved.left,
            moved.bottom - dy,
            moved.right,
            moved.bottom,
        ));
    } else if shift.1 < 0 {
        repairs.push(device(moved.left, moved.top, moved.right, moved.top + dy));
    }
    if shift.0 > 0 {
        repairs.push(device(
            moved.right - dx,
            moved.top,
            moved.right,
            moved.bottom,
        ));
    } else if shift.0 < 0 {
        repairs.push(device(moved.left, moved.top, moved.left + dx, moved.bottom));
    }
    let moves_sheet = on_sheet.is_some();
    if moves_sheet {
        (repairs, sheet) = (beneath, [repairs, sheet].concat());
    } else {
        repairs.extend(beneath);
    }
    Some(ScrollRepaint {
        moved,
        shift,
        moves_sheet,
        repairs,
        raised,
        sheet,
    })
}

// moves the pixels and paints what they do not show, along with other areas that changed
pub(crate) fn scroll(
    canvas: &mut Canvas,
    plan: ScrollRepaint,
    document: &LayoutDocument,
    canvases: &[ImageLayer],
    changed: Vec<Rect>,
) {
    let ScrollRepaint {
        moved,
        shift,
        moves_sheet,
        repairs,
        raised,
        sheet,
    } = plan;
    let moved = Some(Moved {
        area: [moved.left, moved.top, moved.right, moved.bottom],
        by: (-shift.0, -shift.1),
    });
    let (of_page, of_sheet) = match moves_sheet {
        true => (None, moved),
        false => (moved, None),
    };
    if *canvas.raised() != *raised {
        canvas.raise(raised);
    }
    let on_sheet = merge_rects(sheet.into_iter().chain(changed.iter().copied()).collect());
    let areas = merge_rects(repairs.into_iter().chain(changed).collect());
    let areas = with_readers(areas, document);
    repaint_both(
        canvas,
        document,
        canvases,
        [(of_page, &areas), (of_sheet, &on_sheet)],
    );
}

// the areas, and whole every box near them that reads the pixels beneath it, once those are
// painted; boxes that overlap read each other and paint as one
fn with_readers(areas: Vec<Rect>, document: &LayoutDocument) -> Vec<Rect> {
    let viewport = Rect {
        x: 0.0,
        y: 0.0,
        width: document.viewport.width,
        height: document.viewport.height,
    };
    let mut found = Vec::new();
    if !readers(&document.root, Around::NOTHING, viewport, &mut found) {
        return vec![viewport];
    }
    let mut last = Vec::<Rect>::new();
    while let Some(index) = found
        .iter()
        .position(|reader| (areas.iter().chain(&last)).any(|rect| Region::near(rect, reader)))
    {
        let mut reader = found.swap_remove(index);
        while let Some(at) = last.iter().position(|other| Region::near(other, &reader)) {
            reader = union_rect(reader, last.swap_remove(at));
        }
        last.push(reader);
    }
    // what a reader covers is painted with it, and not twice
    let mut parts = areas;
    for reader in &last {
        parts = (parts.into_iter())
            .flat_map(|part| outside(part, *reader))
            .flatten()
            .collect();
    }
    parts.extend(last);
    parts
}

// what of a rect lies above, below, left and right of another
fn outside(rect: Rect, other: Rect) -> [Option<Rect>; 4] {
    let Some(shared) = intersect_clip(Some(rect), other) else {
        return [Some(rect), None, None, None];
    };
    let part = |x: f32, y: f32, right: f32, bottom: f32| {
        (right > x && bottom > y).then_some(Rect {
            x,
            y,
            width: right - x,
            height: bottom - y,
        })
    };
    [
        part(rect.x, rect.y, rect.right(), shared.y),
        part(rect.x, shared.bottom(), rect.right(), rect.bottom()),
        part(rect.x, shared.y, shared.x, shared.bottom()),
        part(shared.right(), shared.y, rect.right(), shared.bottom()),
    ]
}

fn contains_rect(outer: Rect, inner: Rect) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.right() <= outer.right()
        && inner.bottom() <= outer.bottom()
}

// two rects become their union where it covers little more than both, so an area paints once
// and two thin bands at right angles stay apart
fn merge_rects(mut rects: Vec<Rect>) -> Vec<Rect> {
    let area = |rect: Rect| rect.width * rect.height;
    let touch = |a: Rect, b: Rect| area(union_rect(a, b)) <= (area(a) + area(b)) * 1.25;
    let mut merged = Vec::<Rect>::new();
    while let Some(mut rect) = rects.pop() {
        while let Some(at) = merged.iter().position(|other| touch(rect, *other)) {
            rect = union_rect(rect, merged.swap_remove(at));
        }
        merged.push(rect);
    }
    merged
}

// the planes after a repaint of the kept box: one found again reaching past the box keeps the
// box it had, since only its part inside was repainted; none when a plane appeared, changed
// or went away where pixels outside the box still show the frame before, or when two overlap
fn settled_planes(before: &[Plane], found: Vec<Plane>, kept: [u32; 4]) -> Option<Vec<Plane>> {
    let inside = |bounds: [u32; 4]| {
        bounds[0] >= kept[0] && bounds[1] >= kept[1] && bounds[2] <= kept[2] && bounds[3] <= kept[3]
    };
    let lost = before.iter().any(|plane| {
        overlaps(plane.bounds, kept) && !found.iter().any(|again| again.node == plane.node)
    });
    if lost {
        return None;
    }
    let planes = found
        .into_iter()
        .map(|plane| {
            if inside(plane.bounds) {
                return Some(plane);
            }
            before
                .iter()
                .find(|old| {
                    **old
                        == Plane {
                            bounds: old.bounds,
                            ..plane.clone()
                        }
                })
                .cloned()
        })
        .collect::<Option<Vec<_>>>()?;
    let overlapping = planes.iter().enumerate().any(|(at, plane)| {
        planes[at + 1..]
            .iter()
            .any(|other| overlaps(plane.bounds, other.bounds))
    });
    (!overlapping).then_some(planes)
}

// inline list of active damage clip rectangles for single-pass multi-rect repaints
#[derive(Clone, Copy)]
struct ClipList {
    rects: [Rect; Self::MAX],
    count: usize,
}

impl Default for ClipList {
    fn default() -> Self {
        Self {
            rects: [Rect::default(); Self::MAX],
            count: 0,
        }
    }
}

impl ClipList {
    const MAX: usize = Region::LIMIT * 2;

    fn push(&mut self, rect: Rect) {
        if self.count < self.rects.len() {
            self.rects[self.count] = rect;
            self.count += 1;
        }
    }

    fn as_slice(&self) -> &[Rect] {
        &self.rects[..self.count]
    }
}

fn narrow_clips(layout_box: &LayoutBox, ancestor_offset: Around, clips: &[Rect]) -> ClipList {
    let mut out = ClipList::default();
    let Some(box_ink) = ink(layout_box, ancestor_offset) else {
        for &clip in clips {
            out.push(clip);
        }
        return out;
    };
    for &clip in clips {
        if intersect_clip(Some(clip), box_ink).is_some() {
            out.push(clip);
        }
    }
    out
}

fn intersect_clips(clips: &[Rect], bounds: Rect) -> ClipList {
    let mut out = ClipList::default();
    for &clip in clips {
        if let Some(hit) = intersect_clip(Some(clip), bounds) {
            out.push(hit);
        }
    }
    out
}

struct Occluder {
    target: *const LayoutBox,
    path: Vec<*const LayoutBox>,
    rect: DeviceBounds,
}

#[derive(Clone, Copy)]
struct OcclusionSkip<'a> {
    target: *const LayoutBox,
    path: &'a [*const LayoutBox],
}

fn can_use_occlusion(canvas: &Canvas, document: &LayoutDocument) -> bool {
    !document.root.has_backdrop_filter
        && !document.root.has_blend_subtree
        && canvas.planes.is_none()
        && canvas.masks.is_empty()
        && canvas.shift == (0.0, 0.0)
        && canvas.nudge == (0.0, 0.0)
}

fn box_has_opaque_background(layout_box: &LayoutBox, surface: Shape) -> bool {
    // a table row's background leaves the spacing between its cells
    if layout_box.anchoring.under_cells() {
        return false;
    }
    if layout_box.background.alpha == 255 {
        return true;
    }
    surface.width > 0.0
        && surface.height > 0.0
        && layout_box.backgrounds.iter().any(|layer| {
            layer.size == crate::css::BackgroundSize::Auto
                && layer.repeat.x
                && layer.repeat.y
                && matches!(
                    &layer.image,
                    LayerImage::Gradient(gradient)
                        if !gradient.stops.is_empty()
                            && gradient.stops.iter().all(|stop| stop.color.is_none_or(|color| color.alpha == 255))
                )
        })
}

fn safe_opaque_rect(
    outer_device: Shape,
    clip_bounds: DeviceBounds,
    masks: &[Shape],
) -> Option<DeviceBounds> {
    let clamp = |l: f32, t: f32, r: f32, b: f32| -> Option<DeviceBounds> {
        let left = (l.ceil().max(0.0) as u32).max(clip_bounds.left);
        let top = (t.ceil().max(0.0) as u32).max(clip_bounds.top);
        let right = (r.floor().max(0.0) as u32).min(clip_bounds.right);
        let bottom = (b.floor().max(0.0) as u32).min(clip_bounds.bottom);
        if left >= right || top >= bottom {
            return None;
        }
        if !outer_device.contains_whole_rect(left, top, right, bottom) {
            return None;
        }
        if !masks
            .iter()
            .all(|mask| mask.contains_whole_rect(left, top, right, bottom))
        {
            return None;
        }
        Some(DeviceBounds {
            left,
            top,
            right,
            bottom,
        })
    };
    let (x0, y0) = (outer_device.x, outer_device.y);
    let (x1, y1) = (x0 + outer_device.width, y0 + outer_device.height);
    if outer_device.is_square() {
        return clamp(x0, y0, x1, y1);
    }
    let rx_left = outer_device.radii[0].0.max(outer_device.radii[3].0);
    let rx_right = outer_device.radii[1].0.max(outer_device.radii[2].0);
    let ry_top = outer_device.radii[0].1.max(outer_device.radii[1].1);
    let ry_bot = outer_device.radii[2].1.max(outer_device.radii[3].1);
    let area =
        |rect: DeviceBounds| u64::from(rect.right - rect.left) * u64::from(rect.bottom - rect.top);
    let vertical = clamp(x0, y0 + ry_top, x1, y1 - ry_bot);
    let horizontal = clamp(x0 + rx_left, y0, x1 - rx_right, y1);
    match (vertical, horizontal) {
        (Some(a), Some(b)) => Some(if area(a) >= area(b) { a } else { b }),
        (a, b) => a.or(b),
    }
}

#[allow(clippy::too_many_arguments)]
fn find_occluder_walk(
    canvas: &Canvas,
    layout_box: &LayoutBox,
    clip: Rect,
    clip_bounds: DeviceBounds,
    ancestor_offset: Around,
    is_context: bool,
    stack: &mut Vec<*const LayoutBox>,
    masks: &mut Vec<Shape>,
    best: &mut Option<(Occluder, u64)>,
) {
    if layout_box.opacity < 1.0
        || layout_box.mix_blend_mode != BlendMode::Normal
        || layout_box.transform.is_some()
        || !layout_box.filters.own().is_empty()
        || !layout_box.filters.backdrop().is_empty()
        || !layout_box.masks.is_empty()
        || layout_box.clip_path.is_some()
        || canvas.leaves_out(layout_box)
    {
        return;
    }
    let Some(box_ink) = ink(layout_box, ancestor_offset) else {
        return;
    };
    let Some(hit) = intersect_clip(Some(clip), box_ink) else {
        return;
    };
    // prune any subtree whose clipped extent cannot beat the best occluder found so far
    if let Some((_, best_area)) = *best {
        let hit_w = (hit.width * canvas.scale).ceil().max(0.0) as u64 + 1;
        let hit_h = (hit.height * canvas.scale).ceil().max(0.0) as u64 + 1;
        if hit_w.saturating_mul(hit_h) < best_area {
            return;
        }
    }
    let ptr = layout_box as *const LayoutBox;
    stack.push(ptr);
    let offset = visual_offset_for(layout_box, ancestor_offset);
    let rect = visual_rect_for(layout_box, ancestor_offset);
    let inside = layout_box.inside(offset);
    if layout_box.visible
        && !layout_box.background_clip_text
        && !layout_box.is_document()
        && !matches!(layout_box.tag.as_str(), "html" | "body")
    {
        let (rect, _) = border_area(layout_box, rect);
        let outer = Shape::from_rect(canvas.snap_rect(rect), layout_box.radii);
        let surface = outer.inset(layout_box.border.widths);
        if box_has_opaque_background(layout_box, surface) {
            let outer_device = canvas.device_shape(outer);
            if let Some(occ) = safe_opaque_rect(outer_device, clip_bounds, masks) {
                let area = u64::from(occ.right - occ.left) * u64::from(occ.bottom - occ.top);
                if best
                    .as_ref()
                    .is_none_or(|(_, best_area)| area >= *best_area)
                {
                    *best = Some((
                        Occluder {
                            target: ptr,
                            path: stack.clone(),
                            rect: occ,
                        },
                        area,
                    ));
                }
            }
        }
    }
    let masks_before = masks.len();
    let content_clip = if layout_box.overflow.clips() || layout_box.is_document() {
        let overflow_rect = translate_rect(overflow_clip_rect(layout_box), offset);
        if layout_box.overflow.clips() {
            masks.push(canvas.device_shape(Shape::square(overflow_rect)));
        }
        intersect_clip(Some(clip), overflow_rect)
    } else {
        Some(clip)
    };
    if let Some(mask) = overflow_mask(canvas, layout_box, rect) {
        masks.push(canvas.device_shape(mask));
    }
    let visit_non_context_children =
        |stack: &mut Vec<*const LayoutBox>,
         masks: &mut Vec<Shape>,
         best: &mut Option<(Occluder, u64)>| {
            let Some(child_clip) = content_clip else {
                return;
            };
            for child in &layout_box.children {
                if child.creates_stacking_context || child.inline || child.paints_positioned() {
                    continue;
                }
                find_occluder_walk(
                    canvas,
                    child,
                    child_clip,
                    clip_bounds,
                    inside,
                    false,
                    stack,
                    masks,
                    best,
                );
            }
        };
    if is_context {
        let mut contexts = stacking_context_entries(layout_box, Some(clip), ancestor_offset);
        contexts.sort_by_key(|entry| (top_layer_order(entry.layout), entry.z_index, entry.order));
        let visit_entry = |entry: &StackingContextEntry<'_>,
                           stack: &mut Vec<*const LayoutBox>,
                           masks: &mut Vec<Shape>,
                           best: &mut Option<(Occluder, u64)>| {
            let Some(entry_clip) = entry.clip else {
                return;
            };
            if entry_clip.width <= 0.0 || entry_clip.height <= 0.0 {
                return;
            }
            let entry_masks_before = masks.len();
            for &(clipper, clipper_offset) in &entry.clippers {
                if clipper.opacity < 1.0
                    || clipper.transform.is_some()
                    || !clipper.filters.own().is_empty()
                    || !clipper.filters.backdrop().is_empty()
                    || !clipper.masks.is_empty()
                    || clipper.clip_path.is_some()
                {
                    masks.truncate(entry_masks_before);
                    return;
                }
                let clipper_visual = visual_offset_for(clipper, clipper_offset);
                let clipper_rect = visual_rect_for(clipper, clipper_offset);
                masks.push(canvas.device_shape(Shape::square(translate_rect(
                    overflow_clip_rect(clipper),
                    clipper_visual,
                ))));
                if let Some(mask) = overflow_mask(canvas, clipper, clipper_rect) {
                    masks.push(canvas.device_shape(mask));
                }
            }
            find_occluder_walk(
                canvas,
                entry.layout,
                entry_clip,
                clip_bounds,
                entry.ancestor_offset,
                entry.layout.creates_stacking_context,
                stack,
                masks,
                best,
            );
            masks.truncate(entry_masks_before);
        };
        for entry in contexts.iter().filter(|entry| entry.z_index < 0) {
            visit_entry(entry, stack, masks, best);
        }
        visit_non_context_children(stack, masks, best);
        for entry in contexts.iter().filter(|entry| entry.z_index >= 0) {
            visit_entry(entry, stack, masks, best);
        }
    } else {
        visit_non_context_children(stack, masks, best);
    }
    masks.truncate(masks_before);
    stack.pop();
}

fn find_occluder(
    canvas: &Canvas,
    root: &LayoutBox,
    clip: Rect,
    clip_bounds: DeviceBounds,
) -> Option<Occluder> {
    let mut stack = Vec::with_capacity(16);
    let mut masks = Vec::with_capacity(8);
    let mut best = None;
    find_occluder_walk(
        canvas,
        root,
        clip,
        clip_bounds,
        Around::NOTHING,
        true,
        &mut stack,
        &mut masks,
        &mut best,
    );
    best.map(|(occluder, _)| occluder)
}

#[allow(clippy::too_many_arguments)]
fn find_occluders_multi_walk(
    canvas: &Canvas,
    layout_box: &LayoutBox,
    active: &[(usize, Rect)],
    clip_bounds: &[Option<DeviceBounds>],
    ancestor_offset: Around,
    is_context: bool,
    stack: &mut Vec<*const LayoutBox>,
    masks: &mut Vec<Shape>,
    best: &mut [Option<(Occluder, u64)>],
) {
    if active.is_empty()
        || layout_box.opacity < 1.0
        || layout_box.transform.is_some()
        || !layout_box.filters.own().is_empty()
        || !layout_box.filters.backdrop().is_empty()
        || !layout_box.masks.is_empty()
        || layout_box.clip_path.is_some()
        || canvas.leaves_out(layout_box)
    {
        return;
    }
    let Some(box_ink) = ink(layout_box, ancestor_offset) else {
        return;
    };
    let mut here = [(0usize, Rect::default()); ClipList::MAX];
    let mut here_len = 0;
    for &(idx, clip) in active {
        let Some(hit) = intersect_clip(Some(clip), box_ink) else {
            continue;
        };
        if let Some((_, best_area)) = best[idx] {
            let hit_w = (hit.width * canvas.scale).ceil().max(0.0) as u64 + 1;
            let hit_h = (hit.height * canvas.scale).ceil().max(0.0) as u64 + 1;
            if hit_w.saturating_mul(hit_h) < best_area {
                continue;
            }
        }
        if here_len < here.len() {
            here[here_len] = (idx, clip);
            here_len += 1;
        }
    }
    if here_len == 0 {
        return;
    }
    let here = &here[..here_len];
    let ptr = layout_box as *const LayoutBox;
    stack.push(ptr);
    let offset = visual_offset_for(layout_box, ancestor_offset);
    let rect = visual_rect_for(layout_box, ancestor_offset);
    let inside = layout_box.inside(offset);
    if layout_box.visible
        && !layout_box.background_clip_text
        && !layout_box.is_document()
        && !matches!(layout_box.tag.as_str(), "html" | "body")
    {
        let (rect, _) = border_area(layout_box, rect);
        let outer = Shape::from_rect(canvas.snap_rect(rect), layout_box.radii);
        let surface = outer.inset(layout_box.border.widths);
        if box_has_opaque_background(layout_box, surface) {
            let outer_device = canvas.device_shape(outer);
            for &(idx, _) in here {
                let Some(bounds) = clip_bounds[idx] else {
                    continue;
                };
                if let Some(occ) = safe_opaque_rect(outer_device, bounds, masks) {
                    let area = u64::from(occ.right - occ.left) * u64::from(occ.bottom - occ.top);
                    if best[idx]
                        .as_ref()
                        .is_none_or(|(_, best_area)| area >= *best_area)
                    {
                        best[idx] = Some((
                            Occluder {
                                target: ptr,
                                path: stack.clone(),
                                rect: occ,
                            },
                            area,
                        ));
                    }
                }
            }
        }
    }
    let masks_before = masks.len();
    let mut content_buf = [(0usize, Rect::default()); ClipList::MAX];
    let content_here = if layout_box.overflow.clips() || layout_box.is_document() {
        let overflow_rect = translate_rect(overflow_clip_rect(layout_box), offset);
        if layout_box.overflow.clips() {
            masks.push(canvas.device_shape(Shape::square(overflow_rect)));
        }
        let mut len = 0;
        for &(idx, clip) in here {
            if let Some(next) = intersect_clip(Some(clip), overflow_rect) {
                content_buf[len] = (idx, next);
                len += 1;
            }
        }
        &content_buf[..len]
    } else {
        here
    };
    if let Some(mask) = overflow_mask(canvas, layout_box, rect) {
        masks.push(canvas.device_shape(mask));
    }
    let visit_non_context_children =
        |stack: &mut Vec<*const LayoutBox>,
         masks: &mut Vec<Shape>,
         best: &mut [Option<(Occluder, u64)>]| {
            if content_here.is_empty() {
                return;
            }
            for child in &layout_box.children {
                if child.creates_stacking_context || child.inline || child.paints_positioned() {
                    continue;
                }
                find_occluders_multi_walk(
                    canvas,
                    child,
                    content_here,
                    clip_bounds,
                    inside,
                    false,
                    stack,
                    masks,
                    best,
                );
            }
        };
    if is_context {
        let mut contexts = stacking_context_entries(layout_box, None, ancestor_offset);
        contexts.sort_by_key(|entry| (top_layer_order(entry.layout), entry.z_index, entry.order));
        let visit_entry = |entry: &StackingContextEntry<'_>,
                           stack: &mut Vec<*const LayoutBox>,
                           masks: &mut Vec<Shape>,
                           best: &mut [Option<(Occluder, u64)>]| {
            let entry_masks_before = masks.len();
            let mut entry_buf = [(0usize, Rect::default()); ClipList::MAX];
            let mut entry_len = here.len();
            entry_buf[..entry_len].copy_from_slice(here);
            for &(clipper, clipper_offset) in &entry.clippers {
                if clipper.opacity < 1.0
                    || clipper.transform.is_some()
                    || !clipper.filters.own().is_empty()
                    || !clipper.filters.backdrop().is_empty()
                    || !clipper.masks.is_empty()
                    || clipper.clip_path.is_some()
                {
                    masks.truncate(entry_masks_before);
                    return;
                }
                let clipper_visual = visual_offset_for(clipper, clipper_offset);
                let clipper_rect = visual_rect_for(clipper, clipper_offset);
                let clipper_clip = translate_rect(overflow_clip_rect(clipper), clipper_visual);
                let mut next_len = 0;
                for i in 0..entry_len {
                    let (idx, clip) = entry_buf[i];
                    if let Some(next) = intersect_clip(Some(clip), clipper_clip) {
                        entry_buf[next_len] = (idx, next);
                        next_len += 1;
                    }
                }
                entry_len = next_len;
                if entry_len == 0 {
                    masks.truncate(entry_masks_before);
                    return;
                }
                masks.push(canvas.device_shape(Shape::square(clipper_clip)));
                if let Some(mask) = overflow_mask(canvas, clipper, clipper_rect) {
                    masks.push(canvas.device_shape(mask));
                }
            }
            find_occluders_multi_walk(
                canvas,
                entry.layout,
                &entry_buf[..entry_len],
                clip_bounds,
                entry.ancestor_offset,
                entry.layout.creates_stacking_context,
                stack,
                masks,
                best,
            );
            masks.truncate(entry_masks_before);
        };
        for entry in contexts.iter().filter(|entry| entry.z_index < 0) {
            visit_entry(entry, stack, masks, best);
        }
        visit_non_context_children(stack, masks, best);
        for entry in contexts.iter().filter(|entry| entry.z_index >= 0) {
            visit_entry(entry, stack, masks, best);
        }
    } else {
        visit_non_context_children(stack, masks, best);
    }
    masks.truncate(masks_before);
    stack.pop();
}

fn find_occluders_multi(
    canvas: &Canvas,
    root: &LayoutBox,
    clips: &[Rect],
    clip_bounds: &[Option<DeviceBounds>],
) -> Vec<Option<Occluder>> {
    let mut active = [(0usize, Rect::default()); ClipList::MAX];
    let mut len = 0;
    for (idx, (&clip, bounds)) in clips.iter().zip(clip_bounds).enumerate() {
        if bounds.is_some() && len < active.len() {
            active[len] = (idx, clip);
            len += 1;
        }
    }
    let mut stack = Vec::with_capacity(16);
    let mut masks = Vec::with_capacity(8);
    let mut best: Vec<Option<(Occluder, u64)>> = (0..clips.len()).map(|_| None).collect();
    find_occluders_multi_walk(
        canvas,
        root,
        &active[..len],
        clip_bounds,
        Around::NOTHING,
        true,
        &mut stack,
        &mut masks,
        &mut best,
    );
    best.into_iter()
        .map(|entry| entry.map(|(occ, _)| occ))
        .collect()
}

fn covers_bounds(outer: DeviceBounds, inner: DeviceBounds) -> bool {
    outer.left <= inner.left
        && outer.top <= inner.top
        && outer.right >= inner.right
        && outer.bottom >= inner.bottom
}

fn device_rect_to_layout(bounds: DeviceBounds, scale: f32) -> Rect {
    Rect {
        x: bounds.left as f32 / scale,
        y: bounds.top as f32 / scale,
        width: (bounds.right - bounds.left) as f32 / scale,
        height: (bounds.bottom - bounds.top) as f32 / scale,
    }
}

fn split_outer_strips(outer: DeviceBounds, inner: DeviceBounds, scale: f32) -> [Option<Rect>; 4] {
    let strip = |left: u32, top: u32, right: u32, bottom: u32| {
        (left < right && top < bottom).then(|| {
            device_rect_to_layout(
                DeviceBounds {
                    left,
                    top,
                    right,
                    bottom,
                },
                scale,
            )
        })
    };
    [
        strip(outer.left, outer.top, outer.right, inner.top),
        strip(outer.left, inner.bottom, outer.right, outer.bottom),
        strip(outer.left, inner.top, inner.left, inner.bottom),
        strip(inner.right, inner.top, outer.right, inner.bottom),
    ]
}

fn paint_document_unoccluded(
    canvas: &mut Canvas,
    document: &LayoutDocument,
    images: &[ImageLayer],
    clip: Option<Rect>,
) {
    let everywhere = standing::whole_view(document);
    paint_canvas_background(canvas, document, images, &[clip.unwrap_or(everywhere)]);
    paint_box(
        canvas,
        &document.root,
        images,
        &document.prose_selections,
        clip,
        Around::NOTHING,
    );
}

fn paint_document_from_occluder(
    canvas: &mut Canvas,
    document: &LayoutDocument,
    images: &[ImageLayer],
    clip: Rect,
    occluder: &Occluder,
) {
    let mut skip = Some(OcclusionSkip {
        target: occluder.target,
        path: &occluder.path,
    });
    paint_context(
        canvas,
        &document.root,
        images,
        &document.prose_selections,
        Some(clip),
        Around::NOTHING,
        &mut skip,
    );
    debug_assert!(skip.is_none());
}

fn paint_document_from_occluder_multi(
    canvas: &mut Canvas,
    document: &LayoutDocument,
    images: &[ImageLayer],
    clips: &[Rect],
    occluder: &Occluder,
) {
    let mut skip = Some(OcclusionSkip {
        target: occluder.target,
        path: &occluder.path,
    });
    paint_context_multi(
        canvas,
        &document.root,
        images,
        &document.prose_selections,
        clips,
        Around::NOTHING,
        &mut skip,
    );
    debug_assert!(skip.is_none());
}

fn paint_document(
    canvas: &mut Canvas,
    document: &LayoutDocument,
    images: &[ImageLayer],
    clip: Option<Rect>,
) {
    paint_document_inner(canvas, document, images, clip, false);
}

fn paint_document_inner(
    canvas: &mut Canvas,
    document: &LayoutDocument,
    images: &[ImageLayer],
    clip: Option<Rect>,
    clear_base: bool,
) {
    let _profile = crate::profile::scope("paint: document");
    let _extents = memoize_extents();
    let _environment = crate::css::use_layout_environment(document.environment);
    canvas.page_scrollbars = page_scrollbars(document);
    if canvas.is_sheet() {
        let clip = clip.unwrap_or_else(|| standing::whole_view(document));
        standing::paint_sheet(canvas, document, images, clip);
        return;
    }
    let mut covered = None;
    if can_use_occlusion(canvas, document) {
        let query_clip = clip.unwrap_or(Rect {
            x: 0.0,
            y: 0.0,
            width: document.viewport.width,
            height: document.viewport.height,
        });
        if let Some(clip_bounds) = DeviceBounds::of(canvas, query_clip, None)
            && let Some(occluder) = find_occluder(canvas, &document.root, query_clip, clip_bounds)
        {
            if covers_bounds(occluder.rect, clip_bounds) {
                paint_document_from_occluder(canvas, document, images, query_clip, &occluder);
                return;
            }
            let clip_area = u64::from(clip_bounds.right - clip_bounds.left)
                * u64::from(clip_bounds.bottom - clip_bounds.top);
            let occ_area = u64::from(occluder.rect.right - occluder.rect.left)
                * u64::from(occluder.rect.bottom - occluder.rect.top);
            let exact_scale = canvas.scale == 1.0 || canvas.scale == 2.0 || canvas.scale == 4.0;
            if exact_scale && occ_area >= 16_384 && occ_area * 2 >= clip_area {
                let core = device_rect_to_layout(occluder.rect, canvas.scale);
                paint_document_from_occluder(canvas, document, images, core, &occluder);
                for strip in split_outer_strips(clip_bounds, occluder.rect, canvas.scale)
                    .into_iter()
                    .flatten()
                {
                    if clear_base {
                        clear_clip_area(canvas, strip);
                    }
                    paint_document_unoccluded(canvas, document, images, Some(strip));
                }
                return;
            }
            covered = Some(occluder.rect);
        }
    }
    if clear_base && let Some(clip) = clip {
        clear_around(canvas, clip, covered);
    }
    paint_document_unoccluded(canvas, document, images, clip);
}

fn paint_document_multi(
    canvas: &mut Canvas,
    document: &LayoutDocument,
    images: &[ImageLayer],
    clips: &[Rect],
    clear_base: bool,
) {
    let _profile = crate::profile::scope("paint: document");
    let _extents = memoize_extents();
    let _environment = crate::css::use_layout_environment(document.environment);
    canvas.page_scrollbars = page_scrollbars(document);
    if canvas.is_sheet() {
        for &clip in clips {
            standing::paint_sheet(canvas, document, images, clip);
        }
        return;
    }
    if can_use_occlusion(canvas, document) {
        let mut normal_clips = ClipList::default();
        let mut occluded: Vec<(ClipList, Occluder)> = Vec::new();
        let exact_scale = canvas.scale == 1.0 || canvas.scale == 2.0 || canvas.scale == 4.0;
        let push_occluded =
            |occluded: &mut Vec<(ClipList, Occluder)>, clip: Rect, occluder: Occluder| {
                if let Some((list, _)) = occluded
                    .iter_mut()
                    .find(|(_, existing)| existing.target == occluder.target)
                {
                    list.push(clip);
                } else {
                    let mut list = ClipList::default();
                    list.push(clip);
                    occluded.push((list, occluder));
                }
            };
        let bounds_list: Vec<Option<DeviceBounds>> = clips
            .iter()
            .map(|&clip| DeviceBounds::of(canvas, clip, None))
            .collect();
        let found = find_occluders_multi(canvas, &document.root, clips, &bounds_list);
        for ((&clip, clip_bounds), occluder) in clips.iter().zip(&bounds_list).zip(found) {
            if let (Some(clip_bounds), Some(occluder)) = (*clip_bounds, occluder) {
                if covers_bounds(occluder.rect, clip_bounds) {
                    push_occluded(&mut occluded, clip, occluder);
                    continue;
                }
                let clip_area = u64::from(clip_bounds.right - clip_bounds.left)
                    * u64::from(clip_bounds.bottom - clip_bounds.top);
                let occ_area = u64::from(occluder.rect.right - occluder.rect.left)
                    * u64::from(occluder.rect.bottom - occluder.rect.top);
                if exact_scale && occ_area >= 16_384 && occ_area * 2 >= clip_area {
                    let strips = split_outer_strips(clip_bounds, occluder.rect, canvas.scale);
                    let strip_count = strips.iter().filter(|strip| strip.is_some()).count();
                    if normal_clips.count + strip_count <= ClipList::MAX {
                        let core = device_rect_to_layout(occluder.rect, canvas.scale);
                        push_occluded(&mut occluded, core, occluder);
                        for strip in strips.into_iter().flatten() {
                            normal_clips.push(strip);
                        }
                        continue;
                    }
                }
            }
            normal_clips.push(clip);
        }
        if !occluded.is_empty() {
            if !normal_clips.as_slice().is_empty() {
                if clear_base {
                    for &clip in normal_clips.as_slice() {
                        clear_clip_area(canvas, clip);
                    }
                }
                paint_canvas_background(canvas, document, images, normal_clips.as_slice());
                paint_context_multi(
                    canvas,
                    &document.root,
                    images,
                    &document.prose_selections,
                    normal_clips.as_slice(),
                    Around::NOTHING,
                    &mut None,
                );
            }
            for (group_clips, occluder) in &occluded {
                match group_clips.as_slice() {
                    [only] => {
                        paint_document_from_occluder(canvas, document, images, *only, occluder)
                    }
                    many => {
                        paint_document_from_occluder_multi(canvas, document, images, many, occluder)
                    }
                }
            }
            return;
        }
    }
    if clear_base {
        for &clip in clips {
            clear_clip_area(canvas, clip);
        }
    }
    paint_canvas_background(canvas, document, images, clips);
    paint_context_multi(
        canvas,
        &document.root,
        images,
        &document.prose_selections,
        clips,
        Around::NOTHING,
        &mut None,
    );
}

fn paint_context_multi(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    prose_selections: &[ProseSpan],
    clips: &[Rect],
    ancestor_offset: Around,
    skip: &mut Option<OcclusionSkip<'_>>,
) {
    if let Some(guard) = *skip {
        let ptr = layout_box as *const LayoutBox;
        if ptr == guard.target {
            *skip = None;
        } else if !guard.path.contains(&ptr) {
            return;
        }
    }
    let opacity = layout_box.opacity;
    if opacity <= 0.0 {
        return;
    }
    let active = narrow_clips(layout_box, ancestor_offset, clips);
    match active.as_slice() {
        [] => return,
        [only] => {
            paint_context(
                canvas,
                layout_box,
                images,
                prose_selections,
                Some(*only),
                ancestor_offset,
                skip,
            );
            return;
        }
        _ => {}
    }
    if skip.is_none()
        && (layout_box.transform.is_some()
            || layout_box.preserve_3d
            || !layout_box.filters.own().is_empty()
            || !layout_box.filters.backdrop().is_empty()
            || layout_box.mix_blend_mode != BlendMode::Normal
            || (layout_box.creates_stacking_context
                && layout_box.has_blend_descendant
                && !layout_box.is_document())
            || layout_box.clip_path.is_some()
            || !layout_box.masks.is_empty()
            || (opacity < 1.0 && !fades_without_layer(layout_box)))
    {
        for &clip in active.as_slice() {
            paint_context(
                canvas,
                layout_box,
                images,
                prose_selections,
                Some(clip),
                ancestor_offset,
                &mut None,
            );
        }
        return;
    }
    let offset = visual_offset_for(layout_box, ancestor_offset);
    let rect = visual_rect_for(layout_box, ancestor_offset);
    if skip.is_none() {
        paint_box_surface_multi(
            canvas,
            layout_box,
            images,
            active.as_slice(),
            offset,
            rect,
            opacity,
        );
    }
    let content_clips = if layout_box.overflow.clips() || layout_box.is_document() {
        intersect_clips(
            active.as_slice(),
            translate_rect(overflow_clip_rect(layout_box), offset),
        )
    } else {
        active
    };
    let mask = overflow_mask(canvas, layout_box, rect);
    if let Some(mask) = mask {
        canvas.push_mask(mask);
    }
    let opaque = canvas.opaque;
    canvas.opaque &= !scrolls_in_own_layer(canvas.scale, layout_box)
        && !floats_in_own_layer(canvas.scale, layout_box);
    let mut contexts = stacking_context_entries(layout_box, None, ancestor_offset);
    order_for_paint(layout_box, &mut contexts);
    for entry in contexts.iter().filter(|entry| entry.z_index < 0) {
        paint_context_entry_multi(
            canvas,
            entry,
            images,
            prose_selections,
            active.as_slice(),
            skip,
        );
    }
    paint_flow_multi(
        canvas,
        layout_box,
        &Pass::ALL,
        images,
        prose_selections,
        content_clips.as_slice(),
        offset,
        skip,
    );
    for entry in contexts.iter().filter(|entry| entry.z_index >= 0) {
        paint_context_entry_multi(
            canvas,
            entry,
            images,
            prose_selections,
            active.as_slice(),
            skip,
        );
    }
    canvas.opaque = opaque;
    if mask.is_some() {
        canvas.pop_mask();
    }
    if skip.is_none() {
        for &clip in active.as_slice() {
            paint_scrollbars(canvas, layout_box, images, (offset, opacity), Some(clip));
            paint_outline(canvas, layout_box, rect, opacity, Some(clip));
        }
    }
}

fn paint_context_entry_multi(
    canvas: &mut Canvas,
    entry: &StackingContextEntry<'_>,
    images: &[ImageLayer],
    prose_selections: &[ProseSpan],
    clips: &[Rect],
    skip: &mut Option<OcclusionSkip<'_>>,
) {
    if canvas.leaves_out(entry.layout) {
        return;
    }
    if let Some(guard) = *skip {
        let ptr = entry.layout as *const LayoutBox;
        if ptr != guard.target && !guard.path.contains(&ptr) {
            return;
        }
    }
    let clipped = match entry.clip {
        Some(bounds) => intersect_clips(clips, bounds),
        None => {
            let mut all = ClipList::default();
            for &clip in clips {
                all.push(clip);
            }
            all
        }
    };
    let active = narrow_clips(entry.layout, entry.ancestor_offset, clipped.as_slice());
    let active = active.as_slice();
    if active.is_empty() {
        return;
    }
    let mut pushed_masks = 0usize;
    for &(clipper, offset) in &entry.clippers {
        if let Some(mask) = overflow_mask(canvas, clipper, visual_rect_for(clipper, offset)) {
            canvas.push_mask(mask);
            pushed_masks += 1;
        }
    }
    let opaque = canvas.opaque;
    canvas.opaque &= !entry.grayscale_text
        && !entry
            .clippers
            .iter()
            .any(|&(clipper, _)| scrolls_in_own_layer(canvas.scale, clipper));
    if active.len() == 1 {
        let clip = Some(active[0]);
        if entry.layout.creates_stacking_context {
            paint_context(
                canvas,
                entry.layout,
                images,
                prose_selections,
                clip,
                entry.ancestor_offset,
                skip,
            );
        } else {
            paint_non_context_subtree(
                canvas,
                entry.layout,
                &Pass::ALL,
                images,
                prose_selections,
                clip,
                entry.ancestor_offset,
                skip,
            );
        }
    } else if entry.layout.creates_stacking_context {
        paint_context_multi(
            canvas,
            entry.layout,
            images,
            prose_selections,
            active,
            entry.ancestor_offset,
            skip,
        );
    } else {
        paint_non_context_subtree_multi(
            canvas,
            entry.layout,
            &Pass::ALL,
            images,
            prose_selections,
            active,
            entry.ancestor_offset,
            skip,
        );
    }
    canvas.opaque = opaque;
    for _ in 0..pushed_masks {
        canvas.pop_mask();
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_flow_multi(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    passes: &[Pass],
    images: &[ImageLayer],
    prose_selections: &[ProseSpan],
    clips: &[Rect],
    offset: (f32, f32),
    skip: &mut Option<OcclusionSkip<'_>>,
) {
    if clips.is_empty() {
        return;
    }
    let inside = layout_box.inside(offset);
    for &pass in passes {
        if pass == Pass::Lines && skip.is_none() {
            let box_selections = prose_selections_for_box(layout_box, prose_selections);
            for &clip in clips {
                paint_inline_fragments(canvas, layout_box, images, Some(clip), inside);
                paint_box_text(canvas, layout_box, Some(clip), offset, &box_selections);
            }
        }
        for (child, passes) in in_flow(layout_box, pass) {
            paint_non_context_subtree_multi(
                canvas,
                child,
                passes,
                images,
                prose_selections,
                clips,
                inside,
                skip,
            );
        }
    }
}

// the boxes in flow in another that one of its passes paints, and those of their own it takes
fn in_flow(
    layout_box: &LayoutBox,
    pass: Pass,
) -> impl Iterator<Item = (&LayoutBox, &'static [Pass])> {
    layout_box.children.iter().filter_map(move |child| {
        if child.creates_stacking_context || child.inline || child.paints_positioned() {
            return None;
        }
        let passes = child.passes_in(layout_box, pass);
        (!passes.is_empty()).then_some((&**child, passes))
    })
}

#[allow(clippy::too_many_arguments)]
fn paint_non_context_subtree_multi(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    passes: &[Pass],
    images: &[ImageLayer],
    prose_selections: &[ProseSpan],
    clips: &[Rect],
    ancestor_offset: Around,
    skip: &mut Option<OcclusionSkip<'_>>,
) {
    if let Some(guard) = *skip {
        let ptr = layout_box as *const LayoutBox;
        if ptr == guard.target {
            *skip = None;
        } else if !guard.path.contains(&ptr) {
            return;
        }
    }
    let active = narrow_clips(layout_box, ancestor_offset, clips);
    match active.as_slice() {
        [] => return,
        [only] => {
            paint_non_context_subtree(
                canvas,
                layout_box,
                passes,
                images,
                prose_selections,
                Some(*only),
                ancestor_offset,
                skip,
            );
            return;
        }
        _ => {}
    }
    let offset = visual_offset_for(layout_box, ancestor_offset);
    let rect = visual_rect_for(layout_box, ancestor_offset);
    let pushed_clip = if skip.is_none()
        && let Some(region) = &layout_box.clip_path
    {
        if region.is_empty() {
            return;
        }
        canvas.push_clip_path(region, (rect.x, rect.y));
        true
    } else {
        false
    };
    if skip.is_none() && passes.contains(&Pass::Blocks) {
        paint_box_surface_multi(
            canvas,
            layout_box,
            images,
            active.as_slice(),
            offset,
            rect,
            layout_box.opacity,
        );
    }
    let content_clips = if layout_box.overflow.clips() || layout_box.is_document() {
        intersect_clips(
            active.as_slice(),
            translate_rect(overflow_clip_rect(layout_box), offset),
        )
    } else {
        active
    };
    let mask = overflow_mask(canvas, layout_box, rect);
    if let Some(mask) = mask {
        canvas.push_mask(mask);
    }
    let opaque = canvas.opaque;
    canvas.opaque &= !scrolls_in_own_layer(canvas.scale, layout_box)
        && !floats_in_own_layer(canvas.scale, layout_box);
    paint_flow_multi(
        canvas,
        layout_box,
        passes,
        images,
        prose_selections,
        content_clips.as_slice(),
        offset,
        skip,
    );
    canvas.opaque = opaque;
    if mask.is_some() {
        canvas.pop_mask();
    }
    if skip.is_none() && passes.contains(&Pass::Lines) {
        for &clip in active.as_slice() {
            paint_scrollbars(
                canvas,
                layout_box,
                images,
                (offset, layout_box.opacity),
                Some(clip),
            );
            paint_outline(canvas, layout_box, rect, layout_box.opacity, Some(clip));
        }
    }
    if pushed_clip {
        canvas.pop_mask();
    }
}

pub(crate) fn canvas_color(document: &LayoutDocument) -> [u8; 3] {
    let base = document.canvas_base;
    let Some(color) = canvas_background(&document.root).map(|root| root.background) else {
        return [base.red, base.green, base.blue];
    };
    let over = |channel: u8, behind: u8| {
        let alpha = u32::from(color.alpha);
        ((u32::from(channel) * alpha + u32::from(behind) * (255 - alpha)) / 255) as u8
    };
    [
        over(color.red, base.red),
        over(color.green, base.green),
        over(color.blue, base.blue),
    ]
}

// the background of the page covers the whole canvas: its images are laid out in the box of the
// root element and repeat from there
fn paint_canvas_background(
    canvas: &mut Canvas,
    document: &LayoutDocument,
    images: &[ImageLayer],
    clips: &[Rect],
) {
    let root = &document.root;
    let Some(source) = canvas_background(root) else {
        return;
    };
    let view = Shape::square(standing::whole_view(document));
    if source.background.alpha > 0 {
        let color = source.background.scale_alpha(source.opacity);
        canvas.fill_shape_multi(view, &Paint::Solid(color), clips);
    }
    if source.backgrounds.is_empty() {
        return;
    }
    let (rect, border) = canvas_images_area(root, source);
    let outer = Shape::square(canvas.snap_rect(rect));
    paint_layers_multi(
        canvas,
        &source.backgrounds,
        source,
        images,
        outer.inset(border),
        outer,
        Some(view),
        source.opacity,
        clips,
    );
}

// the box of the root element and its borders, by which those images are laid out
fn canvas_images_area(root: &LayoutBox, source: &LayoutBox) -> (Rect, ResolvedEdges) {
    let html = root.children.iter().find(|child| child.tag == "html");
    html.map_or((source.rect, source.border.widths), |html| {
        let inside = root.inside(visual_offset_for(root, Around::NOTHING));
        (visual_rect_for(html, inside), html.border.widths)
    })
}

// where each of them has its first tile
fn canvas_image_tiles(document: &LayoutDocument, canvases: &[ImageLayer]) -> Vec<Rect> {
    let Some(source) = canvas_background(&document.root) else {
        return Vec::new();
    };
    let (rect, border) = canvas_images_area(&document.root, source);
    let outer = Shape::square(rect);
    let tile = |layer: &BackgroundLayer| {
        let (area, _) = layer_areas(layer, outer, outer.inset(border), &source.border);
        let mut images = canvases.iter().chain(&document.images);
        let image = match layer.image {
            LayerImage::Url(asked) => images
                .find(|image| image.background == Some(asked) && image.node == source.node)
                .map(|image| &*image.image),
            _ => None,
        };
        background_placement(shape_rect(area), image, layer, source.font_size)
    };
    source.backgrounds.iter().map(tile).collect()
}

pub(crate) fn canvas_background(root: &LayoutBox) -> Option<&LayoutBox> {
    let mut candidates = Vec::new();
    collect_root_boxes(root, 0, &mut candidates);
    candidates
        .into_iter()
        .find(|layout_box| layout_box.background.alpha > 0 || !layout_box.backgrounds.is_empty())
}

fn collect_root_boxes<'a>(
    layout_box: &'a LayoutBox,
    depth: usize,
    output: &mut Vec<&'a LayoutBox>,
) {
    if depth > 2 {
        return;
    }
    if matches!(layout_box.tag.as_str(), "html" | "body") {
        output.push(layout_box);
    }
    for child in &layout_box.children {
        collect_root_boxes(child, depth + 1, output);
    }
}

fn intersect_clip(parent: Option<Rect>, rect: Rect) -> Option<Rect> {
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

fn fill_rect_optional(
    canvas: &mut Canvas,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    color: Color,
    clip: Option<Rect>,
) {
    if let Some(clip) = clip {
        canvas.fill_rect_clipped(x, y, width, height, color, clip);
    } else {
        canvas.fill_rect(x, y, width, height, color);
    }
}

fn paint_box(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    prose_selections: &[ProseSpan],
    clip: Option<Rect>,
    ancestor_offset: Around,
) {
    paint_context(
        canvas,
        layout_box,
        images,
        prose_selections,
        clip,
        ancestor_offset,
        &mut None,
    );
}

fn paint_context(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    prose_selections: &[ProseSpan],
    clip: Option<Rect>,
    ancestor_offset: Around,
    skip: &mut Option<OcclusionSkip<'_>>,
) {
    if let Some(guard) = *skip {
        let ptr = layout_box as *const LayoutBox;
        if ptr == guard.target {
            *skip = None;
        } else if !guard.path.contains(&ptr) {
            return;
        }
    }
    let opacity = layout_box.opacity;
    if opacity <= 0.0 || misses(layout_box, ancestor_offset, clip) || crate::stack::is_low() {
        return;
    }
    if layout_box.preserve_3d {
        paint_3d_context(
            canvas,
            layout_box,
            images,
            prose_selections,
            clip,
            ancestor_offset,
        );
        return;
    }
    if layout_box.backface_hidden
        && layout_box
            .transform
            .as_deref()
            .is_some_and(|t| t.shows_back())
    {
        return;
    }
    if let Some(transform) = layout_box.transform.as_deref()
        && !transform.leaves_plane_in_place()
    {
        let rect = visual_rect_for(layout_box, ancestor_offset);
        let full = transform.about(rect.x, rect.y);
        // an svg leaf that only moves draws its vectors at the fractional spot, as skia's matrix
        // places them, instead of resampling a layer
        if let Some(translation) = full.translation().filter(|_| {
            layout_box.svg.is_some()
                && layout_box.children.is_empty()
                && layout_box.filters.own().is_empty()
                && layout_box.filters.backdrop().is_empty()
                && !layout_box.has_backdrop_filter
                && layout_box.mix_blend_mode == BlendMode::Normal
                && !layout_box.has_blend_descendant
        }) {
            let device = (translation.0 * canvas.scale, translation.1 * canvas.scale);
            let whole = (device.0.round(), device.1.round());
            let moved = (whole.0 / canvas.scale, whole.1 / canvas.scale);
            let saved = (canvas.shift, canvas.nudge);
            canvas.shift = (saved.0.0 - moved.0, saved.0.1 - moved.1);
            canvas.nudge = (
                saved.1.0 + device.0 - whole.0,
                saved.1.1 + device.1 - whole.1,
            );
            paint_context_contents(
                canvas,
                layout_box,
                ContextPaint {
                    images,
                    prose_selections,
                    clip: clip.map(|clip| Rect {
                        x: clip.x - moved.0,
                        y: clip.y - moved.1,
                        ..clip
                    }),
                    ancestor_offset,
                    opacity,
                    skip_mask: false,
                },
                &mut None,
            );
            (canvas.shift, canvas.nudge) = saved;
            return;
        }
        // what is only scaled and moved is drawn where it shows at the size it shows at, as a layer
        // of it would be blurred between two pixels. one in motion has that, so it moves evenly
        if layout_box.text_layer != TextLayer::Moving
            && let Some(change) = transform.even_scale()
        {
            canvas.within(rect, change, clip, |canvas, clip| {
                paint_context_in_place(
                    canvas,
                    layout_box,
                    images,
                    prose_selections,
                    clip,
                    ancestor_offset,
                    &mut None,
                );
            });
            return;
        }
        let bounds = subtree_bounds(layout_box, ancestor_offset);
        let spread = crate::filter::reach(layout_box.filters.own());
        // what is turned falls between the pixels, so it is drawn finer first while it stands still
        let still = layout_box.text_layer != TextLayer::Moving;
        let detail = if still && !full.keeps_axes() {
            2.0
        } else {
            1.0
        };
        let layer = canvas.transformed_layer(bounds, &full, clip, spread, detail);
        let Some(mut layer) = layer else {
            return;
        };
        if skip.is_none() && !layout_box.filters.backdrop().is_empty() {
            paint_transformed_backdrop(canvas, &mut layer.canvas, layout_box, images, rect, &full);
        }
        paint_context_contents(
            &mut layer.canvas,
            layout_box,
            ContextPaint {
                images,
                prose_selections,
                clip: layer.clip,
                ancestor_offset,
                opacity: 1.0,
                skip_mask: false,
            },
            &mut None,
        );
        // the filter acts in the box's own space, before the transform
        filter_layer(&mut layer.canvas, layout_box.filters.own());
        if layout_box.mix_blend_mode != BlendMode::Normal {
            canvas.composite_transformed_blended(
                layer,
                &full,
                clip,
                opacity,
                layout_box.mix_blend_mode,
            );
        } else {
            canvas.composite_transformed(layer, &full, clip, opacity);
        }
        return;
    }
    paint_context_in_place(
        canvas,
        layout_box,
        images,
        prose_selections,
        clip,
        ancestor_offset,
        skip,
    );
}

// the same once the canvas measures as the box does, whatever its transform
fn paint_context_in_place(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    prose_selections: &[ProseSpan],
    clip: Option<Rect>,
    ancestor_offset: Around,
    skip: &mut Option<OcclusionSkip<'_>>,
) {
    let opacity = layout_box.opacity;
    let has_backdrop = !layout_box.filters.backdrop().is_empty();
    let needs_own_filter = !layout_box.filters.own().is_empty();
    let needs_blend = layout_box.mix_blend_mode != BlendMode::Normal;
    let needs_isolation = layout_box.creates_stacking_context
        && layout_box.has_blend_descendant
        && !layout_box.is_document();
    // filter effects 2 backdrop root triggers isolate descendant backdrop-filter readback
    let needs_backdrop_isolation = !layout_box.is_document()
        && (opacity < 1.0
            || needs_own_filter
            || has_backdrop
            || needs_blend
            || layout_box.clip_path.is_some()
            || !layout_box.masks.is_empty())
        && has_backdrop_descendant(layout_box);
    let needs_group_mask = !layout_box.masks.is_empty()
        && !layout_box.children.is_empty()
        && !needs_own_filter
        && skip.is_none();
    let needs_group_layer = needs_blend
        || needs_isolation
        || needs_backdrop_isolation
        || needs_group_mask
        || (opacity < 1.0 && !fades_without_layer(layout_box));
    let rect = visual_rect_for(layout_box, ancestor_offset);
    let backdrop_for_layer = if skip.is_none() && has_backdrop {
        if needs_own_filter || needs_group_layer {
            DeviceBounds::of(canvas, rect, None)
                .and_then(|all| capture_backdrop_layer(canvas, layout_box, images, (rect, all)))
        } else {
            paint_backdrop(canvas, layout_box, images, rect, clip, opacity);
            None
        }
    } else {
        None
    };
    if needs_own_filter {
        paint_filtered(
            canvas,
            layout_box.filters.own(),
            (subtree_bounds(layout_box, ancestor_offset), clip),
            opacity,
            layout_box.mix_blend_mode,
            |layer| {
                if let Some(backdrop) = backdrop_for_layer {
                    if let Some(shown) = DeviceBounds::of(layer, rect, None) {
                        layer.composite(backdrop, shown, 1.0);
                    } else {
                        recycle_layer(backdrop.pixels);
                    }
                }
                paint_context_contents(
                    layer,
                    layout_box,
                    ContextPaint {
                        images,
                        prose_selections,
                        clip: None,
                        ancestor_offset,
                        opacity: 1.0,
                        skip_mask: false,
                    },
                    &mut None,
                );
            },
        );
        return;
    }
    // group opacity, mix-blend-mode, group masks, and isolated stacking/backdrop contexts paint into a layer first
    if needs_group_layer {
        // the layer spans the whole subtree whatever the clip, so where its pixels land never
        // depends on how much of it a frame repaints
        let subtree = subtree_bounds(layout_box, ancestor_offset);
        let (Some(whole), Some(bounds)) = (
            DeviceBounds::of(canvas, subtree, None),
            DeviceBounds::of(canvas, subtree, clip),
        ) else {
            if let Some(backdrop) = backdrop_for_layer {
                recycle_layer(backdrop.pixels);
            }
            return;
        };
        // a backdrop filter in it reads around what is shown
        let shown = if has_backdrop_descendant(layout_box) {
            whole
        } else {
            bounds
        };
        let mut layer = canvas.layer_shown_in(whole, shown);
        if let Some(backdrop) = backdrop_for_layer {
            if let Some(shown) = DeviceBounds::of(&layer, rect, None) {
                layer.composite(backdrop, shown, 1.0);
            } else {
                recycle_layer(backdrop.pixels);
            }
        }
        paint_context_contents(
            &mut layer,
            layout_box,
            ContextPaint {
                images,
                prose_selections,
                clip,
                ancestor_offset,
                opacity: 1.0,
                skip_mask: needs_group_mask,
            },
            &mut None,
        );
        if needs_group_mask {
            let bounds_rect = layer.mask_bounds_rect(layout_box, rect);
            let mask = layer.build_image_mask(layout_box, images, rect, bounds_rect);
            apply_mask_to_canvas(&mut layer, &mask);
        }
        if needs_blend {
            canvas.composite_blended(layer, bounds, opacity, layout_box.mix_blend_mode);
        } else {
            canvas.composite(layer, bounds, opacity);
        }
        return;
    }
    paint_context_contents(
        canvas,
        layout_box,
        ContextPaint {
            images,
            prose_selections,
            clip,
            ancestor_offset,
            opacity,
            skip_mask: false,
        },
        skip,
    );
}

fn paint_3d_context(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    prose_selections: &[ProseSpan],
    clip: Option<Rect>,
    ancestor_offset: Around,
) {
    let planes = collect_3d_planes(layout_box, ancestor_offset);
    for plane in planes {
        if plane.backface_hidden && plane.matrix.shows_back() {
            continue;
        }
        if plane.matrix.is_identity()
            && plane.layout.filters.own().is_empty()
            && plane.layout.mix_blend_mode == BlendMode::Normal
            && !plane.layout.has_blend_descendant
            && (plane.opacity >= 1.0 || fades_without_layer(plane.layout))
        {
            if plane.own_surface_only {
                paint_3d_own_surface(
                    canvas,
                    plane.layout,
                    images,
                    prose_selections,
                    clip,
                    plane.ancestor_offset,
                    plane.opacity,
                );
            } else {
                paint_context_contents(
                    canvas,
                    plane.layout,
                    ContextPaint {
                        images,
                        prose_selections,
                        clip,
                        ancestor_offset: plane.ancestor_offset,
                        opacity: plane.opacity,
                        skip_mask: false,
                    },
                    &mut None,
                );
            }
            continue;
        }
        let bounds = if plane.own_surface_only {
            own_surface_extent(plane.layout, plane.ancestor_offset).0
        } else {
            subtree_bounds(plane.layout, plane.ancestor_offset)
        };
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            continue;
        }
        let spread = crate::filter::reach(plane.layout.filters.own());
        let Some(mut layer) = canvas.transformed_layer(bounds, &plane.matrix, clip, spread, 1.0)
        else {
            continue;
        };
        if plane.own_surface_only {
            paint_3d_own_surface(
                &mut layer.canvas,
                plane.layout,
                images,
                prose_selections,
                layer.clip,
                plane.ancestor_offset,
                1.0,
            );
        } else {
            paint_context_contents(
                &mut layer.canvas,
                plane.layout,
                ContextPaint {
                    images,
                    prose_selections,
                    clip: layer.clip,
                    ancestor_offset: plane.ancestor_offset,
                    opacity: 1.0,
                    skip_mask: false,
                },
                &mut None,
            );
        }
        filter_layer(&mut layer.canvas, plane.layout.filters.own());
        if plane.layout.mix_blend_mode != BlendMode::Normal {
            canvas.composite_transformed_blended(
                layer,
                &plane.matrix,
                clip,
                plane.opacity,
                plane.layout.mix_blend_mode,
            );
        } else {
            canvas.composite_transformed(layer, &plane.matrix, clip, plane.opacity);
        }
    }
}

fn paint_3d_own_surface(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    prose_selections: &[ProseSpan],
    clip: Option<Rect>,
    ancestor_offset: Around,
    opacity: f32,
) {
    let offset = visual_offset_for(layout_box, ancestor_offset);
    let rect = visual_rect_for(layout_box, ancestor_offset);
    let inside = layout_box.inside(offset);
    let content_clip = paint_box_surface(canvas, layout_box, images, clip, offset, rect, opacity);
    paint_inline_fragments(canvas, layout_box, images, content_clip, inside);
    paint_box_text(
        canvas,
        layout_box,
        content_clip,
        offset,
        &prose_selections_for_box(layout_box, prose_selections),
    );
    paint_outline(canvas, layout_box, rect, opacity, clip);
}

// a subtree whose ink lies outside the clip paints nothing a repaint keeps
fn misses(layout_box: &LayoutBox, ancestor_offset: Around, clip: Option<Rect>) -> bool {
    clip.zip(ink(layout_box, ancestor_offset))
        .is_some_and(|(clip, ink)| intersect_clip(Some(clip), ink).is_none())
}

fn filter_layer(layer: &mut Canvas, filters: &[crate::filter::Filter]) {
    let size = (layer.width as usize, layer.height as usize);
    crate::filter::apply_to_layer(filters, &mut layer.pixels, size, layer.scale, false);
}

// paints into a layer that leaves the filter room to spread, filters it, and draws it inside
// the clip; `bounds` is everything the paint and its filter can cover
fn paint_filtered(
    canvas: &mut Canvas,
    filters: &[crate::filter::Filter],
    (bounds, clip): (Rect, Option<Rect>),
    opacity: f32,
    mode: BlendMode,
    paint: impl FnOnce(&mut Canvas),
) {
    // what lies past the surface only matters as far as the filter reaches into it; the clip
    // leaves the layer whole, so its pixels land the same however much a frame repaints
    let Some(area) = intersect_clip(
        Some(outset_rect(canvas.extent(), crate::filter::reach(filters))),
        bounds,
    ) else {
        return;
    };
    let mut layer = canvas.aligned_layer(area);
    paint(&mut layer);
    filter_layer(&mut layer, filters);
    match DeviceBounds::of(canvas, layer.extent(), clip) {
        Some(shown) if mode != BlendMode::Normal => {
            canvas.composite_blended(layer, shown, opacity, mode);
        }
        Some(shown) => canvas.composite(layer, shown, opacity),
        None => recycle_layer(layer.pixels),
    }
}

// backdrop-filter redraws what the surface already holds behind the border box, filtered and
// cut to the rounded box, clip-path, and masks before the box paints; chromium reads the
// backdrop past the edges of the box as if mirrored there
fn clip_backdrop_layer(
    layer: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    rect: Rect,
) {
    let shape = layer.device_shape(Shape::from_rect(layer.snap_rect(rect), layout_box.radii));
    let has_clip_or_mask = layout_box.clip_path.is_some() || !layout_box.masks.is_empty();
    if let Some(region) = &layout_box.clip_path {
        layer.push_clip_path(region, (rect.x, rect.y));
    }
    if !layout_box.masks.is_empty() {
        layer.push_image_mask(layout_box, images, rect);
    }
    let row_bytes = layer.width as usize * 4;
    let width = layer.width;
    let height = layer.height;
    for row in 0..height {
        let row_start = row as usize * row_bytes;
        for col in 0..width {
            let center = (col as f32 + 0.5, row as f32 + 0.5);
            let mut coverage = shape.coverage(center);
            if has_clip_or_mask && coverage > 0.0 {
                coverage *= layer.mask_at(col, row);
            }
            if coverage < 1.0 {
                let start = row_start + col as usize * 4;
                for value in &mut layer.pixels[start..start + 4] {
                    *value = (f32::from(*value) * coverage).round() as u8;
                }
            }
        }
    }
    if !layout_box.masks.is_empty() {
        layer.pop_mask();
    }
    if layout_box.clip_path.is_some() {
        layer.pop_mask();
    }
}

#[cfg_attr(debug_assertions, inline(never))]
// the filtered backdrop of a box, right at least within the bounds that will show
fn capture_backdrop_layer(
    canvas: &Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    (rect, shown): (Rect, DeviceBounds),
) -> Option<Canvas> {
    let filters = layout_box.filters.backdrop();
    if filters.is_empty() {
        return None;
    }
    if layout_box
        .clip_path
        .as_ref()
        .is_some_and(|region| region.is_empty())
    {
        return None;
    }
    let whole = DeviceBounds::of(canvas, rect, None)?;
    // a pixel shows only what lies within the filters' reach of it
    let reach = (crate::filter::reach(filters) * canvas.scale).ceil() as u32 + 1;
    let input = DeviceBounds {
        left: whole.left.max(shown.left.saturating_sub(reach)),
        top: whole.top.max(shown.top.saturating_sub(reach)),
        right: whole.right.min(shown.right.saturating_add(reach)),
        bottom: whole.bottom.min(shown.bottom.saturating_add(reach)),
    };
    if input.left >= input.right || input.top >= input.bottom {
        return None;
    }
    let mut layer = canvas.layer(input);
    let row_bytes = layer.width as usize * 4;
    let stride = canvas.width as usize * 4;
    for (row, target) in layer.pixels.chunks_exact_mut(row_bytes).enumerate() {
        let start = (input.top as usize + row) * stride + input.left as usize * 4;
        target.copy_from_slice(&canvas.pixels[start..start + row_bytes]);
    }
    let size = (layer.width as usize, layer.height as usize);
    crate::filter::apply_to_layer(filters, &mut layer.pixels, size, canvas.scale, true);
    let shape = canvas.device_shape(Shape::from_rect(canvas.snap_rect(rect), layout_box.radii));
    let has_clip_or_mask = layout_box.clip_path.is_some() || !layout_box.masks.is_empty();
    if let Some(region) = &layout_box.clip_path {
        layer.push_clip_path(region, (rect.x, rect.y));
    }
    if !layout_box.masks.is_empty() {
        layer.push_image_mask(layout_box, images, rect);
    }
    for row in 0..layer.height {
        let row_start = row as usize * row_bytes;
        let inside = match has_clip_or_mask {
            true => 0..0,
            false => shape.whole_run((input.top + row) as f32 + 0.5, input.left..input.right),
        };
        for col in 0..layer.width {
            if inside.contains(&(input.left + col)) {
                continue;
            }
            let center = (
                (input.left + col) as f32 + 0.5,
                (input.top + row) as f32 + 0.5,
            );
            let mut coverage = shape.coverage(center);
            if has_clip_or_mask && coverage > 0.0 {
                coverage *= layer.mask_at(col, row);
            }
            if coverage < 1.0 {
                let start = row_start + col as usize * 4;
                for value in &mut layer.pixels[start..start + 4] {
                    *value = (f32::from(*value) * coverage).round() as u8;
                }
            }
        }
    }
    if !layout_box.masks.is_empty() {
        layer.pop_mask();
    }
    if layout_box.clip_path.is_some() {
        layer.pop_mask();
    }
    Some(layer)
}

#[cfg_attr(debug_assertions, inline(never))]
fn paint_transformed_backdrop(
    canvas: &Canvas,
    layer: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    rect: Rect,
    full: &crate::transform::Matrix,
) {
    let filters = layout_box.filters.backdrop();
    if filters.is_empty()
        || rect.width <= 0.0
        || rect.height <= 0.0
        || canvas.width == 0
        || canvas.height == 0
        || layout_box
            .clip_path
            .as_ref()
            .is_some_and(|region| region.is_empty())
    {
        return;
    }
    let mut backdrop = Canvas::transparent(rect, layer.scale);
    let max_u = canvas.width.saturating_sub(1) as f32;
    let max_v = canvas.height.saturating_sub(1) as f32;
    let row_bytes = backdrop.width as usize * 4;
    for py in 0..backdrop.height {
        let local_y = (py as f32 + 0.5) / backdrop.scale + backdrop.shift.1;
        let row_start = py as usize * row_bytes;
        for px in 0..backdrop.width {
            let local_x = (px as f32 + 0.5) / backdrop.scale + backdrop.shift.0;
            let Some((cx, cy)) = full.map_point(local_x, local_y) else {
                continue;
            };
            let u = ((cx - canvas.shift.0) * canvas.scale - 0.5).clamp(0.0, max_u);
            let v = ((cy - canvas.shift.1) * canvas.scale - 0.5).clamp(0.0, max_v);
            let sample = canvas.sample_premultiplied(u, v);
            let start = row_start + px as usize * 4;
            backdrop.pixels[start] = sample[0].round().clamp(0.0, 255.0) as u8;
            backdrop.pixels[start + 1] = sample[1].round().clamp(0.0, 255.0) as u8;
            backdrop.pixels[start + 2] = sample[2].round().clamp(0.0, 255.0) as u8;
            backdrop.pixels[start + 3] = sample[3].round().clamp(0.0, 255.0) as u8;
        }
    }
    let size = (backdrop.width as usize, backdrop.height as usize);
    crate::filter::apply_to_layer(filters, &mut backdrop.pixels, size, backdrop.scale, true);
    clip_backdrop_layer(&mut backdrop, layout_box, images, rect);
    if let Some(shown) = DeviceBounds::of(layer, rect, None) {
        layer.composite(backdrop, shown, 1.0);
    } else {
        recycle_layer(backdrop.pixels);
    }
}

fn paint_backdrop(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    rect: Rect,
    clip: Option<Rect>,
    opacity: f32,
) {
    let Some(shown) = DeviceBounds::of(canvas, rect, clip) else {
        return;
    };
    let Some(layer) = capture_backdrop_layer(canvas, layout_box, images, (rect, shown)) else {
        return;
    };
    canvas.composite(layer, shown, opacity);
}

struct ContextPaint<'a> {
    images: &'a [ImageLayer],
    prose_selections: &'a [ProseSpan],
    clip: Option<Rect>,
    ancestor_offset: Around,
    // the opacity this box's own surface paints with; a group layer applies it later
    opacity: f32,
    // true when the enclosing group layer applies layout_box.masks after compositing children
    skip_mask: bool,
}

fn paint_context_contents(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    paint: ContextPaint<'_>,
    skip: &mut Option<OcclusionSkip<'_>>,
) {
    let ContextPaint {
        images,
        prose_selections,
        clip,
        ancestor_offset,
        opacity,
        skip_mask,
    } = paint;
    let offset = visual_offset_for(layout_box, ancestor_offset);
    let rect = visual_rect_for(layout_box, ancestor_offset);
    let skipping_own = skip.is_some();
    let apply_inline_mask = !skip_mask && !layout_box.masks.is_empty();
    let content_clip = if skipping_own {
        if layout_box.overflow.clips() || layout_box.is_document() {
            Some(
                intersect_clip(clip, translate_rect(overflow_clip_rect(layout_box), offset))
                    .unwrap_or_default(),
            )
        } else {
            clip
        }
    } else {
        // a clip-path cuts everything the box paints, its shadow and outline included
        if let Some(region) = &layout_box.clip_path {
            if region.is_empty() {
                return;
            }
            canvas.push_clip_path(region, (rect.x, rect.y));
        }
        if apply_inline_mask {
            canvas.push_image_mask(layout_box, images, rect);
        }
        paint_box_surface(canvas, layout_box, images, clip, offset, rect, opacity)
    };
    let mask = overflow_mask(canvas, layout_box, rect);
    if let Some(mask) = mask {
        canvas.push_mask(mask);
    }
    let opaque = canvas.opaque;
    canvas.opaque &= !scrolls_in_own_layer(canvas.scale, layout_box)
        && !floats_in_own_layer(canvas.scale, layout_box);
    let mut contexts = stacking_context_entries(layout_box, clip, ancestor_offset);
    order_for_paint(layout_box, &mut contexts);
    for entry in contexts.iter().filter(|entry| entry.z_index < 0) {
        paint_context_entry(canvas, entry, images, prose_selections, skip);
    }
    paint_flow(
        canvas,
        layout_box,
        &Pass::ALL,
        images,
        prose_selections,
        content_clip,
        offset,
        skip,
    );
    for entry in contexts.iter().filter(|entry| entry.z_index >= 0) {
        paint_context_entry(canvas, entry, images, prose_selections, skip);
    }
    canvas.opaque = opaque;
    if mask.is_some() {
        canvas.pop_mask();
    }
    if skip.is_none() {
        paint_scrollbars(canvas, layout_box, images, (offset, opacity), clip);
        paint_outline(canvas, layout_box, rect, opacity, clip);
    }
    if !skipping_own {
        if apply_inline_mask {
            canvas.pop_mask();
        }
        if layout_box.clip_path.is_some() {
            canvas.pop_mask();
        }
    }
}

fn order_for_paint(parent: &LayoutBox, entries: &mut [StackingContextEntry<'_>]) {
    entries.sort_by_key(|entry| (top_layer_order(entry.layout), entry.z_index, entry.order));
    let Some(first) = entries.iter().position(|entry| {
        entry.layout.stands_in_viewport() || (parent.has_sticky && entry.layout.moves_with_scroll())
    }) else {
        return;
    };
    if first + 1 == entries.len() {
        return;
    }
    let span = user_scroll_span(parent);
    let mut unbounded = false;
    let mut clipped = ClipList::default();
    let mut surface = None;
    for entry in &mut entries[first..] {
        let node = entry.layout;
        if !node.visible {
            continue;
        }
        let rect = visual_rect_for(node, entry.ancestor_offset);
        if node.stands_in_viewport() || node.moves_with_scroll() {
            // include the whole scroll path so text smoothing stays stable while scrolling
            if !unbounded {
                if clipped.count == ClipList::MAX {
                    unbounded = true;
                } else if node.stands_in_viewport() {
                    clipped.push(Rect {
                        x: rect.x + span.x.0 - parent.scroll_offset.0,
                        y: rect.y + span.y.0 - parent.scroll_offset.1,
                        width: rect.width + span.x.1 - span.x.0,
                        height: rect.height + span.y.1 - span.y.0,
                    });
                } else if let Some(&(clipper, offset)) = entry.clippers.last() {
                    clipped.push(visual_rect_for(clipper, offset));
                } else {
                    unbounded = true;
                }
            }
            surface = None;
            continue;
        }
        if separate_surface(node) {
            surface = None;
            continue;
        }
        if let Some((bounds, gray)) = surface
            && contains_rect(bounds, rect)
        {
            entry.grayscale_text = gray;
            continue;
        }
        if !unbounded
            && !clipped
                .as_slice()
                .iter()
                .any(|clip| intersect_clip(Some(*clip), rect).is_some())
        {
            continue;
        }
        let opaque = |b: &LayoutBox| {
            b.background.alpha == 255 && !b.background_clip_text && b.opacity == 1.0 && b.visible
        };
        let covered = opaque(node)
            || (node.text.is_empty()
                && matches!(node.children.as_slice(), [child] if opaque(child)
            && !child.paints_positioned() && contains_rect(visual_rect_for(child, node.inside(visual_offset_for(node, entry.ancestor_offset))), rect)));
        entry.grayscale_text = !covered;
        surface = (covered || !node.text.is_empty()).then_some((rect, entry.grayscale_text));
    }
}

fn scrolls_in_own_layer(scale: f32, layout_box: &LayoutBox) -> bool {
    scale >= 1.5
        && !layout_box.is_document()
        && layout_box.background.alpha < 255
        && user_scroll_span(layout_box) != ScrollSpan::default()
        && !text_has_backing(layout_box, None, Around::NOTHING, (scale, false))
}

fn separate_surface(layout_box: &LayoutBox) -> bool {
    layout_box.text_layer != TextLayer::Inherited
        || layout_box.moves_with_scroll()
        || layout_box.top_layer
        || layout_box.position == Position::Fixed
}

fn has_rounded_corners(layout_box: &LayoutBox) -> bool {
    layout_box.radii.iter().any(|(x, y)| *x > 0.0 && *y > 0.0)
}

// subpixel blending needs a known background behind all text on the same surface. behind the
// inside of a box with round corners there is one too
fn text_has_backing(
    layout_box: &LayoutBox,
    backing: Option<Rect>,
    parent: Around,
    (scale, round): (f32, bool),
) -> bool {
    if crate::stack::is_low() {
        return false;
    }
    let offset = visual_offset_for(layout_box, parent);
    let backing = if layout_box.background.alpha == 255
        && !layout_box.background_clip_text
        && (round || !has_rounded_corners(layout_box))
        && layout_box.opacity == 1.0
    {
        let widest = (layout_box.radii.iter()).fold(0.0_f32, |all, (x, y)| all.max(x.min(*y)));
        // how far the corner of a square in the curve is from the one around it
        let corner = widest * (1.0 - std::f32::consts::FRAC_1_SQRT_2);
        let rect = translate_rect(layout_box.rect, offset);
        Some(outset_rect(rect, -corner))
    } else {
        backing
    };
    let inside = layout_box.inside(offset);
    if layout_box.visible
        && layout_box.text.iter().any(|run| {
            if run.color.alpha == 0 || run.text.trim().is_empty() {
                return false;
            }
            let Some(rect) = backing else {
                return true;
            };
            let left = run.x + inside.0;
            let top = run.y + inside.1;
            (rect.x * scale).round() > (left * scale).floor()
                || ((rect.x + rect.width) * scale).round() < ((left + run.width) * scale).ceil()
                || (rect.y * scale).round() > (top * scale).floor()
                || ((rect.y + rect.height) * scale).round() < ((top + run.font_size) * scale).ceil()
        })
    {
        return false;
    }
    layout_box.children.iter().all(|child| {
        separate_surface(child) || text_has_backing(child, backing, inside, (scale, round))
    })
}

fn floats_in_own_layer(scale: f32, layout_box: &LayoutBox) -> bool {
    if !separate_surface(layout_box) {
        return false;
    }
    if layout_box.text_layer == TextLayer::Moving {
        return true;
    }
    if layout_box.shadows.iter().any(|shadow| {
        !shadow.inset
            && (shadow.blur > 0.0
                || shadow.spread > 0.0
                || shadow.offset_x != 0.0
                || shadow.offset_y != 0.0)
    }) {
        return true;
    }
    if layout_box.background.alpha == 255 && has_rounded_corners(layout_box) {
        return scale >= 1.5 || layout_box.top_layer;
    }
    !text_has_backing(layout_box, None, Around::NOTHING, (scale, false))
}

fn paint_context_entry(
    canvas: &mut Canvas,
    entry: &StackingContextEntry<'_>,
    images: &[ImageLayer],
    prose_selections: &[ProseSpan],
    skip: &mut Option<OcclusionSkip<'_>>,
) {
    if canvas.leaves_out(entry.layout) {
        return;
    }
    if let Some(guard) = *skip {
        let ptr = entry.layout as *const LayoutBox;
        if ptr != guard.target && !guard.path.contains(&ptr) {
            return;
        }
    }
    let mut pushed_masks = 0usize;
    for &(clipper, offset) in &entry.clippers {
        if let Some(mask) = overflow_mask(canvas, clipper, visual_rect_for(clipper, offset)) {
            canvas.push_mask(mask);
            pushed_masks += 1;
        }
    }
    let opaque = canvas.opaque;
    canvas.opaque &= !entry.grayscale_text
        && !entry
            .clippers
            .iter()
            .any(|&(clipper, _)| scrolls_in_own_layer(canvas.scale, clipper));
    if entry.layout.creates_stacking_context {
        paint_context(
            canvas,
            entry.layout,
            images,
            prose_selections,
            entry.clip,
            entry.ancestor_offset,
            skip,
        );
    } else {
        paint_non_context_subtree(
            canvas,
            entry.layout,
            &Pass::ALL,
            images,
            prose_selections,
            entry.clip,
            entry.ancestor_offset,
            skip,
        );
    }
    canvas.opaque = opaque;
    for _ in 0..pushed_masks {
        canvas.pop_mask();
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_flow(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    passes: &[Pass],
    images: &[ImageLayer],
    prose_selections: &[ProseSpan],
    clip: Option<Rect>,
    offset: (f32, f32),
    skip: &mut Option<OcclusionSkip<'_>>,
) {
    let inside = layout_box.inside(offset);
    for &pass in passes {
        if pass == Pass::Lines && skip.is_none() {
            paint_inline_fragments(canvas, layout_box, images, clip, inside);
            let selections = prose_selections_for_box(layout_box, prose_selections);
            paint_box_text(canvas, layout_box, clip, offset, &selections);
        }
        for (child, passes) in in_flow(layout_box, pass) {
            paint_non_context_subtree(
                canvas,
                child,
                passes,
                images,
                prose_selections,
                clip,
                inside,
                skip,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_non_context_subtree(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    passes: &[Pass],
    images: &[ImageLayer],
    prose_selections: &[ProseSpan],
    clip: Option<Rect>,
    ancestor_offset: Around,
    skip: &mut Option<OcclusionSkip<'_>>,
) {
    if let Some(guard) = *skip {
        let ptr = layout_box as *const LayoutBox;
        if ptr == guard.target {
            *skip = None;
        } else if !guard.path.contains(&ptr) {
            return;
        }
    }
    if misses(layout_box, ancestor_offset, clip) {
        return;
    }
    let offset = visual_offset_for(layout_box, ancestor_offset);
    let rect = visual_rect_for(layout_box, ancestor_offset);
    let pushed_clip = if skip.is_none()
        && let Some(region) = &layout_box.clip_path
    {
        if region.is_empty() {
            return;
        }
        canvas.push_clip_path(region, (rect.x, rect.y));
        true
    } else {
        false
    };
    let content_clip = if skip.is_some() || !passes.contains(&Pass::Blocks) {
        if layout_box.overflow.clips() || layout_box.is_document() {
            Some(
                intersect_clip(clip, translate_rect(overflow_clip_rect(layout_box), offset))
                    .unwrap_or_default(),
            )
        } else {
            clip
        }
    } else {
        paint_box_surface(
            canvas,
            layout_box,
            images,
            clip,
            offset,
            rect,
            layout_box.opacity,
        )
    };
    let mask = overflow_mask(canvas, layout_box, rect);
    if let Some(mask) = mask {
        canvas.push_mask(mask);
    }
    let opaque = canvas.opaque;
    canvas.opaque &= !scrolls_in_own_layer(canvas.scale, layout_box)
        && !floats_in_own_layer(canvas.scale, layout_box);
    paint_flow(
        canvas,
        layout_box,
        passes,
        images,
        prose_selections,
        content_clip,
        offset,
        skip,
    );
    canvas.opaque = opaque;
    if mask.is_some() {
        canvas.pop_mask();
    }
    if skip.is_none() && passes.contains(&Pass::Lines) {
        paint_scrollbars(
            canvas,
            layout_box,
            images,
            (offset, layout_box.opacity),
            clip,
        );
        paint_outline(canvas, layout_box, rect, layout_box.opacity, clip);
    }
    if pushed_clip {
        canvas.pop_mask();
    }
}

fn paint_box_surface(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    clip: Option<Rect>,
    offset: (f32, f32),
    rect: Rect,
    opacity: f32,
) -> Option<Rect> {
    paint_box_surface_with_runs(
        canvas, layout_box, None, images, clip, offset, rect, opacity,
    )
}

#[allow(clippy::too_many_arguments)]
fn paint_box_surface_with_runs(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    inline_runs: Option<&[TextRun]>,
    images: &[ImageLayer],
    clip: Option<Rect>,
    offset: (f32, f32),
    rect: Rect,
    opacity: f32,
) -> Option<Rect> {
    let content_clip = if layout_box.overflow.clips() || layout_box.is_document() {
        // a clip that leaves nothing still clips, where none would let the children paint anywhere
        Some(
            intersect_clip(clip, translate_rect(overflow_clip_rect(layout_box), offset))
                .unwrap_or_default(),
        )
    } else {
        clip
    };
    // a hidden box paints nothing of its own but still clips what its children paint
    if !layout_box.visible {
        return content_clip;
    }
    let (rect, border_parts) = border_area(layout_box, rect);
    let outer = Shape::from_rect(canvas.snap_rect(rect), layout_box.radii);
    let surface = outer.inset(layout_box.border.widths);
    for shadow in layout_box
        .shadows
        .iter()
        .rev()
        .filter(|shadow| !shadow.inset)
    {
        paint_shadow(canvas, shadow, outer, surface, opacity, clip);
    }
    if layout_box.background_clip_text {
        paint_box_surface_clipped(
            canvas,
            layout_box,
            inline_runs,
            images,
            clip,
            offset,
            rect,
            opacity,
        );
    } else {
        paint_backgrounds(canvas, layout_box, images, outer, surface, opacity, clip);
    }
    match border_parts {
        Some(parts) => {
            for part in parts {
                if let Some(clip) = intersect_clip(clip, part) {
                    paint_border(
                        canvas,
                        outer,
                        surface,
                        &layout_box.border,
                        opacity,
                        Some(clip),
                    );
                }
            }
        }
        None => {
            if !paint_border_image(canvas, layout_box, images, outer, opacity, clip) {
                paint_border(canvas, outer, surface, &layout_box.border, opacity, clip);
            }
        }
    }
    if let Some(control) = layout_box.control
        && !matches!(layout_box.tag.as_str(), "audio" | "video")
    {
        let inner = Rect {
            x: surface.x,
            y: surface.y,
            width: surface.width,
            height: surface.height,
        };
        paint_control(canvas, control, inner, opacity, clip);
    }
    for shadow in layout_box
        .shadows
        .iter()
        .rev()
        .filter(|shadow| shadow.inset)
    {
        paint_shadow(canvas, shadow, outer, surface, opacity, clip);
    }
    if matches!(
        layout_box.tag.as_str(),
        "img" | "canvas" | "video" | "frame" | "iframe"
    ) && let Some(layer) = images
        .iter()
        .find(|layer| layer.background.is_none() && layer.node == layout_box.node)
    {
        // the object fits the unsnapped box, as layout places it, before its rect snaps
        let content = layout_box.replaced_content(rect);
        let fitted = replaced_placement(layout_box, content, &layer.image, canvas.scale);
        paint_image(
            canvas,
            ImageDraw {
                image: &layer.image,
                // chromium draws replaced images into their pixel-snapped rect
                placement: canvas.snap_rect(fitted),
                area: surface,
                clip: content_clip,
                opacity,
                repeat: (false, false),
                video: (layout_box.tag == "video").then_some(layout_box.node),
                nearest: layout_box.pixelated,
            },
        );
        if let Some(captions) = &layer.captions {
            let floor = caption_floor(layout_box, content);
            paint_captions(canvas, content, floor, captions, opacity, content_clip);
        }
    }
    #[cfg(feature = "media")]
    if let Some(control @ ControlPaint::Media(_)) = layout_box.control {
        let content = layout_box.replaced_content(rect);
        paint_control(canvas, control, content, opacity, content_clip);
    }
    if let Some(scene) = &layout_box.svg {
        // blink translates an svg root to its pixel-snapped border box before it paints
        paint_svg(
            canvas,
            scene,
            canvas.snap_rect(rect),
            surface,
            content_clip,
            opacity,
        );
    }
    if let Some(snapshot) = layout_box.view_transition_snapshot.as_deref() {
        paint_view_transition_snapshot(
            canvas,
            snapshot,
            surface,
            content_clip,
            opacity,
            layout_box.object_fit,
            layout_box.object_position(),
            layout_box.font_size,
        );
    }
    content_clip
}

#[cfg_attr(debug_assertions, inline(never))]
#[allow(clippy::too_many_arguments)]
fn paint_view_transition_snapshot(
    canvas: &mut Canvas,
    snapshot: &crate::dom::ViewTransitionSnapshot,
    surface: Shape,
    clip: Option<Rect>,
    opacity: f32,
    fit: ObjectFit,
    position: Option<(crate::css::Length, crate::css::Length)>,
    font_size: f32,
) {
    if snapshot.width == 0
        || snapshot.height == 0
        || surface.width <= 0.0
        || surface.height <= 0.0
        || opacity <= 0.0
        || canvas.scale <= 0.0
        || !canvas.scale.is_finite()
    {
        return;
    }
    let area = Rect {
        x: surface.x,
        y: surface.y,
        width: surface.width,
        height: surface.height,
    };
    let placed = fitted_size_placement(
        area,
        (
            snapshot.width as f32 / snapshot.scale,
            snapshot.height as f32 / snapshot.scale,
        ),
        fit,
        position,
        font_size,
    );
    if placed.width <= 0.0 || placed.height <= 0.0 {
        return;
    }
    let Some(area_clip) = intersect_clip(clip, area) else {
        return;
    };
    let Some(bounds) = intersect_clip(Some(area_clip), placed) else {
        return;
    };
    let scale = canvas.scale;
    let shift = canvas.shift;
    let left = ((bounds.x - shift.0) * scale).floor().max(0.0) as u32;
    let top = ((bounds.y - shift.1) * scale).floor().max(0.0) as u32;
    let right = ((bounds.x - shift.0 + bounds.width) * scale)
        .ceil()
        .max(0.0)
        .min(canvas.width as f32) as u32;
    let bottom = ((bounds.y - shift.1 + bounds.height) * scale)
        .ceil()
        .max(0.0)
        .min(canvas.height as f32) as u32;
    if left >= right || top >= bottom {
        return;
    }
    let device_shape = canvas.device_shape(surface);
    let rounded = !device_shape.is_square();
    let sw = snapshot.width as f32;
    let sh = snapshot.height as f32;
    let pixels = snapshot.pixels.as_slice();
    let opacity = opacity.clamp(0.0, 1.0);
    for py in top..bottom {
        let ly = (py as f32 + 0.5) / scale + shift.1;
        let v = ((ly - placed.y) / placed.height).clamp(0.0, 1.0);
        let sy = ((v * sh).floor() as u32).min(snapshot.height - 1);
        for px in left..right {
            let cov = if rounded {
                device_shape.coverage((px as f32 + 0.5, py as f32 + 0.5))
            } else {
                1.0
            };
            if cov <= 0.0 {
                continue;
            }
            let lx = (px as f32 + 0.5) / scale + shift.0;
            let u = ((lx - placed.x) / placed.width).clamp(0.0, 1.0);
            let sx = ((u * sw).floor() as u32).min(snapshot.width - 1);
            let idx = (sy as usize)
                .saturating_mul(snapshot.width as usize)
                .saturating_add(sx as usize)
                .saturating_mul(4);
            let Some(p) = pixels.get(idx..idx + 4) else {
                continue;
            };
            if p[3] == 0 {
                continue;
            }
            // unpremultiply canvas buffer pixels before blend_pixel re-premultiplies them
            let color = if p[3] == 255 {
                Color::opaque(p[0], p[1], p[2])
            } else {
                let a = f32::from(p[3]) / 255.0;
                Color::rgba(
                    (f32::from(p[0]) / a).round().clamp(0.0, 255.0) as u8,
                    (f32::from(p[1]) / a).round().clamp(0.0, 255.0) as u8,
                    (f32::from(p[2]) / a).round().clamp(0.0, 255.0) as u8,
                    p[3],
                )
            };
            canvas.blend_pixel(px, py, color.scale_alpha(opacity * cov));
        }
    }
}

#[cfg_attr(debug_assertions, inline(never))]
pub(crate) fn paint_isolated_box(
    document: &LayoutDocument,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    scale: f32,
    ancestor_offset: Around,
) -> crate::dom::ViewTransitionSnapshot {
    let _environment = crate::css::use_layout_environment(document.environment);
    let rect = visual_rect_for(layout_box, ancestor_offset);
    // bound offscreen snapshot allocation to avoid oom on giant elements
    let most = 4096.0 / scale.max(1.0);
    let bounds = Rect {
        x: if rect.x.is_finite() { rect.x } else { 0.0 },
        y: if rect.y.is_finite() { rect.y } else { 0.0 },
        width: if rect.width.is_finite() {
            rect.width.clamp(1.0, most)
        } else {
            1.0
        },
        height: if rect.height.is_finite() {
            rect.height.clamp(1.0, most)
        } else {
            1.0
        },
    };
    let mut canvas = Canvas::transparent(bounds, scale);
    let mut skip = None;
    paint_context(
        &mut canvas,
        layout_box,
        images,
        &document.prose_selections,
        Some(bounds),
        ancestor_offset,
        &mut skip,
    );
    crate::dom::ViewTransitionSnapshot {
        width: canvas.width,
        height: canvas.height,
        scale,
        pixels: Rc::new(canvas.pixels.into()),
    }
}

// a scene rasterized over its whole viewport at one scale and subpixel offset
struct SvgRaster {
    scene: Rc<crate::svg::Scene>,
    key: [u32; 6],
    image: Rc<Image>,
    used: u64,
}

// rasters of the scenes that are costly to draw, so a repaint of a sliver of one, or the
// next frame's whole of it, copies pixels instead of filling its paths again
#[derive(Default)]
struct SvgRasters {
    entries: Vec<SvgRaster>,
    clock: u64,
}

thread_local! {
    static SVG_RASTERS: RefCell<SvgRasters> = RefCell::new(SvgRasters::default());
}

impl SvgRasters {
    // the most pixels one raster may hold, and all of them together, at four bytes each
    const LARGEST: usize = 3_000_000;
    const BUDGET: usize = 6_000_000;
    // small icon scenes cost little memory to cache and repeat across table rows
    const SMALL_PIXELS: f32 = 16_384.0;
    // a larger scene quicker to draw than this is drawn again each time
    const WORTH: std::time::Duration = std::time::Duration::from_micros(400);

    fn find(&mut self, scene: &Rc<crate::svg::Scene>, key: [u32; 6]) -> Option<Rc<Image>> {
        self.clock += 1;
        let clock = self.clock;
        let entry = self.entries.iter_mut().find(|entry| {
            entry.key == key
                && (Rc::ptr_eq(&entry.scene, scene) || crate::svg::draws_same(&entry.scene, scene))
        })?;
        entry.used = clock;
        Some(entry.image.clone())
    }

    fn keep(&mut self, scene: &Rc<crate::svg::Scene>, key: [u32; 6], image: Rc<Image>) {
        let pixels = |image: &Image| image.width as usize * image.height as usize;
        let mut held: usize = self.entries.iter().map(|entry| pixels(&entry.image)).sum();
        while held + pixels(&image) > Self::BUDGET {
            let Some(oldest) =
                (0..self.entries.len()).min_by_key(|&index| self.entries[index].used)
            else {
                break;
            };
            held -= pixels(&self.entries.swap_remove(oldest).image);
        }
        self.entries.push(SvgRaster {
            scene: scene.clone(),
            key,
            image,
            used: self.clock,
        });
    }
}

// what an svg image draws in a viewport of one size
struct VectorScene {
    vector: std::sync::Arc<crate::image::Vector>,
    size: (f32, f32),
    scene: Option<Rc<crate::svg::Scene>>,
}

thread_local! {
    static VECTOR_SCENES: RefCell<std::collections::VecDeque<VectorScene>> =
        const { RefCell::new(std::collections::VecDeque::new()) };
}

// the scenes of the svg images drawn last, which a page of icons asks for again every frame
const MOST_VECTOR_SCENES: usize = 256;

pub(crate) fn vector_scene(
    vector: &std::sync::Arc<crate::image::Vector>,
    size: (f32, f32),
) -> Option<Rc<crate::svg::Scene>> {
    let kept = VECTOR_SCENES.with(|scenes| {
        scenes
            .borrow()
            .iter()
            .find(|kept| kept.size == size && std::sync::Arc::ptr_eq(&kept.vector, vector))
            .map(|kept| kept.scene.clone())
    });
    kept.unwrap_or_else(|| {
        let scene = vector.scene(size).map(Rc::new);
        VECTOR_SCENES.with(|scenes| {
            let mut scenes = scenes.borrow_mut();
            if scenes.len() == MOST_VECTOR_SCENES {
                scenes.pop_front();
            }
            scenes.push_back(VectorScene {
                vector: vector.clone(),
                size,
                scene: scene.clone(),
            });
        });
        scene
    })
}

// draws an svg image from its shapes at the size it shows at, and says whether it did: one
// that repeats does so from a tile of whole device pixels
fn paint_vector(canvas: &mut Canvas, draw: &ImageDraw<'_>) -> bool {
    let Some(vector) = &draw.image.vector else {
        return false;
    };
    let placement = draw.placement;
    let size = (placement.width, placement.height);
    let device = (size.0 * canvas.scale, size.1 * canvas.scale);
    let whole = |offset: f32| (offset * canvas.scale).fract() == 0.0;
    if device == (draw.image.width as f32, draw.image.height as f32)
        && whole(placement.x - canvas.shift.0)
        && whole(placement.y - canvas.shift.1)
    {
        return false;
    }
    let Some(scene) = vector_scene(vector, size) else {
        return false;
    };
    let area = Rect {
        x: draw.area.x,
        y: draw.area.y,
        width: draw.area.width,
        height: draw.area.height,
    };
    let Some(shown) = intersect_clip(draw.clip, area) else {
        return true;
    };
    let repeats = draw.repeat.0
        && (shown.x < placement.x || shown.x + shown.width > placement.x + placement.width)
        || draw.repeat.1
            && (shown.y < placement.y || shown.y + shown.height > placement.y + placement.height);
    if !repeats {
        paint_svg(
            canvas,
            &scene,
            placement,
            draw.area,
            draw.clip,
            draw.opacity,
        );
        return true;
    }
    let (across, down) = (device.0.round().max(1.0), device.1.round().max(1.0));
    if across * down > SvgRasters::LARGEST as f32 {
        return false;
    }
    let scale = (across / size.0, down / size.1);
    let key = [
        0,
        scale.0.to_bits(),
        scale.1.to_bits(),
        across as u32,
        down as u32,
        0,
    ];
    let kept = SVG_RASTERS.with(|rasters| rasters.borrow_mut().find(&scene, key));
    let tile = kept.unwrap_or_else(|| {
        let mut tile = Image::new(across as u32, down as u32);
        crate::svg::rasterize(&scene, &mut tile, [scale.0, 0.0, 0.0, scale.1, 0.0, 0.0]);
        let tile = Rc::new(tile);
        SVG_RASTERS.with(|rasters| rasters.borrow_mut().keep(&scene, key, tile.clone()));
        tile
    });
    paint_image(
        canvas,
        ImageDraw {
            image: &tile,
            ..*draw
        },
    );
    true
}

// rasterizes the scene at device resolution, then draws that pixel for pixel: a scene of a
// size worth keeping is drawn whole and kept when it was slow, and a larger one is drawn over
// the part of its viewport that shows
fn paint_svg(
    canvas: &mut Canvas,
    scene: &Rc<crate::svg::Scene>,
    rect: Rect,
    area: Shape,
    clip: Option<Rect>,
    opacity: f32,
) {
    let _profile = crate::profile::scope("paint: svg");
    let (mut left, mut top, width, height) = scene.viewport;
    let (mut right, mut bottom) = (left + width, top + height);
    if let Some([spill_left, spill_top, spill_right, spill_bottom]) = scene.spill {
        (left, top) = (left.min(spill_left), top.min(spill_top));
        (right, bottom) = (right.max(spill_right), bottom.max(spill_bottom));
    }
    let viewport = Rect {
        x: rect.x + left,
        y: rect.y + top,
        width: right - left,
        height: bottom - top,
    };
    // what spills past the viewport is not held to the box's shape either
    let area = if scene.spill.is_some() {
        Shape::square(viewport)
    } else {
        area
    };
    let Some(bounds) = intersect_clip(clip, viewport) else {
        return;
    };
    let (scale, shift, nudge) = (canvas.scale, canvas.shift, canvas.nudge);
    let device = |bounds: Rect| {
        (
            ((bounds.x - shift.0) * scale + nudge.0).floor(),
            ((bounds.y - shift.1) * scale + nudge.1).floor(),
            ((bounds.x + bounds.width - shift.0) * scale + nudge.0).ceil(),
            ((bounds.y + bounds.height - shift.1) * scale + nudge.1).ceil(),
        )
    };
    let origin = (
        (rect.x - shift.0) * scale + nudge.0,
        (rect.y - shift.1) * scale + nudge.1,
    );
    // only trailing labels can draw over a cached surface without changing paint order
    let labels = if opacity == 1.0 && area.is_square() && !crate::font::active_fonts().is_builtin()
    {
        scene.label_count()
    } else {
        0
    };
    let draw_labels = |canvas: &mut Canvas| {
        if labels == 0 {
            return;
        }
        let Some(region) = intersect_clip(
            Some(bounds),
            Rect {
                x: area.x,
                y: area.y,
                width: area.width,
                height: area.height,
            },
        ) else {
            return;
        };
        let device_clip = Some(Rect {
            x: (region.x - shift.0) * scale,
            y: (region.y - shift.1) * scale,
            width: region.width * scale,
            height: region.height * scale,
        });
        let run_bounds = glyph_bounds(canvas.width, canvas.height, device_clip);
        if run_bounds.0 >= run_bounds.1 || run_bounds.2 >= run_bounds.3 {
            return;
        }
        let fonts = crate::font::active_fonts();
        for label in scene.labels(labels) {
            let device_size = crate::font::pixel_size(label.size * scale);
            let pen = origin.0 + label.origin.0 * scale;
            let baseline = origin.1 + label.origin.1 * scale;
            if !device_size.is_finite()
                || device_size <= 0.0
                || !pen.is_finite()
                || !baseline.is_finite()
            {
                continue;
            }
            let shaped = label.shape(&fonts, scale);
            paint_shaped_line(
                canvas,
                &fonts,
                &shaped,
                device_clip,
                run_bounds,
                GlyphPaint {
                    device_size,
                    pen,
                    baseline,
                    color: label.color,
                    rtl: false,
                    spacing: 0.0,
                    silhouette: false,
                    stroke: 0.0,
                },
            );
        }
    };
    if !scene.has_graphics(labels) {
        draw_labels(canvas);
        return;
    }
    let draw =
        |canvas: &mut Canvas, image: &Image, (left, top, right, bottom): (f32, f32, f32, f32)| {
            paint_image(
                canvas,
                ImageDraw {
                    image,
                    placement: Rect {
                        x: left / scale + shift.0,
                        y: top / scale + shift.1,
                        width: (right - left) / scale,
                        height: (bottom - top) / scale,
                    },
                    area,
                    clip,
                    opacity,
                    repeat: (false, false),
                    video: None,
                    nearest: false,
                },
            );
            draw_labels(canvas);
        };
    let rasterize = |(left, top, right, bottom): (f32, f32, f32, f32)| {
        let mut image = Image::new((right - left) as u32, (bottom - top) as u32);
        scene.rasterize_below_labels(
            &mut image,
            [scale, 0.0, 0.0, scale, origin.0 - left, origin.1 - top],
            labels,
        );
        image
    };
    let whole = device(viewport);
    let (whole_width, whole_height) = (whole.2 - whole.0, whole.3 - whole.1);
    if whole_width >= 1.0
        && whole_height >= 1.0
        && whole_width * whole_height <= SvgRasters::LARGEST as f32
    {
        // the same scene at the same scale and fraction of a pixel rasterizes the same
        let key = [
            scale.to_bits(),
            (origin.0 - whole.0).to_bits(),
            (origin.1 - whole.1).to_bits(),
            whole_width as u32,
            whole_height as u32,
            labels as u32,
        ];
        let kept = SVG_RASTERS.with(|rasters| rasters.borrow_mut().find(scene, key));
        let image = kept.unwrap_or_else(|| {
            let small = whole_width * whole_height <= SvgRasters::SMALL_PIXELS;
            let started = (!small).then(std::time::Instant::now);
            let image = Rc::new(rasterize(whole));
            if small || started.is_some_and(|at| at.elapsed() >= SvgRasters::WORTH) {
                SVG_RASTERS.with(|rasters| rasters.borrow_mut().keep(scene, key, image.clone()));
            }
            image
        });
        draw(canvas, &image, whole);
        return;
    }
    let shown = device(bounds);
    let shown = (
        shown.0.max(0.0),
        shown.1.max(0.0),
        shown.2.min(canvas.width as f32),
        shown.3.min(canvas.height as f32),
    );
    if shown.2 <= shown.0 || shown.3 <= shown.1 {
        return;
    }
    draw(canvas, &rasterize(shown), shown);
}

// the color lies under every image layer, the last layer lowest and the first on top; images
// take their place from the padding box and paint across the border box
fn is_likely_opaque_gradient_box(layout_box: &LayoutBox) -> bool {
    layout_box.background.alpha == 255
        || layout_box.backgrounds.iter().any(|layer| {
            layer.size == crate::css::BackgroundSize::Auto
                && layer.repeat.x
                && layer.repeat.y
                && matches!(
                    &layer.image,
                    LayerImage::Gradient(gradient)
                        if !gradient.stops.is_empty()
                            && gradient.stops.iter().all(|stop| stop.color.is_none_or(|color| color.alpha == 255))
                )
        })
}

fn paint_box_surface_multi(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    clips: &[Rect],
    offset: (f32, f32),
    rect: Rect,
    opacity: f32,
) {
    if !layout_box.visible || clips.is_empty() {
        return;
    }
    if clips.len() == 1 || layout_box.background_clip_text {
        for &clip in clips {
            paint_box_surface(
                canvas,
                layout_box,
                images,
                Some(clip),
                offset,
                rect,
                opacity,
            );
        }
        return;
    }
    let (rect, border_parts) = border_area(layout_box, rect);
    let outer = Shape::from_rect(canvas.snap_rect(rect), layout_box.radii);
    let surface = outer.inset(layout_box.border.widths);
    for shadow in layout_box
        .shadows
        .iter()
        .rev()
        .filter(|shadow| !shadow.inset)
    {
        for &clip in clips {
            paint_shadow(canvas, shadow, outer, surface, opacity, Some(clip));
        }
    }
    paint_backgrounds_multi(canvas, layout_box, images, outer, surface, opacity, clips);
    let mut has_image = false;
    for &clip in clips {
        has_image |= paint_border_image(canvas, layout_box, images, outer, opacity, Some(clip));
    }
    if !has_image && !layout_box.border.is_none() {
        for clip in clips.iter().flat_map(|&clip| match border_parts {
            Some(parts) => parts.map(|part| intersect_clip(Some(clip), part)),
            None => [Some(clip), None, None],
        }) {
            let Some(clip) = clip else {
                continue;
            };
            paint_border(
                canvas,
                outer,
                surface,
                &layout_box.border,
                opacity,
                Some(clip),
            );
        }
    }
    if let Some(control) = layout_box.control
        && !matches!(layout_box.tag.as_str(), "audio" | "video")
    {
        let inner = Rect {
            x: surface.x,
            y: surface.y,
            width: surface.width,
            height: surface.height,
        };
        for &clip in clips {
            paint_control(canvas, control, inner, opacity, Some(clip));
        }
    }
    for shadow in layout_box
        .shadows
        .iter()
        .rev()
        .filter(|shadow| shadow.inset)
    {
        for &clip in clips {
            paint_shadow(canvas, shadow, outer, surface, opacity, Some(clip));
        }
    }
    let content_clips = if layout_box.overflow.clips() || layout_box.is_document() {
        intersect_clips(
            clips,
            translate_rect(overflow_clip_rect(layout_box), offset),
        )
    } else {
        let mut out = ClipList::default();
        for &clip in clips {
            out.push(clip);
        }
        out
    };
    if matches!(
        layout_box.tag.as_str(),
        "img" | "canvas" | "video" | "frame" | "iframe"
    ) && let Some(layer) = images
        .iter()
        .find(|layer| layer.background.is_none() && layer.node == layout_box.node)
    {
        let content = layout_box.replaced_content(rect);
        let fitted = replaced_placement(layout_box, content, &layer.image, canvas.scale);
        let placement = canvas.snap_rect(fitted);
        for &clip in content_clips.as_slice() {
            paint_image(
                canvas,
                ImageDraw {
                    image: &layer.image,
                    placement,
                    area: surface,
                    clip: Some(clip),
                    opacity,
                    repeat: (false, false),
                    video: (layout_box.tag == "video").then_some(layout_box.node),
                    nearest: layout_box.pixelated,
                },
            );
            if let Some(captions) = &layer.captions {
                let floor = caption_floor(layout_box, content);
                paint_captions(canvas, content, floor, captions, opacity, Some(clip));
            }
        }
    }
    #[cfg(feature = "media")]
    if let Some(control @ ControlPaint::Media(_)) = layout_box.control {
        let content = layout_box.replaced_content(rect);
        for &clip in content_clips.as_slice() {
            paint_control(canvas, control, content, opacity, Some(clip));
        }
    }
    if let Some(scene) = &layout_box.svg {
        let snapped = canvas.snap_rect(rect);
        for &clip in content_clips.as_slice() {
            paint_svg(canvas, scene, snapped, surface, Some(clip), opacity);
        }
    }
    if let Some(snapshot) = layout_box.view_transition_snapshot.as_deref() {
        for &clip in content_clips.as_slice() {
            paint_view_transition_snapshot(
                canvas,
                snapshot,
                surface,
                Some(clip),
                opacity,
                layout_box.object_fit,
                layout_box.object_position(),
                layout_box.font_size,
            );
        }
    }
}

// the cells of a table row or row group, where its background shows, and the shape it paints across
// to reach a cell that spans rows below it
fn cell_areas(canvas: &Canvas, layout_box: &LayoutBox, outer: Shape) -> (Vec<Rect>, Shape) {
    let offset = (outer.x - layout_box.rect.x, outer.y - layout_box.rect.y);
    let mut areas = Vec::new();
    let mut boxes = layout_box.children.iter().collect::<Vec<_>>();
    while let Some(child) = boxes.pop() {
        if child.anchoring.under_cells() {
            boxes.extend(child.children.iter());
        } else {
            areas.push(canvas.snap_rect(translate_rect(child.rect, offset)));
        }
    }
    let own = Rect {
        x: outer.x,
        y: outer.y,
        width: outer.width,
        height: outer.height,
    };
    let reach = areas
        .iter()
        .fold(own, |reach, &area| union_rect(reach, area));
    (areas, Shape::from_rect(reach, outer.radii))
}

fn paint_backgrounds(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    outer: Shape,
    surface: Shape,
    opacity: f32,
    clip: Option<Rect>,
) {
    if layout_box.anchoring.lends_background()
        || layout_box.background.alpha == 0 && layout_box.backgrounds.is_empty()
    {
        return;
    }
    if layout_box.anchoring.under_cells() {
        let (areas, reach) = cell_areas(canvas, layout_box, outer);
        let clips = areas
            .into_iter()
            .filter_map(|area| intersect_clip(clip, area))
            .collect::<Vec<_>>();
        paint_backgrounds_clipped(canvas, layout_box, images, reach, reach, opacity, &clips);
        return;
    }
    if blends_layers(layout_box) {
        paint_blended_layers(canvas, layout_box, images, (outer, surface), opacity, clip);
        return;
    }
    let backdrop_clip =
        is_likely_opaque_gradient_box(layout_box).then(|| clip.unwrap_or_else(|| canvas.extent()));
    if let Some(clip) = backdrop_clip
        && paint_cached_backdrop_multi(canvas, layout_box, (outer, surface), opacity, &[clip])
    {
        return;
    }
    if layout_box.background.alpha > 0 {
        let color = layout_box.background.scale_alpha(opacity);
        canvas.fill_shape(
            color_area(layout_box, outer, surface),
            &Paint::Solid(color),
            clip,
        );
    }
    paint_layers(
        canvas,
        &layout_box.backgrounds,
        layout_box,
        images,
        surface,
        outer,
        opacity,
        clip,
    );
}

fn blends_layers(layout_box: &LayoutBox) -> bool {
    (layout_box.backgrounds.iter()).any(|layer| layer.blend != BlendMode::Normal)
}

// the layers of a box blend with each other and its color, not with what is behind the box
#[cold]
#[inline(never)]
fn paint_blended_layers(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    (outer, surface): (Shape, Shape),
    opacity: f32,
    clip: Option<Rect>,
) {
    let rect = shape_rect(outer);
    let Some(bounds) = DeviceBounds::of(canvas, rect, clip) else {
        return;
    };
    let mut group = canvas.layer(bounds);
    let Some(whole) = DeviceBounds::of(&group, rect, None) else {
        return;
    };
    let color = Paint::Solid(layout_box.background);
    group.fill_shape(color_area(layout_box, outer, surface), &color, None);
    for layer in layout_box.backgrounds.iter().rev() {
        let mut sheet = group.layer(whole);
        let one = std::slice::from_ref(layer);
        paint_layers(
            &mut sheet, one, layout_box, images, surface, outer, 1.0, None,
        );
        group.composite_blended(sheet, whole, 1.0, layer.blend);
    }
    canvas.composite(group, bounds, opacity);
}

fn paint_backgrounds_multi(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    outer: Shape,
    surface: Shape,
    opacity: f32,
    clips: &[Rect],
) {
    if layout_box.anchoring.lends_background()
        || layout_box.background.alpha == 0 && layout_box.backgrounds.is_empty()
    {
        return;
    }
    if layout_box.anchoring.under_cells() {
        let (areas, reach) = cell_areas(canvas, layout_box, outer);
        let clips = clips
            .iter()
            .flat_map(|&clip| {
                areas
                    .iter()
                    .filter_map(move |&area| intersect_clip(Some(clip), area))
            })
            .collect::<Vec<_>>();
        paint_backgrounds_clipped(canvas, layout_box, images, reach, reach, opacity, &clips);
        return;
    }
    paint_backgrounds_clipped(canvas, layout_box, images, outer, surface, opacity, clips);
}

fn paint_backgrounds_clipped(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    outer: Shape,
    surface: Shape,
    opacity: f32,
    clips: &[Rect],
) {
    if clips.is_empty() {
        return;
    }
    if blends_layers(layout_box) {
        for &clip in clips {
            let shapes = (outer, surface);
            paint_blended_layers(canvas, layout_box, images, shapes, opacity, Some(clip));
        }
        return;
    }
    if is_likely_opaque_gradient_box(layout_box)
        && paint_cached_backdrop_multi(canvas, layout_box, (outer, surface), opacity, clips)
    {
        return;
    }
    if layout_box.background.alpha > 0 {
        let color = layout_box.background.scale_alpha(opacity);
        canvas.fill_shape_multi(
            color_area(layout_box, outer, surface),
            &Paint::Solid(color),
            clips,
        );
    }
    if !layout_box.backgrounds.is_empty() {
        paint_layers_multi(
            canvas,
            &layout_box.backgrounds,
            layout_box,
            images,
            surface,
            outer,
            None,
            opacity,
            clips,
        );
    }
}

// a large box's opaque background of gradients, painted once whole and copied from where a
// repaint asks for it: a page backdrop under a list whose rows change each second otherwise
// works every gradient out again over each changed area
#[derive(PartialEq)]
struct BackdropKey {
    background: Color,
    backgrounds: Vec<crate::css::BackgroundLayer>,
    shapes: [u32; 16],
    scale: u32,
    font_size: u32,
}

struct Backdrop {
    key: BackdropKey,
    // the device pixels the box covers, and its pixels there; none where the stack lets
    // something through, which paints as layers do
    bounds: [u32; 4],
    pixels: Option<Vec<u8>>,
}

thread_local! {
    static BACKDROP: std::cell::RefCell<Option<Backdrop>> = const { std::cell::RefCell::new(None) };
}

// lets go of the kept backdrop, as a page at rest does of what speeds up its next frame
pub(crate) fn forget_backdrop() {
    BACKDROP.with(|backdrop| backdrop.borrow_mut().take());
}

// copies the box's background over the clip from a backdrop painted whole, when the box is
// square on whole device pixels and its stack is opaque, so the copy is what painting each
// layer over the clip gives
fn paint_cached_backdrop_multi(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    (outer, surface): (Shape, Shape),
    opacity: f32,
    clips: &[Rect],
) -> bool {
    const LEAST_PIXELS: f32 = 250_000.0;
    let device = canvas.device_shape(outer);
    let whole = |value: f32| (value - value.round()).abs() < 1e-3;
    if opacity < 1.0
        || !canvas.masks.is_empty()
        || canvas.shift != (0.0, 0.0)
        || canvas.nudge != (0.0, 0.0)
        || !outer.is_square()
        || layout_box.sliced() != (0.0, 0.0)
        || ![device.x, device.y, device.width, device.height]
            .into_iter()
            .all(whole)
        || device.x < 0.0
        || device.y < 0.0
        || device.width * device.height < LEAST_PIXELS
        || layout_box.backgrounds.is_empty()
        || layout_box
            .backgrounds
            .iter()
            .any(|layer| !matches!(layer.image, LayerImage::Gradient(_)))
    {
        return false;
    }
    let shapes = [
        outer.x,
        outer.y,
        outer.width,
        outer.height,
        surface.x,
        surface.y,
        surface.width,
        surface.height,
        surface.radii[0].0,
        surface.radii[0].1,
        surface.radii[1].0,
        surface.radii[1].1,
        surface.radii[2].0,
        surface.radii[2].1,
        surface.radii[3].0,
        surface.radii[3].1,
    ]
    .map(f32::to_bits);
    let scale_bits = canvas.scale.to_bits();
    let font_size_bits = layout_box.font_size.to_bits();
    let bounds = [
        device.x.round() as u32,
        device.y.round() as u32,
        (device.x + device.width).round() as u32,
        (device.y + device.height).round() as u32,
    ];
    BACKDROP.with(|backdrop| {
        let mut backdrop = backdrop.borrow_mut();
        let matches = backdrop.as_ref().is_some_and(|kept| {
            kept.bounds == bounds
                && kept.key.background == layout_box.background
                && kept.key.shapes == shapes
                && kept.key.scale == scale_bits
                && kept.key.font_size == font_size_bits
                && kept.key.backgrounds == layout_box.backgrounds
        });
        if !matches {
            let area = Rect {
                x: outer.x,
                y: outer.y,
                width: outer.width,
                height: outer.height,
            };
            let mut whole = Canvas::transparent(area, canvas.scale);
            if layout_box.background.alpha > 0 {
                whole.fill_shape(
                    color_area(layout_box, outer, surface),
                    &Paint::Solid(layout_box.background),
                    None,
                );
            }
            paint_layers(
                &mut whole,
                &layout_box.backgrounds,
                layout_box,
                &[],
                surface,
                outer,
                1.0,
                None,
            );
            let width = (bounds[2] - bounds[0]) as usize;
            let height = (bounds[3] - bounds[1]) as usize;
            // an opaque base fill guarantees every pixel in the backdrop stays opaque after blending
            let opaque = whole.width as usize >= width
                && whole.height as usize >= height
                && (layout_box.background.alpha == 255
                    || (0..height).all(|row| {
                        whole.pixels[row * whole.bytes_per_row()..][..width * 4]
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .all(|pixel| pixel[3] == 255)
                    }));
            let pixels = opaque.then(|| {
                if whole.width as usize == width && whole.height as usize == height {
                    std::mem::take(&mut whole.pixels).into()
                } else {
                    let row_stride = whole.bytes_per_row();
                    let mut copied = Vec::with_capacity(height * width * 4);
                    for row in 0..height {
                        copied.extend_from_slice(&whole.pixels[row * row_stride..][..width * 4]);
                    }
                    copied
                }
            });
            if !whole.pixels.is_empty() {
                recycle_layer(whole.pixels);
            }
            if pixels.is_some() || backdrop.as_ref().is_none_or(|kept| kept.pixels.is_none()) {
                *backdrop = Some(Backdrop {
                    key: BackdropKey {
                        background: layout_box.background,
                        backgrounds: layout_box.backgrounds.clone(),
                        shapes,
                        scale: scale_bits,
                        font_size: font_size_bits,
                    },
                    bounds,
                    pixels,
                });
            } else {
                return false;
            }
        }
        let Some(kept) = backdrop.as_ref() else {
            return false;
        };
        let Some(pixels) = &kept.pixels else {
            return false;
        };
        let clamped = [
            bounds[0].min(canvas.width),
            bounds[1].min(canvas.height),
            bounds[2].min(canvas.width),
            bounds[3].min(canvas.height),
        ];
        let width = (bounds[2] - bounds[0]) as usize;
        let stride = canvas.bytes_per_row();
        for &clip in clips {
            // the pixels fill_shape would paint: the box's rows and columns the clip reaches
            let clip = canvas.device_shape(Shape::square(clip));
            let [left, top, right, bottom] = narrow(clamped, Some(clip));
            if left < right {
                let length = (right - left) as usize * 4;
                for pixel_y in top..bottom {
                    let from = (pixel_y - bounds[1]) as usize * width * 4
                        + (left - bounds[0]) as usize * 4;
                    let to = pixel_y as usize * stride + left as usize * 4;
                    canvas.pixels[to..to + length].copy_from_slice(&pixels[from..from + length]);
                }
            }
        }
        true
    })
}

#[allow(clippy::too_many_arguments)]
fn paint_layers_multi(
    canvas: &mut Canvas,
    layers: &[BackgroundLayer],
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    surface: Shape,
    outer: Shape,
    everywhere: Option<Shape>,
    opacity: f32,
    clips: &[Rect],
) {
    let font_size = layout_box.font_size;
    for layer in layers.iter().rev() {
        let (origin, painted) = layer_areas(layer, outer, surface, &layout_box.border);
        let painted = everywhere.unwrap_or(painted);
        let origin = attached_origin(canvas, layout_box, layer)
            .unwrap_or_else(|| unsliced(layout_box, origin));
        let area = shape_rect(origin);
        let repeat = (layer.repeat.x, layer.repeat.y);
        match &layer.image {
            LayerImage::Gradient(gradient) => {
                let tile = background_placement(area, None, layer, font_size);
                if let Some(ramp) = Ramp::new(canvas, gradient, tile, repeat, font_size, opacity) {
                    paint_gradient_area(
                        canvas,
                        painted,
                        outer,
                        surface,
                        layer.clip,
                        |canvas, area| {
                            canvas.fill_shape_multi(area, &Paint::Ramp(ramp), clips);
                        },
                    );
                }
            }
            LayerImage::Url(source) => {
                let Some(found) = images.iter().find(|image| {
                    image.background == Some(*source) && image.node == layout_box.node
                }) else {
                    continue;
                };
                let placement = background_placement(area, Some(&found.image), layer, font_size);
                for &clip in clips {
                    paint_image(
                        canvas,
                        ImageDraw {
                            image: &found.image,
                            placement,
                            area: painted,
                            clip: Some(clip),
                            opacity,
                            repeat,
                            video: None,
                            nearest: layout_box.pixelated,
                        },
                    );
                }
            }
            LayerImage::None | LayerImage::SvgMask(_) | LayerImage::SvgMaskScene(_) => {}
        }
    }
}

fn page_scrollbars(document: &LayoutDocument) -> (f32, f32) {
    let port = crate::layout::scrollbar_metrics(&document.root).scrollport;
    (
        (document.viewport.width - port.width).max(0.0),
        (document.viewport.height - port.height).max(0.0),
    )
}

// a fixed layer is placed in the viewport beside its scrollbars, which a layer canvas for a
// transform does not see, so there it stays with its box as chromium has it; a local one on a
// scroller is placed over the whole scrolled content of its padding box
fn attached_origin(
    canvas: &Canvas,
    layout_box: &LayoutBox,
    layer: &BackgroundLayer,
) -> Option<Shape> {
    match layer.attachment {
        crate::css::Attachment::Fixed if canvas.shift == (0.0, 0.0) => Some(Shape::square(Rect {
            x: 0.0,
            y: 0.0,
            width: canvas.width as f32 / canvas.scale - canvas.page_scrollbars.0,
            height: canvas.height as f32 / canvas.scale - canvas.page_scrollbars.1,
        })),
        crate::css::Attachment::Local if layout_box.scroll_content.width > 0.0 => {
            let padding = shape_rect(
                Shape::from_rect(layout_box.rect, layout_box.radii).inset(layout_box.border.widths),
            );
            Some(Shape::square(Rect {
                x: if layout_box.from_right {
                    padding.right() - padding.width.max(layout_box.scroll_content.width)
                } else {
                    padding.x
                } - layout_box.scroll_offset.0,
                y: padding.y - layout_box.scroll_offset.1,
                width: padding.width.max(layout_box.scroll_content.width),
                height: padding.height.max(layout_box.scroll_content.height),
            }))
        }
        _ => None,
    }
}

// an inline box broken into lines has its images placed as if it were on one
fn unsliced(layout_box: &LayoutBox, origin: Shape) -> Shape {
    let (left, right) = layout_box.sliced();
    Shape {
        x: origin.x - left,
        width: origin.width + left + right,
        ..origin
    }
}

// a background layer is placed in its origin box and painted across its clip box, of the border
// box `outer`, the padding box `surface`, and the content box inset from it by the layer's insets
fn paint_gradient_area(
    canvas: &mut Canvas,
    painted: Shape,
    outer: Shape,
    surface: Shape,
    clip: MaskBox,
    draw: impl FnOnce(&mut Canvas, Shape),
) {
    if clip == MaskBox::BorderBox
        && (painted.width != outer.width || painted.height != outer.height)
    {
        canvas
            .masks
            .push(Mask::Background(canvas.device_shape(painted)));
        draw(canvas, Shape::square(shape_rect(surface)));
        canvas.pop_mask();
    } else {
        draw(canvas, painted);
    }
}

fn border_background(outer: Shape, border: &BoxBorder) -> Shape {
    if border.is_none()
        || outer.is_square()
        || border.styles != [BorderStyle::Solid; 4]
        || border.colors.iter().any(|color| color.alpha < 255)
    {
        return outer;
    }
    // keep the antialiased background edge under the solid portion of the border
    let w = border.widths;
    outer.inset(ResolvedEdges {
        top: w.top * 0.5,
        right: w.right * 0.5,
        bottom: w.bottom * 0.5,
        left: w.left * 0.5,
    })
}

fn layer_areas(
    layer: &BackgroundLayer,
    outer: Shape,
    surface: Shape,
    border: &BoxBorder,
) -> (Shape, Shape) {
    let area = |which: MaskBox| match (which, layer.mask_insets.as_deref()) {
        (MaskBox::ContentBox, Some(&[top, right, bottom, left])) => surface.inset(ResolvedEdges {
            top,
            right,
            bottom,
            left,
        }),
        (MaskBox::PaddingBox | MaskBox::ContentBox, _) => surface,
        _ => outer,
    };
    let clip = if layer.clip == MaskBox::BorderBox {
        border_background(outer, border)
    } else {
        area(layer.clip)
    };
    (area(layer.origin), clip)
}

fn color_area(layout_box: &LayoutBox, outer: Shape, surface: Shape) -> Shape {
    layout_box
        .backgrounds
        .last()
        .filter(|layer| !layer.replaces)
        .map_or_else(
            || border_background(outer, &layout_box.border),
            |layer| layer_areas(layer, outer, surface, &layout_box.border).1,
        )
}

fn shape_rect(shape: Shape) -> Rect {
    Rect {
        x: shape.x,
        y: shape.y,
        width: shape.width,
        height: shape.height,
    }
}

// the last layer lowest
#[allow(clippy::too_many_arguments)]
fn paint_layers(
    canvas: &mut Canvas,
    layers: &[BackgroundLayer],
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    surface: Shape,
    outer: Shape,
    opacity: f32,
    clip: Option<Rect>,
) {
    let font_size = layout_box.font_size;
    for layer in layers.iter().rev() {
        let (origin, painted) = layer_areas(layer, outer, surface, &layout_box.border);
        let origin = attached_origin(canvas, layout_box, layer)
            .unwrap_or_else(|| unsliced(layout_box, origin));
        let area = shape_rect(origin);
        let repeat = (layer.repeat.x, layer.repeat.y);
        match &layer.image {
            LayerImage::Gradient(gradient) => {
                let tile = background_placement(area, None, layer, font_size);
                if let Some(ramp) = Ramp::new(canvas, gradient, tile, repeat, font_size, opacity) {
                    paint_gradient_area(
                        canvas,
                        painted,
                        outer,
                        surface,
                        layer.clip,
                        |canvas, area| {
                            canvas.fill_shape(area, &Paint::Ramp(ramp), clip);
                        },
                    );
                }
            }
            LayerImage::Url(source) => {
                let Some(found) = images.iter().find(|image| {
                    image.background == Some(*source) && image.node == layout_box.node
                }) else {
                    continue;
                };
                paint_image(
                    canvas,
                    ImageDraw {
                        image: &found.image,
                        placement: background_placement(area, Some(&found.image), layer, font_size),
                        area: painted,
                        clip,
                        opacity,
                        repeat,
                        video: None,
                        nearest: layout_box.pixelated,
                    },
                );
            }
            LayerImage::None | LayerImage::SvgMask(_) | LayerImage::SvgMaskScene(_) => {}
        }
    }
}

fn inset_rect_by(rect: Rect, insets: [f32; 4]) -> Rect {
    Rect {
        x: rect.x + insets[3],
        y: rect.y + insets[0],
        width: (rect.width - insets[1] - insets[3]).max(0.0),
        height: (rect.height - insets[0] - insets[2]).max(0.0),
    }
}

fn inset_radii_by(radii: CornerRadii, insets: [f32; 4]) -> CornerRadii {
    [
        (
            (radii[0].0 - insets[3]).max(0.0),
            (radii[0].1 - insets[0]).max(0.0),
        ),
        (
            (radii[1].0 - insets[1]).max(0.0),
            (radii[1].1 - insets[0]).max(0.0),
        ),
        (
            (radii[2].0 - insets[1]).max(0.0),
            (radii[2].1 - insets[2]).max(0.0),
        ),
        (
            (radii[3].0 - insets[3]).max(0.0),
            (radii[3].1 - insets[2]).max(0.0),
        ),
    ]
}

fn mask_origin_rect(
    rect: Rect,
    border_insets: [f32; 4],
    content_insets: [f32; 4],
    origin: MaskBox,
) -> Rect {
    match origin {
        MaskBox::ContentBox | MaskBox::FillBox => inset_rect_by(rect, content_insets),
        MaskBox::PaddingBox => inset_rect_by(rect, border_insets),
        MaskBox::BorderBox | MaskBox::StrokeBox | MaskBox::ViewBox | MaskBox::NoClip => rect,
    }
}

fn mask_clip_shape(
    rect: Rect,
    radii: CornerRadii,
    border_insets: [f32; 4],
    content_insets: [f32; 4],
    clip: MaskBox,
    full_rect: Rect,
) -> Shape {
    match clip {
        MaskBox::NoClip => Shape::square(full_rect),
        MaskBox::ContentBox | MaskBox::FillBox => Shape::from_rect(
            inset_rect_by(rect, content_insets),
            inset_radii_by(radii, content_insets),
        ),
        MaskBox::PaddingBox => Shape::from_rect(
            inset_rect_by(rect, border_insets),
            inset_radii_by(radii, border_insets),
        ),
        MaskBox::BorderBox | MaskBox::StrokeBox | MaskBox::ViewBox => Shape::from_rect(rect, radii),
    }
}

fn apply_mask_to_canvas(canvas: &mut Canvas, mask: &Mask) {
    let row_bytes = canvas.width as usize * 4;
    for row in 0..canvas.height {
        let row_start = row as usize * row_bytes;
        for col in 0..canvas.width {
            let cov = mask.coverage((col as f32 + 0.5, row as f32 + 0.5));
            if cov < 1.0 {
                let start = row_start + col as usize * 4;
                if cov <= 0.0 {
                    canvas.pixels[start..start + 4].fill(0);
                } else {
                    for ch in &mut canvas.pixels[start..start + 4] {
                        *ch = (f32::from(*ch) * cov).round() as u8;
                    }
                }
            }
        }
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn paint_single_mask_layer(
    canvas: &mut Canvas,
    layer: &BackgroundLayer,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    origin_rect: Rect,
    clip_shape: Shape,
    font_size: f32,
) {
    let repeat = (layer.repeat.x, layer.repeat.y);
    match &layer.image {
        LayerImage::Gradient(gradient) => {
            let tile = background_placement(origin_rect, None, layer, font_size);
            if let Some(ramp) = Ramp::new(canvas, gradient, tile, repeat, font_size, 1.0) {
                canvas.fill_shape(clip_shape, &Paint::Ramp(ramp), None);
            }
        }
        LayerImage::Url(source) => {
            let inline_img;
            let image_ref = if let Some(found) = images
                .iter()
                .find(|image| image.background == Some(*source) && image.node == layout_box.node)
            {
                &found.image
            } else if let Some(url) = crate::image::image_source_url(*source)
                && let Some((mime, bytes)) = crate::image::decode_data_url(&url)
                && let Ok(decoded) = crate::image::decode_image(&bytes, &mime)
            {
                inline_img = decoded;
                &inline_img
            } else {
                return;
            };
            paint_image(
                canvas,
                ImageDraw {
                    image: image_ref,
                    placement: background_placement(origin_rect, Some(image_ref), layer, font_size),
                    area: clip_shape,
                    clip: None,
                    opacity: 1.0,
                    repeat,
                    video: None,
                    nearest: false,
                },
            );
        }
        LayerImage::None | LayerImage::SvgMask(_) | LayerImage::SvgMaskScene(_) => {}
    }
}

// rasterizes a css gradient or data-url mask layer for svg elements into [0, 1] coverage
#[cfg_attr(debug_assertions, inline(never))]
pub(crate) fn rasterize_css_mask_layer_for_svg(
    layer: &BackgroundLayer,
    data_image: Option<&Image>,
    origin_ext: [f32; 4],
    clip_ext: Option<[f32; 4]>,
    user_to_device: [f32; 6],
    size: (u32, u32),
    font_size: f32,
) -> Vec<f32> {
    let (w, h) = size;
    let count = w as usize * h as usize;
    if count == 0 {
        return Vec::new();
    }
    let origin_rect = Rect {
        x: origin_ext[0],
        y: origin_ext[1],
        width: (origin_ext[2] - origin_ext[0]).max(0.0),
        height: (origin_ext[3] - origin_ext[1]).max(0.0),
    };
    let [a, b, c, d, e, f] = user_to_device;
    let use_luminance = layer.mode == MaskMode::Luminance;
    let extract = |pixels: &[u8]| -> Vec<f32> {
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| {
                if use_luminance {
                    ((0.2126 * f32::from(p[0])
                        + 0.7152 * f32::from(p[1])
                        + 0.0722 * f32::from(p[2]))
                        / 255.0)
                        .clamp(0.0, 1.0)
                } else {
                    f32::from(p[3]) / 255.0
                }
            })
            .collect()
    };
    let paint_onto = |canvas: &mut Canvas, clip_shape: Shape| {
        let repeat = (layer.repeat.x, layer.repeat.y);
        match &layer.image {
            LayerImage::Gradient(gradient) => {
                let tile = background_placement(origin_rect, None, layer, font_size);
                if let Some(ramp) = Ramp::new(canvas, gradient, tile, repeat, font_size, 1.0) {
                    canvas.fill_shape(clip_shape, &Paint::Ramp(ramp), None);
                }
            }
            LayerImage::Url(_) => {
                if let Some(img) = data_image {
                    paint_image(
                        canvas,
                        ImageDraw {
                            image: img,
                            placement: background_placement(
                                origin_rect,
                                Some(img),
                                layer,
                                font_size,
                            ),
                            area: clip_shape,
                            clip: None,
                            opacity: 1.0,
                            repeat,
                            video: None,
                            nearest: false,
                        },
                    );
                }
            }
            LayerImage::None | LayerImage::SvgMask(_) | LayerImage::SvgMaskScene(_) => {}
        }
    };
    // axis-aligned uniform scale renders directly into device-sized canvas without resampling
    if b == 0.0 && c == 0.0 && a > 0.0 && (a - d).abs() <= 1e-4 {
        let mut scratch = Canvas::device(w, h, a, Color::transparent());
        scratch.shift = (-e / a, -f / a);
        let full_user = Rect {
            x: -e / a,
            y: -f / a,
            width: w as f32 / a,
            height: h as f32 / a,
        };
        let clip_shape = match clip_ext {
            Some([cx0, cy0, cx1, cy1]) => Shape::square(Rect {
                x: cx0,
                y: cy0,
                width: (cx1 - cx0).max(0.0),
                height: (cy1 - cy0).max(0.0),
            }),
            None => Shape::square(full_user),
        };
        paint_onto(&mut scratch, clip_shape);
        let cov = extract(&scratch.pixels);
        recycle_layer(scratch.pixels);
        return cov;
    }
    let Some(inv) = crate::svg::invert(user_to_device) else {
        return vec![0.0_f32; count];
    };
    let corners = [
        (0.0_f32, 0.0_f32),
        (w as f32, 0.0),
        (0.0, h as f32),
        (w as f32, h as f32),
    ];
    let mut u_min_x = f32::INFINITY;
    let mut u_min_y = f32::INFINITY;
    let mut u_max_x = f32::NEG_INFINITY;
    let mut u_max_y = f32::NEG_INFINITY;
    for (px, py) in corners {
        let ux = inv[0] * px + inv[2] * py + inv[4];
        let uy = inv[1] * px + inv[3] * py + inv[5];
        u_min_x = u_min_x.min(ux);
        u_min_y = u_min_y.min(uy);
        u_max_x = u_max_x.max(ux);
        u_max_y = u_max_y.max(uy);
    }
    let user_bounds = Rect {
        x: u_min_x,
        y: u_min_y,
        width: (u_max_x - u_min_x).max(1.0),
        height: (u_max_y - u_min_y).max(1.0),
    };
    let scale = a.hypot(b).max(c.hypot(d)).clamp(0.5, 4.0);
    let mut scratch = Canvas::transparent(user_bounds, scale);
    let clip_shape = match clip_ext {
        Some([cx0, cy0, cx1, cy1]) => Shape::square(Rect {
            x: cx0,
            y: cy0,
            width: (cx1 - cx0).max(0.0),
            height: (cy1 - cy0).max(0.0),
        }),
        None => Shape::square(user_bounds),
    };
    paint_onto(&mut scratch, clip_shape);
    let mut out = vec![0.0_f32; count];
    let sw = scratch.width as usize;
    let sh = scratch.height as usize;
    for py in 0..h as usize {
        for px in 0..w as usize {
            let ux = inv[0] * (px as f32 + 0.5) + inv[2] * (py as f32 + 0.5) + inv[4];
            let uy = inv[1] * (px as f32 + 0.5) + inv[3] * (py as f32 + 0.5) + inv[5];
            let sx = ((ux - scratch.shift.0) * scratch.scale).floor() as isize;
            let sy = ((uy - scratch.shift.1) * scratch.scale).floor() as isize;
            if sx >= 0 && sy >= 0 && (sx as usize) < sw && (sy as usize) < sh {
                let idx = (sy as usize * sw + sx as usize) * 4;
                let p = &scratch.pixels[idx..idx + 4];
                out[py * w as usize + px] = if use_luminance {
                    ((0.2126 * f32::from(p[0])
                        + 0.7152 * f32::from(p[1])
                        + 0.0722 * f32::from(p[2]))
                        / 255.0)
                        .clamp(0.0, 1.0)
                } else {
                    f32::from(p[3]) / 255.0
                };
            }
        }
    }
    recycle_layer(scratch.pixels);
    out
}

// inline element backgrounds and borders sit under the text of their block
fn paint_inline_fragments(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    clip: Option<Rect>,
    inside: Around,
) {
    for fragment in layout_box.children.iter().filter(|child| child.inline) {
        if misses(fragment, inside, clip) {
            continue;
        }
        let rect = visual_rect_for(fragment, inside);
        let frag_runs = fragment.background_clip_text.then(|| {
            // an inline fragment stores its glyphs in its parent block's text runs
            layout_box
                .text
                .iter()
                .filter(|run| {
                    let mid_x = run.x + run.width * 0.5;
                    let mid_y = run.y + run.font_size * 0.5;
                    mid_x >= fragment.rect.x
                        && mid_x <= fragment.rect.right()
                        && mid_y >= fragment.rect.y
                        && mid_y <= fragment.rect.bottom()
                })
                .cloned()
                .collect::<Vec<_>>()
        });
        paint_box_surface_with_runs(
            canvas,
            fragment,
            frag_runs.as_deref(),
            images,
            clip,
            (inside.0, inside.1),
            rect,
            fragment.opacity,
        );
        paint_outline(canvas, fragment, rect, fragment.opacity, clip);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_box_surface_clipped(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    inline_runs: Option<&[TextRun]>,
    images: &[ImageLayer],
    clip: Option<Rect>,
    offset: (f32, f32),
    rect: Rect,
    opacity: f32,
) {
    let outer = Shape::from_rect(canvas.snap_rect(rect), layout_box.radii);
    let surface = outer.inset(layout_box.border.widths);
    let area = Rect {
        x: outer.x,
        y: outer.y,
        width: outer.width,
        height: outer.height,
    };
    let bounds = DeviceBounds::of(canvas, area, clip);
    canvas.push_glyph_mask(layout_box, inline_runs, bounds, offset);
    paint_backgrounds(canvas, layout_box, images, outer, surface, opacity, clip);
    canvas.pop_mask();
}

fn paint_box_text(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    clip: Option<Rect>,
    offset: (f32, f32),
    prose_selections: &[ProseSpan],
) {
    if !layout_box.visible {
        return;
    }
    // a one-line field shows its text between its paddings
    let clip = match layout_box.control_insets.as_deref() {
        Some((left, right, _)) if layout_box.tag == "input" => {
            let area = Rect {
                x: layout_box.rect.x + offset.0 + left,
                y: layout_box.rect.y + offset.1,
                width: (layout_box.rect.width - left - right).max(0.0),
                height: layout_box.rect.height,
            };
            let Some(area) = intersect_clip(clip, area) else {
                return;
            };
            Some(area)
        }
        _ => clip,
    };
    let Around(left, top) = layout_box.inside(offset);
    let offset = (left, top);
    let highlights =
        paint_highlight_backgrounds(canvas, layout_box, prose_selections, clip, offset);
    let mut selected = paint_prose_selection(canvas, layout_box, prose_selections, clip, offset);
    paint_control_selection(canvas, layout_box, clip, offset, &mut selected);
    for (index, run) in layout_box.text.iter().enumerate() {
        let first = highlights.partition_point(|(at, ..)| *at < index);
        let count = highlights[first..].partition_point(|(at, ..)| *at == index);
        match &highlights[first..first + count] {
            [] => paint_text(canvas, run, clip, offset),
            pieces => paint_highlighted_text(canvas, run, pieces, clip, offset),
        }
    }
    // selected text takes the ::selection color, drawn again inside the highlight
    if let Some(color) = layout_box.selection_color {
        for (index, area) in selected {
            let run = TextRun {
                color,
                ..layout_box.text[index].clone()
            };
            if let Some(area) = intersect_clip(clip, area) {
                paint_text(canvas, &run, Some(area), offset);
            }
        }
    }
    paint_control_caret(canvas, layout_box, clip, offset);
    paint_prose_caret(canvas, layout_box, prose_selections, clip, offset);
}

// where a span covers a run, from its first selected character to its last
fn span_area(run: &TextRun, span: &ProseSpan, offset: (f32, f32)) -> Option<Rect> {
    if run.node != Some(span.node) || run.text.trim().is_empty() {
        return None;
    }
    let (start, end) = run.selected_units(span.start, span.end, span.continued)?;
    let fonts = crate::font::active_fonts();
    let height = if fonts.is_builtin() {
        text_advance(run.font_size) / 6.0 * 7.0
    } else {
        run.font_size.max(1.0)
    };
    // the highlight spans the visual cluster range, reversing on rtl runs and keeping
    // ligated indic syllables atomic
    let (left, right) = crate::layout::run_selection_span(run, start, end, &fonts);
    let length = (right - left).max(0.0);
    let (x, y) = (run.x + offset.0, run.y + offset.1);
    Some(if run.writing_mode.is_vertical() {
        Rect {
            x,
            y: y + left,
            width: height,
            height: length,
        }
    } else {
        Rect {
            x: x + left,
            y,
            width: length,
            height,
        }
    })
}

type HighlightPiece = (usize, Rect, crate::layout::HighlightStyle);

// fills behind the runs custom highlights cover, and lists the pieces by run, lowest first
fn paint_highlight_backgrounds(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    prose_selections: &[ProseSpan],
    clip: Option<Rect>,
    offset: (f32, f32),
) -> Vec<HighlightPiece> {
    let mut pieces = Vec::new();
    if prose_selections.iter().all(|span| span.highlight.is_none()) {
        return pieces;
    }
    for (index, run) in layout_box.text.iter().enumerate() {
        let Some(node) = run.node else {
            continue;
        };
        if clip.is_some_and(|clip| intersect_clip(Some(clip), text_run_ink(run, offset)).is_none())
        {
            continue;
        }
        for span in spans_in(prose_selections, node) {
            let Some((_, style)) = span.highlight else {
                continue;
            };
            let Some(area) = span_area(run, span, offset) else {
                continue;
            };
            if let Some(color) = style.background {
                fill_rect_optional(canvas, area.x, area.y, area.width, area.height, color, clip);
            }
            pieces.push((index, area, style));
        }
    }
    pieces
}

// draws a run once, cut where highlights start and end, each stretch in its topmost color
fn paint_highlighted_text(
    canvas: &mut Canvas,
    run: &TextRun,
    pieces: &[HighlightPiece],
    clip: Option<Rect>,
    offset: (f32, f32),
) {
    const FAR: f32 = 1.0e6;
    let vertical = run.writing_mode.is_vertical();
    let reach = |area: &Rect| {
        if vertical {
            (area.y, area.y + area.height)
        } else {
            (area.x, area.x + area.width)
        }
    };
    let stretch = |from: f32, to: f32| {
        let area = if vertical {
            Rect {
                x: -FAR,
                y: from,
                width: 2.0 * FAR,
                height: to - from,
            }
        } else {
            Rect {
                x: from,
                y: -FAR,
                width: to - from,
                height: 2.0 * FAR,
            }
        };
        match clip {
            Some(clip) => intersect_clip(Some(clip), area),
            None => Some(area),
        }
    };
    let mut cuts = vec![-FAR, FAR];
    for (_, area, _) in pieces {
        let (from, to) = reach(area);
        cuts.extend([from, to]);
    }
    cuts.sort_by(f32::total_cmp);
    cuts.dedup();
    // neighbors that look the same are one stretch, so no glyph is cut without need
    let mut stretches: Vec<(f32, f32, Color, crate::css::TextShadowList)> = Vec::new();
    // a highlight's own lines take the color the text has with it on top
    let mut lines = Vec::new();
    for pair in cuts.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        let mut color = run.color;
        let mut shadows = run.decoration.shadows;
        for (_, area, style) in pieces {
            let (start, end) = reach(area);
            if start <= from && to <= end {
                color = style.color.unwrap_or(color);
                if !style.decoration.shadows.is_empty() {
                    shadows = style.decoration.shadows;
                }
                if style.decoration.has_lines() {
                    lines.push((from, to, color, style.decoration));
                }
            }
        }
        match stretches.last_mut() {
            Some(last) if last.2 == color && last.3 == shadows => last.1 = to,
            _ => stretches.push((from, to, color, shadows)),
        }
    }
    let mut decoration = run.decoration;
    // the element's own lines keep its color under a highlight that recolors the text
    decoration.color = decoration.color.or(Some(run.color));
    for &(from, to, color, shadows) in &stretches {
        let Some(area) = stretch(from, to) else {
            continue;
        };
        let run = TextRun {
            color,
            decoration: crate::css::TextDecoration {
                shadows,
                ..decoration
            },
            ..run.clone()
        };
        paint_text(canvas, &run, Some(area), offset);
    }
    for (from, to, color, decoration) in lines {
        if let Some(area) = stretch(from, to) {
            let run = TextRun {
                color,
                decoration,
                ..run.clone()
            };
            paint_decoration_lines(canvas, &run, Some(area), offset);
        }
    }
}

// highlights the selected UTF-16 span of runs that carry a DOM text node
fn paint_prose_selection(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    prose_selections: &[ProseSpan],
    clip: Option<Rect>,
    offset: (f32, f32),
) -> Vec<(usize, Rect)> {
    let mut selected = Vec::new();
    for span in prose_selections {
        if span.highlight.is_some() {
            continue;
        }
        for (index, run) in layout_box.text.iter().enumerate() {
            let Some(area) = span_area(run, span, offset) else {
                continue;
            };
            fill_rect_optional(
                canvas,
                area.x,
                area.y,
                area.width,
                area.height,
                layout_box.selection.unwrap_or(SELECTION_BACKGROUND),
                clip,
            );
            selected.push((index, area));
        }
    }
    selected
}

const SELECTION_BACKGROUND: Color = Color::opaque(170, 205, 238);

fn width_within_run(run: &TextRun, units: usize, fonts: &crate::font::FontSet) -> f32 {
    // a tab, or a space that justifies its line, is wider than its character
    if run.text == " " && units > 0 {
        return run.width;
    }
    let mut consumed = 0;
    let mut prefix = String::new();
    for character in run.text.chars() {
        if consumed >= units {
            break;
        }
        prefix.push(character);
        consumed += character.len_utf16();
    }
    // the prefix measured as the run draws it, shaped and spaced
    if !fonts.is_builtin() {
        let shaped = fonts.shape(
            &prefix,
            run.font_stack,
            run.font_size,
            run.font,
            run.letter_spacing == 0.0,
        );
        return shaped.width + run.letter_spacing * shaped.glyphs.len() as f32;
    }
    let mut width = 0.0;
    let mut consumed = 0;
    for character in run.text.chars() {
        if consumed >= units {
            break;
        }
        width +=
            fonts.advance(character, run.font_stack, run.font_size, run.font) + run.letter_spacing;
        consumed += character.len_utf16();
    }
    width
}

fn prose_selections_for_box(
    layout_box: &LayoutBox,
    prose_selections: &[ProseSpan],
) -> Vec<ProseSpan> {
    if prose_selections.is_empty() {
        return Vec::new();
    }
    let mut nodes: Vec<_> = layout_box.text.iter().filter_map(|run| run.node).collect();
    if prose_selections.iter().any(|span| span.caret.is_some()) {
        nodes.push(layout_box.node);
        nodes.extend(line_breaks(layout_box).map(|child| child.node));
    }
    nodes.sort_unstable();
    nodes.dedup();
    nodes
        .into_iter()
        .flat_map(|node| spans_in(prose_selections, node))
        .cloned()
        .collect()
}

// the spans of one text node, out of a list grouped by node
fn spans_in(spans: &[ProseSpan], node: crate::dom::NodeId) -> &[ProseSpan] {
    let first = spans.partition_point(|span| span.node < node);
    let count = spans[first..].partition_point(|span| span.node == node);
    &spans[first..first + count]
}

fn paint_control_selection(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    clip: Option<Rect>,
    offset: (f32, f32),
    selected: &mut Vec<(usize, Rect)>,
) {
    let Some(&(start, end, _)) = layout_box.control_selection.as_deref() else {
        return;
    };
    if layout_box.control_insets.is_none() || start == end {
        return;
    }
    let fonts = crate::font::active_fonts();
    for (index, run) in layout_box.text.iter().enumerate() {
        let run_start = run.node_offset;
        let selected_start = start.max(run_start);
        let selected_end = end.min(run_start + run.source_len);
        if selected_start >= selected_end {
            continue;
        }
        let (from, to) = crate::layout::run_selection_span(
            run,
            selected_start - run_start,
            selected_end - run_start,
            &fonts,
        );
        let area = Rect {
            x: run.x + offset.0 + from,
            y: run.y + offset.1,
            width: (to - from).max(0.0),
            height: fonts
                .metrics(run.font_stack, run.font_size, run.font)
                .content_height()
                .max(1.0),
        };
        fill_rect_optional(
            canvas,
            area.x,
            area.y,
            area.width,
            area.height,
            layout_box.selection.unwrap_or(SELECTION_BACKGROUND),
            clip,
        );
        if layout_box.selection_color.is_some() {
            selected.push((index, area));
        }
    }
}

fn paint_control_caret(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    clip: Option<Rect>,
    offset: (f32, f32),
) {
    if !layout_box.control_focused {
        return;
    }
    let Some(value) = &layout_box.control_value else {
        return;
    };
    let Some(&(_, right, caret_color)) = layout_box.control_insets.as_deref() else {
        return;
    };
    let caret = match layout_box.control_selection.as_deref() {
        Some(&(start, end, _)) if start != end => return,
        Some(&(start, _, _)) => start,
        None => value.encode_utf16().count(),
    };
    let Some((x, run)) = control_text_position(layout_box, caret) else {
        return;
    };
    // past text that fills the field, the caret stands on its edge
    let edge = layout_box.rect.right() - right + layout_box.scroll_offset.0;
    let x = x.min(edge - 1.0);
    fill_rect_optional(
        canvas,
        x + offset.0,
        run.y + offset.1,
        1.0,
        crate::font::active_fonts()
            .metrics(run.font_stack, run.font_size, run.font)
            .content_height()
            .max(1.0),
        caret_color,
        clip,
    );
}

fn line_breaks(layout_box: &LayoutBox) -> impl Iterator<Item = &LayoutBox> {
    layout_box
        .children
        .iter()
        .map(|child| &**child)
        .filter(|child| child.inline && child.tag == "br")
}

// the caret of an editing host, in its text, at the br of an empty line or in an empty block
fn paint_prose_caret(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    spans: &[ProseSpan],
    clip: Option<Rect>,
    offset: (f32, f32),
) {
    let Some((span, color)) = spans
        .iter()
        .find_map(|span| span.caret.map(|(_, color)| (span, color)))
    else {
        return;
    };
    let height = |stack, size, font| {
        crate::font::active_fonts()
            .metrics(stack, size, font)
            .content_height()
            .max(1.0)
    };
    let of_node = || {
        layout_box
            .text
            .iter()
            .filter(|run| run.node == Some(span.node))
    };
    let (x, y, height) = if let Some((x, run)) = text_position(of_node, span.start) {
        (x, run.y, height(run.font_stack, run.font_size, run.font))
    } else if let Some(line_break) =
        line_breaks(layout_box).find(|line_break| line_break.node == span.node)
    {
        let rect = line_break.rect;
        (rect.x, rect.y, rect.height)
    } else if layout_box.node == span.node && !layout_box.inline {
        let widths = layout_box.border.widths;
        (
            layout_box.rect.x + widths.left,
            layout_box.rect.y + widths.top,
            height(
                crate::font::FontStack::default(),
                layout_box.font_size,
                crate::font::FontStyle::NORMAL,
            ),
        )
    } else {
        return;
    };
    fill_rect_optional(canvas, x + offset.0, y + offset.1, 1.0, height, color, clip);
}

fn control_text_position(layout_box: &LayoutBox, offset: usize) -> Option<(f32, &TextRun)> {
    text_position(|| layout_box.text.iter(), offset)
}

fn text_position<'run, Runs: DoubleEndedIterator<Item = &'run TextRun>>(
    runs: impl Fn() -> Runs,
    offset: usize,
) -> Option<(f32, &'run TextRun)> {
    let end = |run: &TextRun| run.node_offset + run.source_len;
    let hit = runs()
        .find(|run| offset >= run.node_offset && offset < end(run))
        .or_else(|| runs().find(|run| offset >= run.node_offset && offset <= end(run)))
        .or_else(|| runs().next_back())?;
    let local = offset.saturating_sub(hit.node_offset).min(hit.source_len);
    let fonts = crate::font::active_fonts();
    Some((hit.x + crate::layout::run_caret_x(hit, local, &fonts), hit))
}

// the width of a run's first characters as the font draws them
pub(crate) fn width_of_characters(run: &TextRun, characters: usize) -> f32 {
    let fonts = crate::font::active_fonts();
    if fonts.is_builtin() && run.text != " " {
        return characters as f32 * text_advance(run.font_size);
    }
    let units = run.text.chars().take(characters).map(char::len_utf16).sum();
    width_within_run(run, units, &fonts)
}

fn text_advance(font_size: f32) -> f32 {
    (font_size / 9.0).round().max(1.0) * 6.0
}

pub(crate) fn utf16_char_offset(value: &str, offset: usize) -> usize {
    let mut units = 0;
    let mut characters = 0;
    for character in value.chars() {
        let length = character.len_utf16();
        if units + length > offset {
            break;
        }
        units += length;
        characters += 1;
    }
    characters
}

fn paint_scrollbars(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    (offset, opacity): ((f32, f32), f32),
    clip: Option<Rect>,
) {
    if !layout_box.visible || canvas.leaves_out_bars_of(layout_box) {
        return;
    }
    paint_bars(canvas, layout_box, images, (offset, opacity), clip);
    paint_resize_grip(canvas, layout_box, (offset, opacity), clip);
}

// the two strokes chromium draws in the padding corner a resizable box drags from
fn paint_resize_grip(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    (offset, opacity): ((f32, f32), f32),
    clip: Option<Rect>,
) {
    if layout_box.resize == crate::css::Resize::None {
        return;
    }
    let border = layout_box.border.widths;
    let right = layout_box.rect.right() - border.right + offset.0;
    let bottom = layout_box.rect.bottom() - border.bottom + offset.1;
    let color = Color::rgba(0, 0, 0, (153.0 * opacity).round() as u8);
    for (start, length) in [(9.0, 7), (5.0, 3)] {
        for step in 0..length {
            let step = step as f32;
            fill_rect_optional(
                canvas,
                right - 3.0 - step,
                bottom - start + step,
                1.0,
                1.0,
                color,
                clip,
            );
        }
    }
}

fn paint_bars(
    canvas: &mut Canvas,
    layout_box: &LayoutBox,
    images: &[ImageLayer],
    (offset, opacity): ((f32, f32), f32),
    clip: Option<Rect>,
) {
    let overlay = match &layout_box.scrollbar {
        Scrollbar::Overlay { opacity: 0, .. } => return,
        Scrollbar::Overlay {
            opacity,
            expanded,
            thin,
            ..
        } => Some((*opacity, *expanded, *thin)),
        _ => None,
    };
    let metrics = scrollbar_metrics(layout_box);
    let bars = [
        (metrics.vertical_track, true),
        (metrics.horizontal_track, false),
    ];
    let gripped = layout_box.resize != crate::css::Resize::None;
    let corner = match bars {
        [(Some(vertical), _), (Some(horizontal), _)] => Some(Rect {
            x: vertical.x,
            y: horizontal.y,
            width: vertical.width,
            height: horizontal.height,
        }),
        [(Some(vertical), _), (None, _)] if gripped => Some(Rect {
            y: vertical.bottom(),
            height: vertical.width,
            ..vertical
        }),
        [(None, _), (Some(horizontal), _)] if gripped => Some(Rect {
            x: horizontal.right(),
            width: horizontal.height,
            ..horizontal
        }),
        _ => None,
    }
    .map(|corner| translate_rect(corner, offset));
    // a bar with nothing to scroll, as overflow: scroll shows, has no thumb
    let span = user_scroll_span(layout_box);
    let movable = |vertical: bool| if vertical { span.y } else { span.x } != (0.0, 0.0);
    let placed = |vertical: bool| {
        thumb_placement(layout_box, &metrics, vertical).map(|placement| ThumbPlacement {
            region: translate_rect(placement.region, offset),
            thumb: translate_rect(placement.thumb, offset),
            ..placement
        })
    };
    let (thumb_color, track_color) = match &layout_box.scrollbar {
        Scrollbar::Hidden => return,
        Scrollbar::Styled(parts) => {
            let mut surface = |pseudo: PseudoElement, style: &Style, rect: Rect| {
                let part = part_box(
                    layout_box.node,
                    pseudo,
                    style,
                    rect,
                    (layout_box.font_size, layout_box.cursor),
                );
                // chromium draws scrollbar parts without their filter
                paint_box_surface(
                    canvas,
                    &part,
                    images,
                    clip,
                    (0.0, 0.0),
                    rect,
                    opacity * part.opacity,
                );
            };
            for (track, vertical) in bars {
                let Some(track) = track.map(|track| translate_rect(track, offset)) else {
                    continue;
                };
                let (bar, own_track, thumb) = if vertical {
                    (&parts.bar.0, &parts.track.0, &parts.thumb.0)
                } else {
                    (&parts.bar.1, &parts.track.1, &parts.thumb.1)
                };
                surface(PseudoElement::Scrollbar, bar, track);
                if let Some(style) = own_track {
                    surface(PseudoElement::ScrollbarTrack, style, track);
                }
                if let (Some(style), Some(placement)) = (thumb, placed(vertical))
                    && movable(vertical)
                {
                    surface(PseudoElement::ScrollbarThumb, style, placement.thumb);
                }
            }
            match (corner, &parts.corner) {
                (Some(corner), Some(style)) => {
                    surface(PseudoElement::ScrollbarCorner, style, corner);
                }
                (Some(corner), None) => {
                    canvas.fill_shape(
                        Shape::square(corner),
                        &Paint::Solid(Color::WHITE.scale_alpha(opacity)),
                        clip,
                    );
                }
                (None, _) => {}
            }
            return;
        }
        Scrollbar::Overlay { colors, dark, .. } => colors.unwrap_or_else(|| {
            if *dark {
                (Color::rgba(255, 255, 255, 139), Color::opaque(44, 44, 44))
            } else {
                (Color::rgba(0, 0, 0, 114), Color::opaque(252, 252, 252))
            }
        }),
        Scrollbar::Standard {
            colors: Some(colors),
            ..
        } => *colors,
        Scrollbar::Native | Scrollbar::Standard { .. } => {
            (Color::opaque(139, 139, 139), Color::opaque(252, 252, 252))
        }
    };
    let opacity = opacity * overlay.map_or(1.0, |(alpha, _, _)| f32::from(alpha) / 255.0);
    let solid = |color: Color| Paint::Solid(color.scale_alpha(opacity));
    for (track, vertical) in bars {
        let (Some(track), Some(placement)) = (track, placed(vertical)) else {
            continue;
        };
        let track = translate_rect(track, offset);
        let draw_thumb = |canvas: &mut Canvas, thumb: Rect| {
            let radius = thumb.width.min(thumb.height) / 2.0;
            canvas.fill_shape(
                Shape::from_rect(thumb, [(radius, radius); 4]),
                &solid(thumb_color),
                clip,
            );
        };
        let mut rail = track;
        if let Some((_, expanded, thin)) = overlay {
            if !movable(vertical) {
                continue;
            }
            if expanded != Some(vertical) {
                let mut thumb = placement.thumb;
                let scale = canvas.scale;
                let across = if vertical { thumb.width } else { thumb.height };
                let width = (across * scale * 0.4).ceil() / scale;
                let inset = crate::font::round_to_device(if thin { 2.0 } else { 3.0 });
                if vertical {
                    thumb.width = width.min(thumb.width);
                    if !layout_box.from_right || layout_box.is_document() {
                        thumb.x = (track.right() - inset - thumb.width).max(thumb.x);
                    }
                } else {
                    thumb.height = width.min(thumb.height);
                    thumb.y = (track.bottom() - inset - thumb.height).max(thumb.y);
                }
                draw_thumb(canvas, thumb);
                continue;
            }
            if vertical {
                rail.x += 1.0;
                rail.width = (rail.width - 2.0).max(0.0);
            } else {
                rail.y += 1.0;
                rail.height = (rail.height - 2.0).max(0.0);
            }
        }
        canvas.fill_shape(Shape::square(rail), &solid(track_color), clip);
        // fluent arrows: a triangle in each end button pointing out of the bar
        let (thickness, start, end) = if vertical {
            (track.width, track.y, track.y + track.height)
        } else {
            (track.height, track.x, track.x + track.width)
        };
        let middle = if vertical {
            track.x + thickness / 2.0
        } else {
            track.y + thickness / 2.0
        };
        let button = placement.button;
        for (apex, base) in [
            (start + 0.4 * button, start + 0.8 * button),
            (end - 0.4 * button, end - 0.8 * button),
        ] {
            fill_arrow(
                canvas,
                (apex, base),
                (middle, 0.3 * thickness),
                vertical,
                &solid(thumb_color),
                clip,
            );
        }
        if !movable(vertical) {
            continue;
        }
        draw_thumb(canvas, placement.thumb);
    }
    if overlay.is_none()
        && let Some(corner) = corner
    {
        canvas.fill_shape(Shape::square(corner), &solid(track_color), clip);
    }
}

#[cfg(feature = "media")]
fn paint_media_controls(
    canvas: &mut Canvas,
    rect: Rect,
    state: crate::media_controls::Display,
    opacity: f32,
    clip: Option<Rect>,
) {
    use crate::media_controls::{Bar, Kind, Rail};
    if !state.visible {
        return;
    }
    let bar = Bar::new(rect, state.kind);
    let Some(clip) = intersect_clip(clip, bar.rect) else {
        return;
    };
    let clip = Some(clip);
    let cy = bar.rect.y + bar.rect.height / 2.0;
    let (base, ink, track, accent) = if state.kind != Kind::Audio {
        (
            Color::rgba(15, 20, 29, 215),
            Color::WHITE,
            Color::rgba(255, 255, 255, 80),
            Color::opaque(132, 199, 255),
        )
    } else {
        (
            Color::opaque(240, 243, 247),
            Color::opaque(32, 43, 59),
            Color::opaque(197, 205, 216),
            Color::opaque(27, 103, 197),
        )
    };
    let solid = |color: Color| Paint::Solid(color.scale_alpha(opacity));
    let fill = |canvas: &mut Canvas, rect: Rect, radius: f32, color| {
        canvas.fill_shape(
            Shape::from_rect(rect, [(radius, radius); 4]),
            &solid(color),
            clip,
        );
    };
    fill(
        canvas,
        bar.rect,
        bar.rect.height.min(bar.rect.width) / 2.0,
        base,
    );
    let block = |canvas: &mut Canvas, x, y, width, height, color| {
        fill(
            canvas,
            Rect {
                x,
                y,
                width,
                height,
            },
            1.0,
            color,
        );
    };
    let ink = if state.enabled {
        ink
    } else {
        ink.scale_alpha(0.45)
    };
    if state.playing {
        for x in [bar.play - 6.0, bar.play + 2.0] {
            block(canvas, x, cy - 7.0, 4.0, 14.0, ink);
        }
    } else {
        fill_arrow(
            canvas,
            (bar.play + 8.0, bar.play - 5.0),
            (cy, 8.0),
            false,
            &solid(ink),
            clip,
        );
    }
    let slider = |canvas: &mut Canvas, rail: Rail, value: Option<f32>| {
        let line = Rect {
            x: rail.start,
            y: cy - 2.0,
            width: rail.end - rail.start,
            height: 4.0,
        };
        fill(canvas, line, 2.0, track);
        if let Some(value) = value {
            let width = value.clamp(0.0, 1.0) * line.width;
            fill(canvas, Rect { width, ..line }, 2.0, accent);
            fill(
                canvas,
                Rect {
                    x: line.x + width - 5.5,
                    y: cy - 5.5,
                    width: 11.0,
                    height: 11.0,
                },
                5.5,
                accent,
            );
        }
    };
    if let Some(rail) = bar.seek {
        slider(
            canvas,
            rail,
            (state.duration > 0.0).then_some(state.progress),
        );
    }
    if let Some(x) = bar.mute {
        block(canvas, x - 10.0, cy - 3.5, 6.0, 7.0, ink);
        fill_arrow(canvas, (x - 8.0, x), (cy, 8.0), false, &solid(ink), clip);
        if state.volume == 0.0 {
            for i in -3..=3 {
                let t = i as f32;
                for y in [cy - t, cy + t] {
                    block(canvas, x + 5.0 + t, y - 1.0, 2.0, 2.0, ink);
                }
            }
        } else {
            for r in [5, 9] {
                if r == 9 && state.volume <= 0.5 {
                    break;
                }
                for i in -r * 2 / 3..=r * 2 / 3 {
                    let dx = ((r * r - i * i) as f32).sqrt();
                    block(canvas, x + dx - 1.0, cy + i as f32 - 1.0, 2.0, 2.0, ink);
                }
            }
        }
    }
    if let Some(rail) = bar.volume {
        slider(canvas, rail, state.enabled.then_some(state.volume));
    }
    if let Some(cx) = bar.fullscreen {
        let inset = if state.kind == Kind::Fullscreen {
            2.0
        } else {
            7.0
        };
        for dx in [-1.0, 1.0] {
            for dy in [-1.0, 1.0] {
                block(
                    canvas,
                    cx + dx * 4.5 - 3.5,
                    cy + dy * inset - 1.0,
                    7.0,
                    2.0,
                    ink,
                );
                block(
                    canvas,
                    cx + dx * inset - 1.0,
                    cy + dy * 4.5 - 3.5,
                    2.0,
                    7.0,
                    ink,
                );
            }
        }
    }
    if let Some(x) = bar.time {
        let stamp = |seconds: u32| {
            if seconds >= 3600 {
                format!(
                    "{}:{:02}:{:02}",
                    seconds / 3600,
                    seconds / 60 % 60,
                    seconds % 60
                )
            } else {
                format!("{}:{:02}", seconds / 60, seconds % 60)
            }
        };
        let text = if state.duration.is_infinite() && state.elapsed == 0 {
            "LIVE".to_owned()
        } else if state.duration.is_infinite() {
            format!("-{} / LIVE", stamp(state.elapsed))
        } else if state.duration > 0.0 {
            format!(
                "{} / {}",
                stamp(state.elapsed),
                stamp(state.duration as u32)
            )
        } else {
            stamp(state.elapsed)
        };
        let run = TextRun {
            text,
            x,
            y: cy - 7.0,
            width: 103.0,
            font_size: 12.0,
            letter_spacing: 0.0,
            font_stack: crate::font::intern_font_stack("Arial, sans-serif"),
            color: ink.scale_alpha(opacity),
            font: crate::font::FontStyle::NORMAL,
            node: None,
            node_offset: 0,
            source_len: 0,
            rtl: false,
            writing_mode: crate::css::WritingMode::HorizontalTb,
            text_orientation: crate::css::TextOrientation::Mixed,
            decoration: Default::default(),
            line_advance: 0.0,
            relative_y: 0.0,
        };
        paint_text(canvas, &run, clip, (0.0, 0.0));
    }
}

// captions sit on the bottom of the box, or above the control bar while it shows
fn caption_floor(layout_box: &LayoutBox, content: Rect) -> f32 {
    #[cfg(feature = "media")]
    if let Some(ControlPaint::Media(state)) = layout_box.control
        && state.visible
        && state.kind != crate::media_controls::Kind::Audio
    {
        return crate::media_controls::Bar::new(content, state.kind).rect.y - 8.0;
    }
    let _ = layout_box;
    content.y + content.height
}

// caption lines stack up from a floor in a video's content box, each centered on a dark band,
// at a font size of 5% of the box's smaller side as chromium draws them
fn paint_captions(
    canvas: &mut Canvas,
    content: Rect,
    floor: f32,
    lines: &[String],
    opacity: f32,
    clip: Option<Rect>,
) {
    let size = content.width.min(content.height) * 0.05;
    let stack = crate::font::intern_font_stack("sans-serif");
    let fonts = crate::font::active_fonts();
    let ascent = fonts.ascent(stack, size);
    let descent = fonts.descent(stack, size);
    let band = (size * 1.2).ceil();
    let mut bottom = floor;
    // text over the translucent band takes grayscale antialiasing, as chromium gives it
    let opaque = std::mem::replace(&mut canvas.opaque, false);
    let measure = |text: &str| fonts.measure(text, stack, size, crate::font::FontStyle::NORMAL);
    // a line wider than the box breaks between words, as the cue box wraps it
    let mut wrapped: Vec<String> = Vec::new();
    for line in lines {
        let mut current = String::new();
        for word in line.split(' ') {
            let joined = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };
            if !current.is_empty() && measure(&joined) > content.width {
                wrapped.push(std::mem::replace(&mut current, word.to_string()));
            } else {
                current = joined;
            }
        }
        wrapped.push(current);
    }
    for line in wrapped.iter().rev() {
        let width = measure(line);
        let x = content.x + (content.width - width) / 2.0;
        let top = bottom - band;
        let back = Rect {
            x,
            y: top,
            width,
            height: band,
        };
        if let Some(area) = intersect_clip(clip, back) {
            canvas.fill_shape(
                Shape::square(area),
                &Paint::Solid(Color::rgba(0, 0, 0, 191).scale_alpha(opacity)),
                clip,
            );
        }
        let run = TextRun {
            text: line.clone(),
            x,
            y: top + (band - ascent - descent) / 2.0,
            width,
            font_size: size,
            letter_spacing: 0.0,
            font_stack: stack,
            color: Color::WHITE.scale_alpha(opacity),
            font: crate::font::FontStyle::NORMAL,
            node: None,
            node_offset: 0,
            source_len: 0,
            rtl: false,
            writing_mode: crate::css::WritingMode::HorizontalTb,
            text_orientation: crate::css::TextOrientation::Mixed,
            decoration: Default::default(),
            line_advance: 0.0,
            relative_y: 0.0,
        };
        paint_text(canvas, &run, clip, (0.0, 0.0));
        bottom = top;
    }
    canvas.opaque = opaque;
}

// past this whole numbers no longer all have an f32 of their own, and nothing is in view
const FAR_OUT: f32 = 8_388_608.0;

// a triangle from an apex to a base centered across the bar, built from one-pixel slabs whose
// fractional ends antialias its slopes
fn fill_arrow(
    canvas: &mut Canvas,
    (apex, base): (f32, f32),
    (middle, half_width): (f32, f32),
    vertical: bool,
    paint: &Paint,
    clip: Option<Rect>,
) {
    let height = (base - apex).abs();
    if height <= 0.0 {
        return;
    }
    let (low, high) = (apex.min(base), apex.max(base));
    // so far out one pixel is less than a coordinate can tell apart
    if low.abs().max(high.abs()) >= FAR_OUT {
        return;
    }
    let mut along = low.floor();
    while along < high {
        let (from, to) = (along.max(low), (along + 1.0).min(high));
        let spread = half_width * ((from + to) / 2.0 - apex).abs() / height;
        let slab = if vertical {
            Rect {
                x: middle - spread,
                y: from,
                width: 2.0 * spread,
                height: to - from,
            }
        } else {
            Rect {
                x: from,
                y: middle - spread,
                width: to - from,
                height: 2.0 * spread,
            }
        };
        canvas.fill_shape(Shape::square(slab), paint, clip);
        along += 1.0;
    }
}

// an image mapped onto `placement` in layout space and painted only inside `area`,
// tiled across the area along the axes that repeat; a video's frame may become a plane
#[derive(Clone, Copy)]
struct ImageDraw<'a> {
    image: &'a Image,
    placement: Rect,
    area: Shape,
    clip: Option<Rect>,
    opacity: f32,
    repeat: (bool, bool),
    video: Option<crate::dom::NodeId>,
    nearest: bool,
}

fn paint_image(canvas: &mut Canvas, draw: ImageDraw<'_>) {
    let _profile = crate::profile::scope("paint: image");
    if draw.image.vector.is_some()
        && draw.placement.width > 0.0
        && draw.placement.height > 0.0
        && draw.opacity > 0.0
        && paint_vector(canvas, &draw)
    {
        return;
    }
    let ImageDraw {
        image,
        placement,
        area,
        clip,
        opacity,
        repeat,
        video,
        nearest,
    } = draw;
    if placement.width <= 0.0
        || placement.height <= 0.0
        || image.width == 0
        || image.height == 0
        || opacity <= 0.0
    {
        return;
    }
    let scale = canvas.scale;
    let shift = canvas.shift;
    let area_device = canvas.device_shape(area);
    let rounded = !area_device.is_square();
    let mut bounds = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: area.height,
    };
    if !repeat.0 {
        bounds = intersect_rect(
            bounds,
            Rect {
                y: bounds.y,
                height: bounds.height,
                ..placement
            },
        );
    }
    if !repeat.1 {
        bounds = intersect_rect(
            bounds,
            Rect {
                x: bounds.x,
                width: bounds.width,
                ..placement
            },
        );
    }
    let Some(bounds) = intersect_clip(clip, bounds) else {
        return;
    };
    // float error puts an edge that was snapped to a pixel a little to either side of it
    const ERROR: f32 = 1.0 / 128.0;
    let first = |at: f32| (at * scale + ERROR).floor().max(0.0) as u32;
    let end = |at: f32, limit: u32| (at * scale - ERROR).ceil().clamp(0.0, limit as f32) as u32;
    let left = first(bounds.x - shift.0);
    let top = first(bounds.y - shift.1);
    let right = end(bounds.x - shift.0 + bounds.width, canvas.width);
    let bottom = end(bounds.y - shift.1 + bounds.height, canvas.height);
    let origin = (
        (placement.x - shift.0) * scale,
        (placement.y - shift.1) * scale,
    );
    let step = (
        image.width as f32 / (placement.width * scale),
        image.height as f32 / (placement.height * scale),
    );
    let device = [left, top, right, bottom];
    let plain = !rounded && opacity >= 1.0 && canvas.masks.is_empty();
    // a plane goes under its box, which the opaque canvas gives up as far as the frame would
    // cover it, so what is drawn over blends as over a painted frame; planes never overlap,
    // which keeps their order out of the presenter
    if let Some(node) = video
        && let Some(planes) = &mut canvas.planes
        && !planes
            .iter()
            .any(|plane| plane.node != node && overlaps(plane.bounds, device))
    {
        planes.retain(|plane| plane.node != node);
        if left >= right || top >= bottom {
            return;
        }
        planes.push(Plane {
            node,
            size: (image.width, image.height),
            bounds: device,
            origin,
            scale: (1.0 / step.0, 1.0 / step.1),
        });
        let stride = canvas.width as usize * 4;
        for row in top..bottom {
            let start = row as usize * stride;
            let pixels = &mut canvas.pixels[start + left as usize * 4..start + right as usize * 4];
            if plain {
                pixels.fill(0);
                continue;
            }
            for (column, pixel) in (left..right).zip(pixels.as_chunks_mut::<4>().0) {
                let point = (column as f32 + 0.5, row as f32 + 0.5);
                let shape = if rounded {
                    area_device.coverage(point)
                } else {
                    1.0
                };
                let cover = opacity * shape * mask_coverage(&canvas.masks, point);
                let keep = 255 - (cover.clamp(0.0, 1.0) * 255.0).round() as u32;
                for channel in pixel {
                    *channel = (u32::from(*channel) * keep / 255) as u8;
                }
            }
        }
        return;
    }
    // a frame left on the gpu is read back and painted once paint finds it is no plane
    if image.pixels.len() < image.width as usize * image.height as usize {
        return;
    }
    let [left, top, right, bottom] = canvas.within_masks(device);
    if left >= right || top >= bottom {
        return;
    }
    // whole-pixel placement at the image's own resolution copies pixels directly
    let aligned = (step.0 - 1.0).abs() < 1e-4
        && (step.1 - 1.0).abs() < 1e-4
        && origin.0.fract() == 0.0
        && origin.1.fract() == 0.0;
    let shape = rounded.then_some(&area_device);
    // a picture shrunk to half or less is drawn from the smallest mip level still as large as
    // the draw, bilinear from there, as chromium's image decode cache uploads it
    let level = step.0.min(step.1).log2().floor();
    let (image, ratio) = if !aligned && !nearest && video.is_none() && level >= 1.0 {
        let mip = image.level(level as usize);
        let ratio = (
            mip.width as f32 / image.width as f32,
            mip.height as f32 / image.height as f32,
        );
        (mip, ratio)
    } else {
        (image, (1.0, 1.0))
    };
    // the taps along each axis are worked out once, so a frame costs its blends alone
    let taps = |pixel: u32, origin: f32, (step, ratio): (f32, f32), size: u32, repeat: bool| {
        if aligned {
            wrap_or_none(pixel as f32 - origin, size, repeat).map(|at| Tap {
                near: at,
                far: at,
                fraction: 0.0,
            })
        } else {
            let at = (pixel as f32 + 0.5 - origin) * step * ratio - 0.5;
            let tap = Tap::at(at, size, repeat);
            Some(if nearest { tap.nearest() } else { tap })
        }
    };
    if aligned && plain && !repeat.0 && !repeat.1 {
        let ox = origin.0 as i64;
        let oy = origin.1 as i64;
        let x0 = left.max(ox.max(0) as u32);
        let x1 = right.min((ox + i64::from(image.width)).max(0) as u32);
        let y0 = top.max(oy.max(0) as u32);
        let y1 = bottom.min((oy + i64::from(image.height)).max(0) as u32);
        if x0 < x1 && y0 < y1 {
            let stride = canvas.bytes_per_row();
            let img_stride = image.width as usize;
            let count = (x1 - x0) as usize;
            let sx = (i64::from(x0) - ox) as usize;
            for pixel_y in y0..y1 {
                let sy = (i64::from(pixel_y) - oy) as usize;
                let src = &image.pixels[sy * img_stride + sx..sy * img_stride + sx + count];
                let row_start = pixel_y as usize * stride + x0 as usize * 4;
                let dst = &mut canvas.pixels[row_start..row_start + count * 4];
                for (pixel, &color) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src) {
                    if color.alpha == 255 {
                        *pixel = [color.red, color.green, color.blue, 255];
                    } else if color.alpha != 0 {
                        blend_rgba(pixel, color);
                    }
                }
            }
        }
        return;
    }
    let columns = (left..right)
        .map(|pixel_x| taps(pixel_x, origin.0, (step.0, ratio.0), image.width, repeat.0))
        .collect::<Vec<_>>();
    // the pixels of a row that nothing covers in part are blended a row at a time
    let solid = (opacity >= 1.0)
        .then(|| {
            let whole = |tap: Tap| (tap.near, tap.far, tap.weight() as u16);
            (columns.iter())
                .map(|column| column.map(whole))
                .collect::<Option<Vec<_>>>()
        })
        .flatten();
    const WORTH_ONE: usize = 48 * 1024;
    let stride = canvas.bytes_per_row();
    let mut pixels = std::mem::take(&mut canvas.pixels);
    let onto = &*canvas;
    let row = |pixel_y: u32, targets: &mut [[u8; 4]], across: &mut [TexelRow; 2]| {
        let along = (step.1, ratio.1);
        let Some(row) = taps(pixel_y, origin.1, along, image.height, repeat.1) else {
            return;
        };
        let center = pixel_y as f32 + 0.5;
        let inside = shape.map_or(left..right, |shape| shape.whole_run(center, left..right));
        let inside = onto.masks_whole_run(center, inside);
        let mut whole = left..left;
        if let Some(columns) = &solid {
            whole = inside.clone();
            if !whole.is_empty() {
                if across[1].at == Some(row.near) {
                    across.swap(0, 1);
                }
                across[0].blend(image, row.near, columns);
                across[1].blend(image, row.far, columns);
                if across.iter().all(|row| row.opaque) {
                    let run = (whole.start - left) as usize..(whole.end - left) as usize;
                    blend_texel_rows(
                        targets[whole.start as usize..whole.end as usize].as_flattened_mut(),
                        [&across[0].texels[run.clone()], &across[1].texels[run]],
                        row.weight(),
                    );
                } else {
                    whole = left..left;
                }
            }
        }
        for (pixel_x, column) in (left..right).zip(&columns) {
            if whole.contains(&pixel_x) {
                continue;
            }
            let Some(column) = *column else {
                continue;
            };
            let color = if aligned || nearest {
                image.pixel(column.near, row.near)
            } else {
                blend_taps(image, column, row)
            };
            let pixel = &mut targets[pixel_x as usize];
            put_image_pixel(
                onto,
                pixel,
                (pixel_x, pixel_y),
                color,
                (plain, opacity, shape),
                inside.contains(&pixel_x),
            );
        }
    };
    let size = (right - left) as usize * (bottom - top) as usize;
    let rows = top as usize * stride..bottom as usize * stride;
    share_rows(
        &mut pixels[rows],
        stride,
        sharers(size, WORTH_ONE),
        |first, part| {
            let mut across = [TexelRow::default(), TexelRow::default()];
            for (nth, targets) in part.chunks_mut(stride).enumerate() {
                let targets = targets.as_chunks_mut::<4>().0;
                row(top + (first + nth) as u32, targets, &mut across);
            }
        },
    );
    canvas.pixels = pixels;
}

// with nothing to scale a pixel by, an opaque one is stored as it is; `whole` says that the shape
// and the masks let all of the pixel show
fn put_image_pixel(
    canvas: &Canvas,
    pixel: &mut [u8; 4],
    (pixel_x, pixel_y): (u32, u32),
    color: Color,
    (plain, opacity, shape): (bool, f32, Option<&Shape>),
    whole: bool,
) {
    if plain && color.alpha == 255 {
        *pixel = [color.red, color.green, color.blue, 255];
        return;
    }
    let coverage = shape.filter(|_| !whole).map_or(1.0, |shape| {
        shape.coverage((pixel_x as f32 + 0.5, pixel_y as f32 + 0.5))
    });
    if coverage <= 0.0 || color.alpha == 0 {
        return;
    }
    let factor = opacity * coverage;
    let color = if factor >= 1.0 {
        color
    } else {
        color.scale_alpha(factor)
    };
    if whole {
        blend_rgba(pixel, color);
    } else {
        canvas.blend_onto(pixel, (pixel_x, pixel_y), color);
    }
}

fn wrap_or_none(position: f32, size: u32, repeat: bool) -> Option<u32> {
    let position = position as i64;
    if repeat {
        Some(position.rem_euclid(i64::from(size)) as u32)
    } else {
        (0..i64::from(size))
            .contains(&position)
            .then_some(position as u32)
    }
}

// the two texels either side of a sample position along one axis, and how far past the near
// one it lies
#[derive(Clone, Copy)]
pub(crate) struct Tap {
    near: u32,
    far: u32,
    fraction: f32,
}

impl Tap {
    pub(crate) fn at(position: f32, size: u32, repeat: bool) -> Self {
        let floor = position.floor();
        let index = |position: f32| -> u32 {
            let position = position as i64;
            if repeat {
                position.rem_euclid(i64::from(size)) as u32
            } else {
                position.clamp(0, i64::from(size) - 1) as u32
            }
        };
        Self {
            near: index(floor),
            far: index(floor + 1.0),
            fraction: position - floor,
        }
    }

    // the one texel a nearest sample takes: halfway between two it is the lower one, as
    // chromium does
    pub(crate) fn nearest(self) -> Self {
        let at = if self.fraction > 0.5 {
            self.far
        } else {
            self.near
        };
        Self {
            near: at,
            far: at,
            fraction: 0.0,
        }
    }

    // the far texel's weight in 256ths, the subtexel precision of GPU texture filtering
    fn weight(self) -> u32 {
        (self.fraction * 256.0 + 0.5) as u32
    }
}

// one row of an image interpolated along x, each channel in 256ths; an enlarged picture draws
// several rows from each of these
#[derive(Default)]
struct TexelRow {
    at: Option<u32>,
    opaque: bool,
    texels: Vec<[u16; 4]>,
}

impl TexelRow {
    // each column names its near and far texel and the far one's weight
    fn blend(&mut self, image: &Image, row: u32, columns: &[(u32, u32, u16)]) {
        if self.at == Some(row) {
            return;
        }
        self.at = Some(row);
        let start = row as usize * image.width as usize;
        let source = &image.pixels[start..start + image.width as usize];
        let mut alpha = u8::MAX;
        self.texels.clear();
        self.texels
            .extend(columns.iter().map(|&(near, far, weight)| {
                let (near, far) = (source[near as usize], source[far as usize]);
                alpha &= near.alpha & far.alpha;
                let near = [near.red, near.green, near.blue, near.alpha];
                let far = [far.red, far.green, far.blue, far.alpha];
                std::array::from_fn(|channel| {
                    u16::from(near[channel]) * (256 - weight) + u16::from(far[channel]) * weight
                })
            }));
        self.opaque = alpha == u8::MAX;
    }
}

// the same sums as blend_taps makes of four opaque texels
fn blend_texel_rows(pixels: &mut [u8], [near, far]: [&[[u16; 4]]; 2], down: u32) {
    let rows = near.as_flattened().iter().zip(far.as_flattened());
    for (channel, (&near, &far)) in pixels.iter_mut().zip(rows) {
        let sum = u32::from(near) * (256 - down) + u32::from(far) * down;
        *channel = ((sum + (1 << 15)) >> 16) as u8;
    }
}

// interpolates in premultiplied alpha so transparent neighbours do not darken edges
pub(crate) fn blend_taps(image: &Image, x: Tap, y: Tap) -> Color {
    let texels = [
        (x.near, y.near),
        (x.far, y.near),
        (x.near, y.far),
        (x.far, y.far),
    ]
    .map(|(column, row)| image.pixel(column, row));
    // opaque texels need no premultiplying, which is every texel of a video frame or a photo
    if texels.iter().all(|texel| texel.alpha == 255) {
        let (along, down) = (x.weight(), y.weight());
        let weights = [
            (256 - along) * (256 - down),
            along * (256 - down),
            (256 - along) * down,
            along * down,
        ];
        let mut sum = [1_u32 << 15; 3];
        for (texel, weight) in texels.iter().zip(weights) {
            sum[0] += u32::from(texel.red) * weight;
            sum[1] += u32::from(texel.green) * weight;
            sum[2] += u32::from(texel.blue) * weight;
        }
        let [red, green, blue] = sum.map(|sum| (sum >> 16) as u8);
        return Color::opaque(red, green, blue);
    }
    let weights = [
        (1.0 - x.fraction) * (1.0 - y.fraction),
        x.fraction * (1.0 - y.fraction),
        (1.0 - x.fraction) * y.fraction,
        x.fraction * y.fraction,
    ];
    let mut sum = [0.0_f32; 4];
    for (color, weight) in texels.into_iter().zip(weights) {
        if weight == 0.0 {
            continue;
        }
        let alpha = f32::from(color.alpha) * weight;
        sum[0] += f32::from(color.red) * alpha;
        sum[1] += f32::from(color.green) * alpha;
        sum[2] += f32::from(color.blue) * alpha;
        sum[3] += alpha;
    }
    if sum[3] <= 0.0 {
        return Color::transparent();
    }
    let channel = |value: f32| round_byte(value / sum[3]);
    Color::rgba(
        channel(sum[0]),
        channel(sum[1]),
        channel(sum[2]),
        round_byte(sum[3]),
    )
}

// f32::round is a library call on baseline x86-64, and this runs per pixel per channel
fn round_byte(value: f32) -> u8 {
    let value = value.clamp(0.0, 255.0);
    let whole = value as u8;
    whole + u8::from(value - f32::from(whole) >= 0.5)
}

fn intersect_rect(first: Rect, second: Rect) -> Rect {
    let x = first.x.max(second.x);
    let y = first.y.max(second.y);
    Rect {
        x,
        y,
        width: ((first.x + first.width).min(second.x + second.width) - x).max(0.0),
        height: ((first.y + first.height).min(second.y + second.height) - y).max(0.0),
    }
}

// chromium rounds the size of a video's fitted rect to whole device pixels and keeps its
// offset, before the rect snaps, so a frame is as wide wherever a fraction puts the box
fn whole_sized(rect: Rect, scale: f32) -> Rect {
    Rect {
        width: (rect.width * scale).round() / scale,
        height: (rect.height * scale).round() / scale,
        ..rect
    }
}

fn replaced_placement(layout: &LayoutBox, content: Rect, image: &Image, scale: f32) -> Rect {
    if layout.is_frame() {
        return content;
    }
    let fitted = fitted_placement(
        content,
        image,
        layout.object_fit,
        layout.object_position(),
        layout.font_size,
    );
    if layout.tag == "video" {
        whole_sized(fitted, scale)
    } else {
        fitted
    }
}

// where object-fit puts the image inside the content box and object-position moves it
// blink's object-fit in 1/64 px layout units: the constrained side by integer muldiv and the
// centring offset truncated, so the rect snaps to the pixels chromium paints
fn fitted_placement(
    content: Rect,
    image: &Image,
    fit: ObjectFit,
    position: Option<(crate::css::Length, crate::css::Length)>,
    font_size: f32,
) -> Rect {
    let natural = image.natural(1.0);
    // a picture without a size of its own takes the largest one its box holds
    let (size, fit) = match (natural.size, natural.ratio) {
        (Some(size), _) => (size, fit),
        (None, Some(ratio)) => (
            (ratio * 1024.0, 1024.0),
            match fit {
                ObjectFit::None | ObjectFit::ScaleDown => ObjectFit::Contain,
                fit => fit,
            },
        ),
        (None, None) => return content,
    };
    fitted_size_placement(content, size, fit, position, font_size)
}

fn fitted_size_placement(
    content: Rect,
    natural_size: (f32, f32),
    fit: ObjectFit,
    position: Option<(crate::css::Length, crate::css::Length)>,
    font_size: f32,
) -> Rect {
    let scale = crate::font::device_scale();
    let unit = |value: f32| (value * scale * 64.0) as i64;
    let natural = (unit(natural_size.0), unit(natural_size.1));
    let size = (unit(content.width), unit(content.height));
    let fitted = |grow: bool| {
        let height = size.0 * natural.1 / natural.0;
        if (grow && height < size.1) || (!grow && height > size.1) {
            (size.1 * natural.0 / natural.1, size.1)
        } else {
            (size.0, height)
        }
    };
    let (width, height) = match fit {
        _ if natural.0 == 0 || natural.1 == 0 => return content,
        ObjectFit::Fill => return content,
        ObjectFit::Contain => fitted(false),
        ObjectFit::Cover => fitted(true),
        ObjectFit::None => natural,
        ObjectFit::ScaleDown if fitted(false).0 > natural.0 => natural,
        ObjectFit::ScaleDown => fitted(false),
    };
    let centre = |space: i64, object: i64| ((space - object) as f32 / 64.0 * 0.5 * 64.0) as i64;
    let pixels = |raw: i64| raw as f32 / 64.0 / scale;
    // a percentage places the same point of the picture and the box on each other
    let (x, y) = match position {
        Some((x, y)) => (
            x.resolve(pixels(size.0 - width), font_size).unwrap_or(0.0),
            y.resolve(pixels(size.1 - height), font_size).unwrap_or(0.0),
        ),
        None => (
            pixels(centre(size.0, width)),
            pixels(centre(size.1, height)),
        ),
    };
    Rect {
        x: content.x + x,
        y: content.y + y,
        width: pixels(width),
        height: pixels(height),
    }
}

// the first tile of a background image inside its positioning area
// an image without a natural size, as a gradient, fills the area along any auto side, and one
// with only a ratio is fitted inside it
fn background_placement(
    area: Rect,
    image: Option<&Image>,
    background: &BackgroundLayer,
    font_size: f32,
) -> Rect {
    let natural = image
        .map(|image| image.natural(background.resolution.max(1e-3)))
        .unwrap_or_default();
    let fitted = |cover: bool| match natural.ratio {
        None => (area.width, area.height),
        Some(ratio) if (area.height * ratio < area.width) == cover => {
            (area.width, area.width / ratio)
        }
        Some(ratio) => (area.height * ratio, area.height),
    };
    let auto = natural.size.unwrap_or_else(|| fitted(false));
    let (width, height) = match background.size {
        BackgroundSize::Auto => auto,
        BackgroundSize::Cover | BackgroundSize::Contain => {
            fitted(background.size == BackgroundSize::Cover)
        }
        BackgroundSize::ScaleDown if fitted(false).0 > auto.0 => auto,
        BackgroundSize::ScaleDown => fitted(false),
        BackgroundSize::Explicit(width, height) => {
            let width = width.resolve(area.width, font_size);
            let height = height.resolve(area.height, font_size);
            match (width, height, natural.ratio) {
                (Some(width), Some(height), _) => (width, height),
                (Some(width), None, Some(ratio)) => (width, width / ratio),
                (None, Some(height), Some(ratio)) => (height * ratio, height),
                (Some(width), None, None) => (width, area.height),
                (None, Some(height), None) => (area.width, height),
                (None, None, _) => auto,
            }
        }
    };
    // percentages place the same point of the image and the area on each other
    let x = background
        .position
        .0
        .resolve(area.width - width, font_size)
        .unwrap_or(0.0);
    let y = background
        .position
        .1
        .resolve(area.height - height, font_size)
        .unwrap_or(0.0);
    Rect {
        x: area.x + x,
        y: area.y + y,
        width,
        height,
    }
}

fn paint_text(canvas: &mut Canvas, run: &TextRun, clip: Option<Rect>, offset: (f32, f32)) {
    if run.writing_mode.is_vertical() {
        paint_vertical_text(canvas, run, clip, offset);
        return;
    }
    if let Some(clip) = clip {
        let mut bounds = Rect {
            x: run.x + offset.0,
            y: run.y + offset.1,
            width: run.width,
            height: run.font_size * 1.5,
        };
        if !run.decoration.shadows.is_empty() {
            let base_bounds = bounds;
            run.decoration.shadows.with_slice(|shadows| {
                for shadow in shadows {
                    let reach = shadow.blur.max(0.0) * 2.0;
                    let cast = translate_rect(base_bounds, (shadow.x, shadow.y));
                    bounds = union_rect(bounds, outset_rect(cast, reach));
                }
            });
        }
        let mut overhang = run.font_size + run.decoration.stroke.width.max(0.0);
        if run.decoration.has_emphasis() || run.decoration.has_lines() {
            let l4 = run.decoration.l4_data();
            let u_off = match l4.underline_offset {
                crate::css::UnderlineOffset::Auto => 0.0,
                crate::css::UnderlineOffset::Length(len) => len
                    .resolve(run.font_size, run.font_size)
                    .unwrap_or(0.0)
                    .abs(),
            };
            overhang += u_off + l4.emphasis_clearance + (run.font_size * 0.5).max(4.0);
        }
        if intersect_clip(Some(clip), outset_rect(bounds, overhang)).is_none() {
            return;
        }
    }
    if crate::font::active_fonts().hides(&run.text, run.font_stack, run.font) {
        return;
    }
    let _profile = crate::profile::scope("paint: text");
    if !run.decoration.shadows.is_empty() {
        // css paints text-shadow lists back-to-front so the first shadow sits on top
        let shadows = run.decoration.shadows.list();
        for &shadow in shadows.iter().rev() {
            let color = shadow.color.unwrap_or(run.color);
            if color.alpha > 0 {
                paint_text_shadow(canvas, run, shadow, color, clip, offset);
            }
        }
    }
    let stroke = run.decoration.stroke;
    if stroke.width > 0.0 {
        for outlined in [stroke.under, !stroke.under] {
            if outlined {
                paint_text_stroke(canvas, run, clip, offset);
            } else {
                paint_glyphs(canvas, run, clip, offset, false);
            }
        }
    } else {
        paint_glyphs(canvas, run, clip, offset, false);
    }
    if run.decoration.has_lines() {
        paint_decoration_lines(canvas, run, clip, offset);
    }
    if run.decoration.has_emphasis() {
        paint_horizontal_emphasis(canvas, run, clip, offset);
    }
}

#[cold]
#[inline(never)]
fn paint_text_stroke(canvas: &mut Canvas, run: &TextRun, clip: Option<Rect>, offset: (f32, f32)) {
    let stroke = run.decoration.stroke;
    let fonts = crate::font::active_fonts();
    if fonts.is_builtin() {
        return;
    }
    let stroked = TextRun {
        color: stroke.color.unwrap_or(run.color),
        ..run.clone()
    };
    paint_outline_text(canvas, &stroked, clip, offset, &fonts, false, stroke.width);
}

#[cold]
#[inline(never)]
fn paint_vertical_text(canvas: &mut Canvas, run: &TextRun, clip: Option<Rect>, offset: (f32, f32)) {
    let strip = (run.font_size * 1.35).max(text_advance(run.font_size) / 6.0 * 7.0);
    if let Some(clip) = clip {
        let bounds = text_run_ink(run, offset);
        if intersect_clip(Some(clip), bounds).is_none() {
            return;
        }
    }
    let _profile = crate::profile::scope("paint: text");
    if run.text_orientation == crate::css::TextOrientation::Upright {
        let fonts = crate::font::active_fonts();
        let step = run.font_size + run.letter_spacing;
        let mut cell_deco = crate::css::TextDecoration {
            underline: false,
            overline: false,
            line_through: false,
            ..run.decoration
        };
        cell_deco.clear_emphasis();
        for (index, ch) in run.text.chars().enumerate() {
            let mut single = String::with_capacity(ch.len_utf8());
            single.push(ch);
            let char_w = if fonts.is_builtin() {
                text_advance(run.font_size)
            } else {
                fonts.measure(&single, run.font_stack, run.font_size, run.font)
            };
            let cell = TextRun {
                text: single,
                x: run.x + ((strip - char_w) / 2.0).max(0.0),
                y: run.y + index as f32 * step,
                width: char_w,
                writing_mode: crate::css::WritingMode::HorizontalTb,
                text_orientation: crate::css::TextOrientation::Mixed,
                decoration: cell_deco,
                ..run.clone()
            };
            paint_text(canvas, &cell, clip, offset);
        }
        if run.decoration.has_lines() {
            let l4 = run.decoration.l4_data();
            let thickness = resolve_decoration_thickness(&fonts, run, &l4);
            if thickness > 0.0 {
                let color = run.decoration.color.unwrap_or(run.color);
                let right_edge = run.x + offset.0 + strip;
                let left_edge = run.x + offset.0;
                let u_off = match l4.underline_offset {
                    crate::css::UnderlineOffset::Auto => 0.0,
                    crate::css::UnderlineOffset::Length(len) => {
                        len.resolve(run.font_size, run.font_size).unwrap_or(0.0)
                    }
                };
                if run.decoration.underline {
                    let x = if run.writing_mode.is_vertical_rl() {
                        right_edge + u_off
                    } else {
                        left_edge - u_off
                    };
                    fill_rect_optional(
                        canvas,
                        x,
                        run.y + offset.1,
                        thickness,
                        run.width,
                        color,
                        clip,
                    );
                }
                if run.decoration.overline {
                    let x = if run.writing_mode.is_vertical_rl() {
                        left_edge
                    } else {
                        right_edge
                    };
                    fill_rect_optional(
                        canvas,
                        x,
                        run.y + offset.1,
                        thickness,
                        run.width,
                        color,
                        clip,
                    );
                }
                if run.decoration.line_through {
                    fill_rect_optional(
                        canvas,
                        run.x + offset.0 + (strip - thickness) * 0.5,
                        run.y + offset.1,
                        thickness,
                        run.width,
                        color,
                        clip,
                    );
                }
            }
        }
        if run.decoration.has_emphasis() {
            paint_vertical_emphasis(canvas, run, clip, offset, strip, true);
        }
        return;
    }
    // sideways vertical text renders horizontally into a scratch surface and rotates 90deg clockwise
    let pad = (run.font_size * 0.4).ceil().max(4.0)
        + run.decoration.stroke.width.max(0.0)
        + run.decoration.shadows.with_slice(|shadows| {
            shadows
                .iter()
                .map(|s| s.blur.max(0.0) * 2.0 + s.x.abs().max(s.y.abs()))
                .fold(0.0_f32, f32::max)
        });
    let scratch_w = (run.width + pad * 2.0).ceil().clamp(1.0, 4096.0);
    let scratch_h = (strip + pad * 2.0).ceil().clamp(1.0, 512.0);
    let scale = canvas.scale();
    let mut scratch = Canvas::transparent(
        Rect {
            x: 0.0,
            y: 0.0,
            width: scratch_w,
            height: scratch_h,
        },
        scale,
    );
    let mut sideways_deco = run.decoration;
    sideways_deco.clear_emphasis();
    let horizontal = TextRun {
        x: pad,
        y: pad,
        writing_mode: crate::css::WritingMode::HorizontalTb,
        text_orientation: crate::css::TextOrientation::Mixed,
        decoration: sideways_deco,
        ..run.clone()
    };
    paint_text(&mut scratch, &horizontal, None, (0.0, 0.0));
    let pad_dev = (pad * scale).round() as i32;
    let strip_dev = (strip * scale).round() as i32;
    let base_dx = ((run.x + offset.0 - canvas.shift.0) * scale).round() as i32;
    let base_dy = ((run.y + offset.1 - canvas.shift.1) * scale).round() as i32;
    let (clip_l, clip_t, clip_r, clip_b) = match clip {
        Some(c) => (
            ((c.x - canvas.shift.0) * scale).floor().max(0.0) as i32,
            ((c.y - canvas.shift.1) * scale).floor().max(0.0) as i32,
            (((c.x + c.width) - canvas.shift.0) * scale)
                .ceil()
                .clamp(0.0, canvas.width as f32) as i32,
            (((c.y + c.height) - canvas.shift.1) * scale)
                .ceil()
                .clamp(0.0, canvas.height as f32) as i32,
        ),
        None => (0, 0, canvas.width as i32, canvas.height as i32),
    };
    let stride = scratch.width as usize * 4;
    for py in 0..scratch.height {
        let row = &scratch.pixels[py as usize * stride..(py as usize + 1) * stride];
        let dest_x = base_dx + strip_dev - 1 - (py as i32 - pad_dev);
        if dest_x < clip_l || dest_x >= clip_r {
            continue;
        }
        for (px, rgba) in row.as_chunks::<4>().0.iter().enumerate() {
            let alpha = rgba[3];
            if alpha == 0 {
                continue;
            }
            let dest_y = base_dy + (px as i32 - pad_dev);
            if dest_y < clip_t || dest_y >= clip_b {
                continue;
            }
            // unpremultiply scratch pixels before straight-alpha blend_pixel
            let color = if alpha == 255 {
                Color {
                    red: rgba[0],
                    green: rgba[1],
                    blue: rgba[2],
                    alpha: 255,
                }
            } else {
                let a = u16::from(alpha);
                Color {
                    red: ((u16::from(rgba[0]) * 255 + a / 2) / a).min(255) as u8,
                    green: ((u16::from(rgba[1]) * 255 + a / 2) / a).min(255) as u8,
                    blue: ((u16::from(rgba[2]) * 255 + a / 2) / a).min(255) as u8,
                    alpha,
                }
            };
            canvas.blend_pixel(dest_x as u32, dest_y as u32, color);
        }
    }
    recycle_layer(scratch.pixels);
    if run.decoration.has_emphasis() {
        paint_vertical_emphasis(canvas, run, clip, offset, strip, false);
    }
}

#[derive(PartialEq)]
struct TextShadowKey {
    fonts: (usize, u64),
    text: String,
    font_stack: crate::font::FontStack,
    font: crate::font::FontStyle,
    color: Color,
    rtl: bool,
    dims: [u32; 2],
    radius: usize,
    floats: [u32; 5],
}

struct TextShadowEntry {
    key: TextShadowKey,
    pixels: Rc<[u8]>,
    used: u64,
}

#[derive(Default)]
struct TextShadows {
    entries: Vec<TextShadowEntry>,
    bytes: usize,
    clock: u64,
}

impl TextShadows {
    const MAX_ENTRIES: usize = 64;
    const MAX_BYTES: usize = 2 * 1024 * 1024;
    const MAX_ENTRY_BYTES: usize = 512 * 1024;

    #[allow(clippy::too_many_arguments)]
    fn find(
        &mut self,
        fonts: (usize, u64),
        text: &str,
        font_stack: crate::font::FontStack,
        font: crate::font::FontStyle,
        color: Color,
        rtl: bool,
        dims: [u32; 2],
        radius: usize,
        floats: [u32; 5],
    ) -> Option<Rc<[u8]>> {
        self.clock += 1;
        let clock = self.clock;
        let entry = self.entries.iter_mut().find(|entry| {
            entry.key.dims == dims
                && entry.key.radius == radius
                && entry.key.color == color
                && entry.key.floats == floats
                && entry.key.font_stack == font_stack
                && entry.key.font == font
                && entry.key.rtl == rtl
                && entry.key.fonts == fonts
                && entry.key.text == text
        })?;
        entry.used = clock;
        Some(entry.pixels.clone())
    }

    fn insert(&mut self, key: TextShadowKey, pixels: Rc<[u8]>) {
        if pixels.len() > Self::MAX_ENTRY_BYTES {
            return;
        }
        while self.entries.len() >= Self::MAX_ENTRIES
            || self.bytes.saturating_add(pixels.len()) > Self::MAX_BYTES
        {
            let Some(oldest) = (0..self.entries.len()).min_by_key(|&i| self.entries[i].used) else {
                break;
            };
            self.bytes -= self.entries.swap_remove(oldest).pixels.len();
        }
        self.bytes += pixels.len();
        self.clock += 1;
        self.entries.push(TextShadowEntry {
            key,
            pixels,
            used: self.clock,
        });
    }
}

thread_local! {
    static TEXT_SHADOWS: RefCell<TextShadows> = RefCell::new(TextShadows::default());
}

// a shadow is the run drawn again in the shadow's color, offset, and blurred in a layer of
// its own when it has a blur radius
fn paint_text_shadow(
    canvas: &mut Canvas,
    run: &TextRun,
    shadow: crate::css::TextShadow,
    color: Color,
    clip: Option<Rect>,
    offset: (f32, f32),
) {
    let at = (offset.0 + shadow.x, offset.1 + shadow.y);
    if shadow.blur <= 0.0 {
        paint_glyphs_colored(canvas, run, color, clip, at, true);
        if run.decoration.has_lines() {
            paint_decoration_lines_colored(canvas, run, color, clip, at);
        }
        return;
    }
    let blur = shadow.blur.min(2.0 * crate::filter::MAX_SHADOW_SIGMA);
    let reach = blur * 2.0;
    let area = Rect {
        x: run.x + at.0 - reach,
        y: run.y + at.1 - reach,
        width: run.width + reach * 2.0,
        height: run.font_size * 1.5 + reach * 2.0,
    };
    // the blur reads past the clip, so the layer holds the shadow up to reach past the painted
    // bounds even across the canvas edge
    let Some(bounds) = DeviceBounds::of(canvas, area, clip) else {
        return;
    };
    let radius = ((blur / 2.0) * canvas.scale).round().max(1.0) as usize;
    let margin = reach + 2.0;
    let bounds_area = Rect {
        x: canvas.shift.0 + bounds.left as f32 / canvas.scale - margin,
        y: canvas.shift.1 + bounds.top as f32 / canvas.scale - margin,
        width: (bounds.right - bounds.left) as f32 / canvas.scale + margin * 2.0,
        height: (bounds.bottom - bounds.top) as f32 / canvas.scale + margin * 2.0,
    };
    let Some(clamped_area) = intersect_clip(Some(bounds_area), area) else {
        return;
    };
    let left = ((clamped_area.x - canvas.shift.0) * canvas.scale).floor() as i32;
    let top = ((clamped_area.y - canvas.shift.1) * canvas.scale).floor() as i32;
    let right = ((clamped_area.right() - canvas.shift.0) * canvas.scale).ceil() as i32;
    let bottom = ((clamped_area.bottom() - canvas.shift.1) * canvas.scale).ceil() as i32;
    if right <= left || bottom <= top {
        return;
    }
    let width = (right - left) as u32;
    let height = (bottom - top) as u32;
    let layer_shift = (
        canvas.shift.0 + left as f32 / canvas.scale,
        canvas.shift.1 + top as f32 / canvas.scale,
    );
    let make_layer = || Canvas {
        width,
        height,
        scale: canvas.scale,
        background: Color::transparent(),
        opaque: false,
        pixels: clear_layer_buffer(width as usize * height as usize * 4).into(),
        shift: layer_shift,
        page_scrollbars: canvas.page_scrollbars,
        nudge: canvas.nudge,
        grid: canvas.grid,
        masks: Vec::new(),
        revision: Revision::default(),
        planes: None,
        shows: Shows::All,
        sheet: None,
    };
    let fonts = crate::font::active_fonts();
    let cacheable = !run.decoration.has_lines()
        && !fonts.is_builtin()
        && (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4)
            <= TextShadows::MAX_ENTRY_BYTES;
    if cacheable {
        let fonts_key = (Rc::as_ptr(&fonts) as usize, fonts.web_face_changes());
        let scale = canvas.scale;
        let baseline = layout_units(
            (run.y + at.1 - layer_shift.1
                + fonts
                    .metrics(run.font_stack, run.font_size, run.font)
                    .ascent())
                * scale,
        );
        let pen = ink_x(run, at.0, layer_shift.0, scale);
        let floats = [
            run.font_size.to_bits(),
            run.letter_spacing.to_bits(),
            scale.to_bits(),
            pen.to_bits(),
            baseline.to_bits(),
        ];
        if let Some(cached) = TEXT_SHADOWS.with(|cache| {
            cache.borrow_mut().find(
                fonts_key,
                &run.text,
                run.font_stack,
                run.font,
                color,
                run.rtl,
                [width, height],
                radius,
                floats,
            )
        }) {
            canvas.composite_pixels(&cached, width, height, layer_shift, bounds, 1.0);
            return;
        }
        let mut layer = make_layer();
        paint_outline_text_colored(&mut layer, run, color, None, at, &fonts, true, 0.0);
        box_blur_passes(&mut layer, radius, 3);
        let cached: Rc<[u8]> = Rc::from(&*layer.pixels);
        TEXT_SHADOWS.with(|cache| {
            cache.borrow_mut().insert(
                TextShadowKey {
                    fonts: fonts_key,
                    text: run.text.clone(),
                    font_stack: run.font_stack,
                    font: run.font,
                    color,
                    rtl: run.rtl,
                    dims: [width, height],
                    radius,
                    floats,
                },
                cached,
            );
        });
        canvas.composite(layer, bounds, 1.0);
        return;
    }
    let mut layer = make_layer();
    paint_glyphs_colored(&mut layer, run, color, None, at, true);
    if run.decoration.has_lines() {
        paint_decoration_lines_colored(&mut layer, run, color, None, at);
    }
    box_blur_passes(&mut layer, radius, 3);
    canvas.composite(layer, bounds, 1.0);
}

// box blur of a layer's premultiplied pixels, horizontally then vertically, repeated `passes` times
fn box_blur_passes(layer: &mut Canvas, radius: usize, passes: usize) {
    let (width, height) = (layer.width as usize, layer.height as usize);
    if width == 0 || height == 0 || passes == 0 {
        return;
    }
    let window = (radius * 2 + 1) as u32;
    // exact reciprocal division for sum <= 255 * window when window < 4096
    let fast_inv = (window < 4096).then(|| (1_u64 << 32).div_ceil(u64::from(window)));
    let divide = |sum: u32| -> u8 {
        match fast_inv {
            Some(inv) => ((u64::from(sum) * inv) >> 32) as u8,
            None => (sum / window) as u8,
        }
    };
    let initial_h = radius.min(width - 1);
    let initial_v = radius.min(height - 1);
    let pixels = layer.pixels.as_chunks_mut::<4>().0;
    let mut all_white = true;
    let mut all_black = true;
    for p in pixels.iter() {
        let a = p[3];
        if p[0] != a || p[1] != a || p[2] != a {
            all_white = false;
        }
        if (p[0] | p[1] | p[2]) != 0 {
            all_black = false;
        }
        if !all_white && !all_black {
            break;
        }
    }
    if all_white || all_black {
        // monochrome white (r=g=b=a) and black (r=g=b=0) blur identically across one channel
        let area = width * height;
        let mut mono = clear_layer_buffer(area);
        for (dst, src) in mono.iter_mut().zip(pixels.iter()) {
            *dst = src[3];
        }
        let mut temp = clear_layer_buffer(area);
        let mut col_sums = vec![0_u32; width];
        for _ in 0..passes {
            let mut active_min = width;
            let mut active_max = 0_usize;
            for row in 0..height {
                let base = row * width;
                let src = &mono[base..base + width];
                let dst = &mut temp[base..base + width];
                if src.iter().all(|&b| b == 0) {
                    dst.fill(0);
                    continue;
                }
                let mut sum = 0_u32;
                for &v in &src[..=initial_h] {
                    sum += u32::from(v);
                }
                for (position, out) in dst.iter_mut().enumerate() {
                    if sum == 0 {
                        *out = 0;
                    } else {
                        let val = divide(sum);
                        *out = val;
                        if val != 0 {
                            active_min = active_min.min(position);
                            active_max = active_max.max(position + 1);
                        }
                    }
                    if position + radius + 1 < width {
                        sum += u32::from(src[position + radius + 1]);
                    }
                    if position >= radius {
                        sum -= u32::from(src[position - radius]);
                    }
                }
            }
            if active_min >= active_max {
                mono.fill(0);
                break;
            }
            let active_len = active_max - active_min;
            let sums = &mut col_sums[..active_len];
            sums.fill(0);
            for row in 0..=initial_v {
                let src = &temp[row * width + active_min..row * width + active_max];
                for (sum, &v) in sums.iter_mut().zip(src) {
                    *sum += u32::from(v);
                }
            }
            for position in 0..height {
                let dst_row = &mut mono[position * width..position * width + width];
                dst_row[..active_min].fill(0);
                dst_row[active_max..].fill(0);
                for (out, &sum) in dst_row[active_min..active_max].iter_mut().zip(sums.iter()) {
                    *out = if sum == 0 { 0 } else { divide(sum) };
                }
                if position + radius + 1 < height {
                    let add_row = &temp[(position + radius + 1) * width + active_min
                        ..(position + radius + 1) * width + active_max];
                    for (sum, &v) in sums.iter_mut().zip(add_row) {
                        *sum += u32::from(v);
                    }
                }
                if position >= radius {
                    let sub_row = &temp[(position - radius) * width + active_min
                        ..(position - radius) * width + active_max];
                    for (sum, &v) in sums.iter_mut().zip(sub_row) {
                        *sum -= u32::from(v);
                    }
                }
            }
        }
        if all_white {
            for (dst, &v) in pixels.iter_mut().zip(&mono) {
                *dst = [v, v, v, v];
            }
        } else {
            for (dst, &v) in pixels.iter_mut().zip(&mono) {
                *dst = [0, 0, 0, v];
            }
        }
        recycle_layer(temp);
        recycle_layer(mono);
        return;
    }
    let len = layer.pixels.len();
    let mut buffer = clear_layer_buffer(len);
    let mut col_sums = vec![[0_u32; 4]; width];
    for _ in 0..passes {
        let mut active_min = width;
        let mut active_max = 0_usize;
        {
            let src_pixels = layer.pixels.as_chunks::<4>().0;
            let dst_pixels = buffer.as_chunks_mut::<4>().0;
            for row in 0..height {
                let base = row * width;
                let src = &src_pixels[base..base + width];
                let dst = &mut dst_pixels[base..base + width];
                if src.iter().all(|&p| p == [0; 4]) {
                    dst.fill([0; 4]);
                    continue;
                }
                let mut sum = [0_u32; 4];
                for p in &src[..=initial_h] {
                    sum[0] += u32::from(p[0]);
                    sum[1] += u32::from(p[1]);
                    sum[2] += u32::from(p[2]);
                    sum[3] += u32::from(p[3]);
                }
                for (position, out) in dst.iter_mut().enumerate() {
                    if (sum[0] | sum[1] | sum[2] | sum[3]) == 0 {
                        *out = [0; 4];
                    } else {
                        let px = [
                            divide(sum[0]),
                            divide(sum[1]),
                            divide(sum[2]),
                            divide(sum[3]),
                        ];
                        *out = px;
                        if (px[0] | px[1] | px[2] | px[3]) != 0 {
                            active_min = active_min.min(position);
                            active_max = active_max.max(position + 1);
                        }
                    }
                    if position + radius + 1 < width {
                        let p = src[position + radius + 1];
                        sum[0] += u32::from(p[0]);
                        sum[1] += u32::from(p[1]);
                        sum[2] += u32::from(p[2]);
                        sum[3] += u32::from(p[3]);
                    }
                    if position >= radius {
                        let p = src[position - radius];
                        sum[0] -= u32::from(p[0]);
                        sum[1] -= u32::from(p[1]);
                        sum[2] -= u32::from(p[2]);
                        sum[3] -= u32::from(p[3]);
                    }
                }
            }
        }
        if active_min >= active_max {
            layer.pixels.fill(0);
            break;
        }
        let src_pixels = buffer.as_chunks::<4>().0;
        let dst_pixels = layer.pixels.as_chunks_mut::<4>().0;
        let active_len = active_max - active_min;
        let sums = &mut col_sums[..active_len];
        sums.fill([0; 4]);
        for row in 0..=initial_v {
            let src = &src_pixels[row * width + active_min..row * width + active_max];
            for (sum, p) in sums.iter_mut().zip(src) {
                sum[0] += u32::from(p[0]);
                sum[1] += u32::from(p[1]);
                sum[2] += u32::from(p[2]);
                sum[3] += u32::from(p[3]);
            }
        }
        for position in 0..height {
            let dst_row = &mut dst_pixels[position * width..position * width + width];
            dst_row[..active_min].fill([0; 4]);
            dst_row[active_max..].fill([0; 4]);
            for (out, sum) in dst_row[active_min..active_max].iter_mut().zip(sums.iter()) {
                if (sum[0] | sum[1] | sum[2] | sum[3]) == 0 {
                    *out = [0; 4];
                } else {
                    *out = [
                        divide(sum[0]),
                        divide(sum[1]),
                        divide(sum[2]),
                        divide(sum[3]),
                    ];
                }
            }
            if position + radius + 1 < height {
                let add_row = &src_pixels[(position + radius + 1) * width + active_min
                    ..(position + radius + 1) * width + active_max];
                for (sum, p) in sums.iter_mut().zip(add_row) {
                    sum[0] += u32::from(p[0]);
                    sum[1] += u32::from(p[1]);
                    sum[2] += u32::from(p[2]);
                    sum[3] += u32::from(p[3]);
                }
            }
            if position >= radius {
                let sub_row = &src_pixels[(position - radius) * width + active_min
                    ..(position - radius) * width + active_max];
                for (sum, p) in sums.iter_mut().zip(sub_row) {
                    sum[0] -= u32::from(p[0]);
                    sum[1] -= u32::from(p[1]);
                    sum[2] -= u32::from(p[2]);
                    sum[3] -= u32::from(p[3]);
                }
            }
        }
    }
    recycle_layer(buffer);
}

// underline, overline and line-through, placed from the font's ascent, in the decoration's
// style and color
fn paint_decoration_lines(
    canvas: &mut Canvas,
    run: &TextRun,
    clip: Option<Rect>,
    offset: (f32, f32),
) {
    paint_decoration_lines_colored(canvas, run, run.color, clip, offset);
}

fn font_underline_thickness(fonts: &crate::font::FontSet, run: &TextRun) -> Option<f32> {
    if fonts.is_builtin() {
        return None;
    }
    let sample = run.text.chars().find(|c| !c.is_whitespace()).unwrap_or('x');
    let chosen = fonts.face_for(sample, run.font_stack, run.font)?;
    let start = chosen.face.table(b"post")?;
    let data = chosen.face.data();
    if start + 12 > data.len() {
        return None;
    }
    let thick = i16::from_be_bytes([data[start + 10], data[start + 11]]);
    if thick <= 0 {
        return None;
    }
    let upem = chosen.face.units_per_em().max(1.0);
    Some((f32::from(thick) / upem * run.font_size).max(1.0))
}

fn resolve_decoration_thickness(
    fonts: &crate::font::FontSet,
    run: &TextRun,
    l4: &crate::css::TextDecorationL4Data,
) -> f32 {
    let default_t = auto_decoration_thickness(run.font_size);
    match l4.thickness {
        crate::css::DecorationThickness::Auto => default_t,
        crate::css::DecorationThickness::FromFont => {
            font_underline_thickness(fonts, run).unwrap_or(default_t)
        }
        crate::css::DecorationThickness::Length(len) => len
            .resolve(run.font_size, run.font_size)
            .unwrap_or(default_t)
            .max(0.0),
    }
}

// a tenth of the font size in whole pixels and never under one, as chromium draws auto lines
fn auto_decoration_thickness(font_size: f32) -> f32 {
    (font_size / 10.0).floor().max(1.0)
}

// an underline under the text hangs from the font's descent, and its offset counts from there
fn resolve_underline_y(
    baseline: f32,
    size: f32,
    descent: f32,
    l4: &crate::css::TextDecorationL4Data,
) -> f32 {
    let (from, auto) = if l4.underline_under {
        (baseline + descent, 0.0)
    } else {
        // blink's gap of half a tenth of the font size, rounded up to whole pixels
        (baseline, (size / 20.0).ceil().max(1.0))
    };
    match l4.underline_offset {
        crate::css::UnderlineOffset::Auto => from + auto,
        crate::css::UnderlineOffset::Length(len) => from + len.resolve(size, size).unwrap_or(auto),
    }
}

fn is_cjk_ideograph(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30ff
            | 0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xac00..=0xd7af
            | 0xf900..=0xfaff
            | 0x20000..=0x2a6df
    )
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn compute_skip_ink_segments(
    canvas: &Canvas,
    run: &TextRun,
    left: f32,
    top: f32,
    width: f32,
    thickness: f32,
    offset: (f32, f32),
    skip_ink: crate::css::SkipInk,
) -> Vec<(f32, f32)> {
    if skip_ink == crate::css::SkipInk::None || width <= 0.0 || thickness <= 0.0 {
        return vec![(left, left + width)];
    }
    let fonts = crate::font::active_fonts();
    // under auto, skip ink for alphabetic/non-cjk glyphs while leaving cjk ideographs continuous
    let mut cjk_ranges: Vec<(f32, f32)> = Vec::new();
    if skip_ink == crate::css::SkipInk::Auto {
        let mut has_non_cjk = false;
        let mut cx = run.x + offset.0;
        for ch in run.text.chars() {
            let mut buf = [0_u8; 4];
            let s = ch.encode_utf8(&mut buf);
            let adv = if fonts.is_builtin() {
                text_advance(run.font_size)
            } else {
                fonts.measure(s, run.font_stack, run.font_size, run.font)
            } + run.letter_spacing;
            if is_cjk_ideograph(ch) {
                cjk_ranges.push((cx, cx + adv));
            } else if !ch.is_whitespace() {
                has_non_cjk = true;
            }
            cx += adv;
        }
        if !has_non_cjk {
            return vec![(left, left + width)];
        }
    }
    // only what crosses the line itself interrupts it, and not what comes close to it
    let (band_top, band_height) = match run.decoration.style {
        crate::css::DecorationStyle::Double => (top, thickness * 3.0),
        crate::css::DecorationStyle::Wavy => (top - 1.0, (thickness + 2.0).max(2.0)),
        _ => (top, thickness),
    };
    let band_rect = Rect {
        x: left,
        y: band_top,
        width,
        height: band_height,
    };
    let scale = canvas.scale.max(1.0);
    let mut scratch = Canvas::transparent(band_rect, scale);
    let bw = scratch.width as usize;
    let bh = scratch.height as usize;
    if bw == 0 || bh == 0 {
        recycle_layer(scratch.pixels);
        return vec![(left, left + width)];
    }
    let black_run = TextRun {
        color: Color::opaque(0, 0, 0),
        decoration: crate::css::TextDecoration::default(),
        ..run.clone()
    };
    paint_glyphs(&mut scratch, &black_run, None, offset, true);
    // a row counts when its middle is in the band
    let from = (band_top - scratch.shift.1) * scale;
    let first = ((from - 0.5).ceil().max(0.0) as usize).min(bh - 1);
    let last = ((from + band_height * scale - 0.5).ceil().max(0.0) as usize).min(bh);
    let rows = first..last.max(first + 1);
    let mut inked = vec![false; bw];
    let stride = bw * 4;
    for (col, slot) in inked.iter_mut().enumerate() {
        if !cjk_ranges.is_empty() {
            let lx = scratch.shift.0 + (col as f32 + 0.5) / scale;
            if cjk_ranges.iter().any(|&(a, b)| lx >= a && lx <= b) {
                continue;
            }
        }
        let x_off = col * 4 + 3;
        for row in rows.clone() {
            if scratch.pixels[row * stride + x_off] >= 32 {
                *slot = true;
                break;
            }
        }
    }
    // builtin 5x7 bitmap glyphs lack descenders and cjk bitmaps, so synthesize their ink spans
    if fonts.is_builtin() {
        let baseline = run.y
            + offset.1
            + fonts
                .metrics(run.font_stack, run.font_size, run.font)
                .ascent();
        let in_descender_band = top >= baseline - 1.0 && top <= baseline + run.font_size * 0.3;
        let in_glyph_body = top + thickness > run.y + offset.1 && top < baseline;
        if in_descender_band || (skip_ink == crate::css::SkipInk::All && in_glyph_body) {
            let cell = text_advance(run.font_size) + run.letter_spacing;
            let glyph_w = text_advance(run.font_size) * (5.0 / 6.0);
            let mut cx = run.x + offset.0;
            for ch in run.text.chars() {
                let mark = (in_descender_band
                    && matches!(ch, 'g' | 'j' | 'p' | 'q' | 'y' | '\u{00e7}' | ',' | ';'))
                    || (skip_ink == crate::css::SkipInk::All
                        && in_glyph_body
                        && is_cjk_ideograph(ch));
                if mark {
                    let c0 = (((cx - scratch.shift.0) * scale).floor().max(0.0) as usize).min(bw);
                    let c1 = (((cx + glyph_w - scratch.shift.0) * scale).ceil().max(0.0) as usize)
                        .min(bw);
                    if c0 < c1 {
                        inked[c0..c1].fill(true);
                    }
                }
                cx += cell;
            }
        }
    }
    recycle_layer(scratch.pixels);
    if !inked.iter().any(|&v| v) {
        return vec![(left, left + width)];
    }
    let gap = (thickness.min(13.0) * scale).round() as usize;
    let mut skipped = vec![false; bw];
    for (col, &has_ink) in inked.iter().enumerate() {
        if has_ink {
            let start = col.saturating_sub(gap);
            let end = (col + gap + 1).min(bw);
            skipped[start..end].fill(true);
        }
    }
    let mut segments = Vec::new();
    let mut seg_start: Option<usize> = None;
    for (col, &skip) in skipped.iter().enumerate() {
        if !skip {
            if seg_start.is_none() {
                seg_start = Some(col);
            }
        } else if let Some(start) = seg_start.take() {
            let l = scratch.shift.0 + start as f32 / scale;
            let r = scratch.shift.0 + col as f32 / scale;
            if r - l >= 0.5 {
                segments.push((l, r));
            }
        }
    }
    if let Some(start) = seg_start {
        let l = scratch.shift.0 + start as f32 / scale;
        let r = scratch.shift.0 + bw as f32 / scale;
        if r - l >= 0.5 {
            segments.push((l, r));
        }
    }
    segments
}

// where a pattern that repeats along a line starts over, for the repeats the canvas shows:
// a line may run on for millions of them, or lie where f32 cannot tell one from the next
fn repeats_in_view(
    canvas: &Canvas,
    left: f32,
    width: f32,
    period: f32,
) -> impl Iterator<Item = f32> + use<> {
    let view = canvas.width as f32 / canvas.scale;
    let from = canvas.shift.0 - period;
    let to = (left + width).min(canvas.shift.0 + view + period);
    let steps = if period * canvas.scale > 0.01 && left.abs() < FAR_OUT {
        let first = ((from - left) / period).floor().max(0.0);
        first as u32..((to - left) / period).ceil().max(first) as u32
    } else {
        0..0
    };
    steps.map(move |step| left + step as f32 * period)
}

#[allow(clippy::too_many_arguments)]
fn draw_decoration_stroke(
    canvas: &mut Canvas,
    style: crate::css::DecorationStyle,
    left: f32,
    top: f32,
    width: f32,
    thickness: f32,
    color: Color,
    clip: Option<Rect>,
) {
    match style {
        crate::css::DecorationStyle::Solid => {
            fill_rect_optional(canvas, left, top, width, thickness, color, clip);
        }
        crate::css::DecorationStyle::Double => {
            fill_rect_optional(canvas, left, top, width, thickness, color, clip);
            fill_rect_optional(
                canvas,
                left,
                top + thickness * 2.0,
                width,
                thickness,
                color,
                clip,
            );
        }
        crate::css::DecorationStyle::Dotted | crate::css::DecorationStyle::Dashed => {
            let dash = if style == crate::css::DecorationStyle::Dotted {
                thickness
            } else {
                thickness * 3.0
            };
            for x in repeats_in_view(canvas, left, width, dash * 2.0) {
                fill_rect_optional(
                    canvas,
                    x,
                    top,
                    dash.min(left + width - x),
                    thickness,
                    color,
                    clip,
                );
            }
        }
        crate::css::DecorationStyle::Wavy => {
            let period = thickness * 4.0;
            let (trough, crest) = (top + thickness, top - thickness);
            for x in repeats_in_view(canvas, left, width, period) {
                let peak = (x + period / 2.0).min(left + width);
                canvas.fill_segment(((x, trough), (peak, crest)), thickness, color, clip);
                let end = (x + period).min(left + width);
                if end > peak {
                    canvas.fill_segment(((peak, crest), (end, trough)), thickness, color, clip);
                }
            }
        }
    }
}

fn paint_decoration_lines_colored(
    canvas: &mut Canvas,
    run: &TextRun,
    base_color: Color,
    clip: Option<Rect>,
    offset: (f32, f32),
) {
    let fonts = crate::font::active_fonts();
    let decoration = run.decoration;
    let l4 = decoration.l4_data();
    let size = run.font_size;
    let metrics = fonts.metrics(run.font_stack, size, run.font);
    let ascent = metrics.ascent();
    let baseline = run.y + offset.1 + ascent;
    let thickness = resolve_decoration_thickness(&fonts, run, &l4);
    if thickness <= 0.0 {
        return;
    }
    let color = decoration.color.unwrap_or(base_color);
    // a space a run picked up after its last word belongs to the text that follows, so the
    // lines stop at the word; a run of spaces alone was given its lines by layout
    let trailing = run.text.len() - run.text.trim_end_matches(' ').len();
    let tail = if trailing > 0 && trailing < run.text.len() {
        fonts.measure(&" ".repeat(trailing), run.font_stack, size, run.font)
            + run.letter_spacing * trailing as f32
    } else {
        0.0
    };
    let left = run.x + offset.0 + if run.rtl { tail } else { 0.0 };
    let width = (run.width - tail).max(0.0);
    if width <= 0.0 {
        return;
    }
    let mut lines: Vec<(f32, bool)> = Vec::new();
    if decoration.underline {
        let descent = metrics.descent();
        lines.push((resolve_underline_y(baseline, size, descent, &l4), true));
    }
    // blink sits an overline on the ascent and centers a line-through two thirds of the ascent
    // down from it
    if decoration.overline {
        lines.push((baseline - ascent - thickness, true));
    }
    if decoration.line_through {
        lines.push((baseline - ascent / 3.0 - thickness / 2.0, false));
    }
    for (top, can_skip_ink) in lines {
        if can_skip_ink && l4.skip_ink != crate::css::SkipInk::None {
            let segments = compute_skip_ink_segments(
                canvas,
                run,
                left,
                top,
                width,
                thickness,
                offset,
                l4.skip_ink,
            );
            for (seg_l, seg_r) in segments {
                let seg_clip = Rect {
                    x: seg_l,
                    y: -1.0e6,
                    width: (seg_r - seg_l).max(0.0),
                    height: 2.0e6,
                };
                let combined = match clip {
                    Some(c) => intersect_clip(Some(c), seg_clip),
                    None => Some(seg_clip),
                };
                if combined.is_some() {
                    draw_decoration_stroke(
                        canvas,
                        decoration.style,
                        left,
                        top,
                        width,
                        thickness,
                        color,
                        combined,
                    );
                }
            }
        } else {
            draw_decoration_stroke(
                canvas,
                decoration.style,
                left,
                top,
                width,
                thickness,
                color,
                clip,
            );
        }
    }
}

fn should_emphasize_char(ch: char) -> bool {
    if ch.is_whitespace() || ch.is_control() {
        return false;
    }
    // css text decoration 3/4 skips general punctuation except #, %, &, @, section, pilcrow
    if matches!(
        ch,
        '#' | '%' | '&' | '@' | '\u{00a7}' | '\u{00b6}' | '\u{2030}' | '\u{2031}' | '\u{203b}'
    ) {
        return true;
    }
    if ch.is_ascii_punctuation()
        || matches!(
            ch as u32,
            0x2010..=0x2027
                | 0x2032..=0x205e
                | 0x3001..=0x3003
                | 0x3008..=0x301f
                | 0xff01..=0xff0f
                | 0xff1a..=0xff20
                | 0xff3b..=0xff40
                | 0xff5b..=0xff65
        )
    {
        return false;
    }
    true
}

fn paint_emphasis_disk(
    canvas: &mut Canvas,
    cx: f32,
    cy: f32,
    radius: f32,
    color: Color,
    clip: Option<Rect>,
) {
    let bounds_rect = Rect {
        x: cx - radius - 1.0,
        y: cy - radius - 1.0,
        width: (radius + 1.0) * 2.0,
        height: (radius + 1.0) * 2.0,
    };
    let Some(bounds) = DeviceBounds::of(canvas, bounds_rect, clip) else {
        return;
    };
    let scale = canvas.scale;
    let dcx = (cx - canvas.shift.0) * scale;
    let dcy = (cy - canvas.shift.1) * scale;
    let dr = radius * scale;
    for row in bounds.top..bounds.bottom {
        let dy = row as f32 + 0.5 - dcy;
        for col in bounds.left..bounds.right {
            let dx = col as f32 + 0.5 - dcx;
            let dist = dx.hypot(dy);
            let cov = (dr + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                let c = Color {
                    alpha: (f32::from(color.alpha) * cov).round() as u8,
                    ..color
                };
                canvas.blend_pixel(col, row, c);
            }
        }
    }
}

fn paint_emphasis_ring(
    canvas: &mut Canvas,
    cx: f32,
    cy: f32,
    outer_r: f32,
    inner_r: f32,
    color: Color,
    clip: Option<Rect>,
) {
    let bounds_rect = Rect {
        x: cx - outer_r - 1.0,
        y: cy - outer_r - 1.0,
        width: (outer_r + 1.0) * 2.0,
        height: (outer_r + 1.0) * 2.0,
    };
    let Some(bounds) = DeviceBounds::of(canvas, bounds_rect, clip) else {
        return;
    };
    let scale = canvas.scale;
    let dcx = (cx - canvas.shift.0) * scale;
    let dcy = (cy - canvas.shift.1) * scale;
    let do_r = outer_r * scale;
    let di_r = inner_r * scale;
    for row in bounds.top..bounds.bottom {
        let dy = row as f32 + 0.5 - dcy;
        for col in bounds.left..bounds.right {
            let dx = col as f32 + 0.5 - dcx;
            let dist = dx.hypot(dy);
            let out_cov = (do_r + 0.5 - dist).clamp(0.0, 1.0);
            let in_cov = (dist - (di_r - 0.5)).clamp(0.0, 1.0);
            let cov = out_cov.min(in_cov);
            if cov > 0.0 {
                let c = Color {
                    alpha: (f32::from(color.alpha) * cov).round() as u8,
                    ..color
                };
                canvas.blend_pixel(col, row, c);
            }
        }
    }
}

fn paint_emphasis_poly(
    canvas: &mut Canvas,
    points: &[(f32, f32)],
    filled: bool,
    stroke_w: f32,
    color: Color,
    clip: Option<Rect>,
) {
    if filled {
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for &(px, py) in points {
            min_x = min_x.min(px);
            min_y = min_y.min(py);
            max_x = max_x.max(px);
            max_y = max_y.max(py);
        }
        let bounds_rect = Rect {
            x: min_x - 1.0,
            y: min_y - 1.0,
            width: max_x - min_x + 2.0,
            height: max_y - min_y + 2.0,
        };
        let Some(bounds) = DeviceBounds::of(canvas, bounds_rect, clip) else {
            return;
        };
        let scale = canvas.scale;
        let dev_pts: Vec<(f32, f32)> = points
            .iter()
            .map(|&(px, py)| ((px - canvas.shift.0) * scale, (py - canvas.shift.1) * scale))
            .collect();
        for row in bounds.top..bounds.bottom {
            for col in bounds.left..bounds.right {
                let cov = crate::clip_path::polygon_coverage(
                    &dev_pts,
                    false,
                    (col as f32 + 0.5, row as f32 + 0.5),
                );
                if cov > 0.0 {
                    let c = Color {
                        alpha: (f32::from(color.alpha) * cov).round() as u8,
                        ..color
                    };
                    canvas.blend_pixel(col, row, c);
                }
            }
        }
    } else {
        for i in 0..points.len() {
            let a = points[i];
            let b = points[(i + 1) % points.len()];
            canvas.fill_segment((a, b), stroke_w, color, clip);
        }
    }
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn paint_emphasis_mark(
    canvas: &mut Canvas,
    run: &TextRun,
    style: &crate::css::EmphasisStyle,
    cx: f32,
    cy: f32,
    mark_size: f32,
    vertical: bool,
    color: Color,
    clip: Option<Rect>,
) {
    let stroke_w = (mark_size * 0.14).max(1.0);
    match style {
        crate::css::EmphasisStyle::None => {}
        crate::css::EmphasisStyle::Mark(fill, shape) => {
            let filled = *fill == crate::css::EmphasisFill::Filled;
            let resolved = match shape {
                crate::css::EmphasisShape::Default => {
                    if vertical {
                        crate::css::EmphasisShape::Sesame
                    } else {
                        crate::css::EmphasisShape::Circle
                    }
                }
                other => *other,
            };
            match resolved {
                crate::css::EmphasisShape::Dot => {
                    let r = (mark_size * 0.22).max(1.4);
                    if filled {
                        paint_emphasis_disk(canvas, cx, cy, r, color, clip);
                    } else {
                        paint_emphasis_ring(
                            canvas,
                            cx,
                            cy,
                            r + 0.5,
                            (r - stroke_w).max(0.5),
                            color,
                            clip,
                        );
                    }
                }
                crate::css::EmphasisShape::Circle | crate::css::EmphasisShape::Default => {
                    let r = (mark_size * 0.40).max(2.2);
                    if filled {
                        paint_emphasis_disk(canvas, cx, cy, r, color, clip);
                    } else {
                        paint_emphasis_ring(
                            canvas,
                            cx,
                            cy,
                            r,
                            (r - stroke_w).max(0.8),
                            color,
                            clip,
                        );
                    }
                }
                crate::css::EmphasisShape::DoubleCircle => {
                    let r_out = (mark_size * 0.44).max(2.8);
                    let r_in = (mark_size * 0.22).max(1.2);
                    paint_emphasis_ring(
                        canvas,
                        cx,
                        cy,
                        r_out,
                        (r_out - stroke_w * 0.85).max(r_in + 0.6),
                        color,
                        clip,
                    );
                    if filled {
                        paint_emphasis_disk(canvas, cx, cy, r_in, color, clip);
                    } else {
                        paint_emphasis_ring(
                            canvas,
                            cx,
                            cy,
                            r_in,
                            (r_in - stroke_w * 0.7).max(0.5),
                            color,
                            clip,
                        );
                    }
                }
                crate::css::EmphasisShape::Triangle => {
                    let h = mark_size * 0.42;
                    let w = mark_size * 0.44;
                    let pts = [(cx, cy - h), (cx + w, cy + h * 0.8), (cx - w, cy + h * 0.8)];
                    paint_emphasis_poly(canvas, &pts, filled, stroke_w, color, clip);
                }
                crate::css::EmphasisShape::Sesame => {
                    // slanted sesame teardrop rotated ~35deg
                    let a = mark_size * 0.44;
                    let b = mark_size * 0.20;
                    let (cos, sin) = (0.819_f32, 0.574_f32);
                    let rot =
                        |lx: f32, ly: f32| (cx + lx * cos - ly * sin, cy + lx * sin + ly * cos);
                    let pts = [rot(0.0, -a), rot(b, 0.0), rot(0.0, a), rot(-b, 0.0)];
                    paint_emphasis_poly(canvas, &pts, filled, stroke_w, color, clip);
                }
            }
        }
        crate::css::EmphasisStyle::String(cluster) => {
            let fonts = crate::font::active_fonts();
            let w = if fonts.is_builtin() {
                text_advance(mark_size) * cluster.chars().count() as f32
            } else {
                fonts.measure(cluster, run.font_stack, mark_size, run.font)
            };
            let mark_run = TextRun {
                text: cluster.clone(),
                x: cx - w * 0.5,
                y: cy - mark_size * 0.5,
                width: w,
                font_size: mark_size,
                letter_spacing: 0.0,
                font_stack: run.font_stack,
                color,
                font: run.font,
                node: None,
                node_offset: 0,
                source_len: 0,
                rtl: false,
                writing_mode: crate::css::WritingMode::HorizontalTb,
                text_orientation: crate::css::TextOrientation::Mixed,
                decoration: crate::css::TextDecoration::default(),
                line_advance: 0.0,
                relative_y: 0.0,
            };
            paint_glyphs_colored(canvas, &mark_run, color, clip, (0.0, 0.0), false);
        }
    }
}

#[cold]
#[inline(never)]
fn paint_horizontal_emphasis(
    canvas: &mut Canvas,
    run: &TextRun,
    clip: Option<Rect>,
    offset: (f32, f32),
) {
    let l4 = run.decoration.l4_data();
    if l4.emphasis_style == crate::css::EmphasisStyle::None {
        return;
    }
    let fonts = crate::font::active_fonts();
    let mark_size = (run.font_size * 0.5).max(4.0);
    let color = l4.emphasis_color.unwrap_or(run.color);
    let cy = if l4.emphasis_position.over {
        run.y + offset.1 - l4.emphasis_clearance - mark_size * 0.55
    } else {
        run.y + offset.1 + run.font_size + l4.emphasis_clearance + mark_size * 0.45
    };
    let mut cx = run.x + offset.0;
    for ch in run.text.chars() {
        let mut buf = [0_u8; 4];
        let s = ch.encode_utf8(&mut buf);
        let char_w = if fonts.is_builtin() {
            text_advance(run.font_size)
        } else {
            fonts.measure(s, run.font_stack, run.font_size, run.font)
        };
        if should_emphasize_char(ch) {
            paint_emphasis_mark(
                canvas,
                run,
                &l4.emphasis_style,
                cx + char_w * 0.5,
                cy,
                mark_size,
                false,
                color,
                clip,
            );
        }
        cx += char_w + run.letter_spacing;
    }
}

#[cold]
#[inline(never)]
fn paint_vertical_emphasis(
    canvas: &mut Canvas,
    run: &TextRun,
    clip: Option<Rect>,
    offset: (f32, f32),
    strip: f32,
    upright: bool,
) {
    let l4 = run.decoration.l4_data();
    if l4.emphasis_style == crate::css::EmphasisStyle::None {
        return;
    }
    let fonts = crate::font::active_fonts();
    let mark_size = (run.font_size * 0.5).max(4.0);
    let color = l4.emphasis_color.unwrap_or(run.color);
    let cx = if l4.emphasis_position.right {
        run.x + offset.0 + strip + l4.emphasis_clearance + mark_size * 0.55
    } else {
        run.x + offset.0 - l4.emphasis_clearance - mark_size * 0.55
    };
    let mut cy = run.y + offset.1;
    let upright_step = run.font_size + run.letter_spacing;
    for ch in run.text.chars() {
        let adv = if upright {
            run.font_size
        } else if fonts.is_builtin() {
            text_advance(run.font_size)
        } else {
            let mut buf = [0_u8; 4];
            fonts.measure(
                ch.encode_utf8(&mut buf),
                run.font_stack,
                run.font_size,
                run.font,
            )
        };
        if should_emphasize_char(ch) {
            paint_emphasis_mark(
                canvas,
                run,
                &l4.emphasis_style,
                cx,
                cy + adv * 0.5,
                mark_size,
                true,
                color,
                clip,
            );
        }
        cy += if upright {
            upright_step
        } else {
            adv + run.letter_spacing
        };
    }
}

// a silhouette draws colour glyphs in the run's colour, as their shadows are
fn paint_glyphs(
    canvas: &mut Canvas,
    run: &TextRun,
    clip: Option<Rect>,
    offset: (f32, f32),
    silhouette: bool,
) {
    paint_glyphs_colored(canvas, run, run.color, clip, offset, silhouette);
}

fn paint_glyphs_colored(
    canvas: &mut Canvas,
    run: &TextRun,
    color: Color,
    clip: Option<Rect>,
    offset: (f32, f32),
    silhouette: bool,
) {
    let fonts = crate::font::active_fonts();
    if !fonts.is_builtin() {
        paint_outline_text_colored(canvas, run, color, clip, offset, &fonts, silhouette, 0.0);
        return;
    }
    let cell = text_advance(run.font_size) + run.letter_spacing;
    let pixel = text_advance(run.font_size) / 6.0;
    let mut x = run.x;
    for character in run.text.chars() {
        let glyph = glyph_rows(character);
        for (row, bits) in glyph.iter().enumerate() {
            for column in 0..5 {
                if bits & (1 << (4 - column)) != 0 {
                    let width = if run.font.is_bold() {
                        pixel + 1.0
                    } else {
                        pixel
                    };
                    fill_rect_optional(
                        canvas,
                        x + column as f32 * pixel + offset.0,
                        run.y + row as f32 * pixel + offset.1,
                        width,
                        pixel,
                        color,
                        clip,
                    );
                }
            }
        }
        x += cell;
    }
}

// blink holds positions in 1/64 device pixel layout units, so a half pixel is exact and rounds
// up where float error would land just under it
// quantize only the line origin so kerning and shaping retain their fractional advances
fn ink_x(run: &TextRun, offset: f32, shift: f32, scale: f32) -> f32 {
    let start = (run.x - run.line_advance) * scale;
    (start * 64.0).floor() / 64.0 + (run.line_advance + offset - shift) * scale
}

fn layout_units(device: f32) -> f32 {
    (device * 64.0).round() / 64.0
}

fn paint_outline_text(
    canvas: &mut Canvas,
    run: &TextRun,
    clip: Option<Rect>,
    offset: (f32, f32),
    fonts: &crate::font::FontSet,
    silhouette: bool,
    stroke: f32,
) {
    paint_outline_text_colored(
        canvas, run, run.color, clip, offset, fonts, silhouette, stroke,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_outline_text_colored(
    canvas: &mut Canvas,
    run: &TextRun,
    color: Color,
    clip: Option<Rect>,
    offset: (f32, f32),
    fonts: &crate::font::FontSet,
    silhouette: bool,
    stroke: f32,
) {
    let scale = canvas.scale();
    let device_size = crate::font::pixel_size(run.font_size * scale);
    let shift = canvas.shift;
    let baseline = layout_units(
        (run.y + offset.1 - shift.1
            + fonts
                .metrics(run.font_stack, run.font_size, run.font)
                .ascent())
            * scale,
    );
    let pen = ink_x(run, offset.0, shift.0, scale);
    let device_clip = clip.map(|clip| Rect {
        x: (clip.x - shift.0) * scale,
        y: (clip.y - shift.1) * scale,
        width: clip.width * scale,
        height: clip.height * scale,
    });
    let run_bounds = glyph_bounds(canvas.width, canvas.height, device_clip);
    if run_bounds.0 >= run_bounds.1 || run_bounds.2 >= run_bounds.3 {
        return;
    }
    // css turns ligatures off when letters are spaced apart
    let text: std::borrow::Cow<'_, str> = if run.rtl {
        std::borrow::Cow::Owned(run.text.chars().map(crate::bidi::mirrored).collect())
    } else {
        std::borrow::Cow::Borrowed(run.text.as_str())
    };
    let shaped = fonts.shape_at_size(
        &text,
        run.font_stack,
        device_size,
        run.font,
        run.letter_spacing == 0.0,
    );
    paint_shaped_line(
        canvas,
        fonts,
        &shaped,
        device_clip,
        run_bounds,
        GlyphPaint {
            device_size,
            pen,
            baseline,
            color,
            rtl: run.rtl,
            spacing: run.letter_spacing * scale,
            silhouette,
            stroke: stroke * scale,
        },
    );
}

struct GlyphPaint {
    device_size: f32,
    pen: f32,
    baseline: f32,
    color: Color,
    rtl: bool,
    spacing: f32,
    silhouette: bool,
    stroke: f32,
}

fn paint_shaped_line(
    canvas: &mut Canvas,
    fonts: &crate::font::FontSet,
    shaped: &crate::font::ShapedRun,
    device_clip: Option<Rect>,
    run_bounds: (i32, i32, i32, i32),
    ink: GlyphPaint,
) {
    let GlyphPaint {
        device_size,
        pen,
        baseline,
        color,
        rtl,
        spacing,
        silhouette,
        stroke,
    } = ink;
    let total = shaped.width + spacing * shaped.glyphs.len() as f32;
    let gamma = text_gamma_table(color);
    let lcd = device_size <= 48.0;
    let no_planes = canvas.planes().is_empty();
    let no_masks = canvas.masks.is_empty();
    let subpixel_tables = (lcd && canvas.opaque && no_planes).then(|| subpixel_masks(color));
    let baseline_y = baseline.round() as i32;
    let has_clip = device_clip.is_some();
    let glyph_pad = device_size + stroke + 4.0;
    let clip_left = run_bounds.0 as f32;
    let clip_right = run_bounds.1 as f32;
    let mut last_color_face: usize = 0;
    let mut last_face_has_color = false;
    for (index, glyph) in shaped.glyphs.iter().enumerate() {
        let Some(face) = &glyph.face else {
            continue;
        };
        let glyph_size = device_size * glyph.scale;
        let (gx_off, gy_off) = shaped.offset(index, rtl || glyph.rtl);
        let offset = glyph.x + spacing * index as f32;
        // right-to-left glyphs are laid from the run's right edge leftward
        let x = if rtl {
            pen + total - offset - glyph.advance - spacing
        } else {
            pen + offset
        } + gx_off;
        if has_clip
            && (x + glyph.advance.max(0.0) + glyph_pad < clip_left || x - glyph_pad > clip_right)
        {
            continue;
        }
        // glyphs rasterize at quarter pixels, so the whole pixel comes from the same rounding
        let x = (x * 4.0).round() / 4.0;
        // font y grows upward while screen y grows downward
        let y_base = if gy_off == 0.0 {
            baseline_y
        } else {
            (baseline - gy_off).round() as i32
        };
        let colored = if stroke > 0.0 {
            None
        } else {
            let face_ptr = Rc::as_ptr(&face.face) as usize;
            if face_ptr != last_color_face {
                last_color_face = face_ptr;
                last_face_has_color = crate::color_glyph::has_color(&face.face);
            }
            if last_face_has_color {
                fonts.color_glyph(face, glyph.glyph, glyph_size, x, color)
            } else {
                None
            }
        };
        let origin = |left: i32, top: i32, width: usize, height: usize| {
            let px = (x.floor() as i32).saturating_add(left);
            let py = y_base.saturating_add(top);
            (px < run_bounds.1
                && py < run_bounds.3
                && px.saturating_add(width as i32) > run_bounds.0
                && py.saturating_add(height as i32) > run_bounds.2)
                .then_some((px, py))
        };
        if let Some(colored) = colored {
            let Some((px, py)) = origin(colored.left, colored.top, colored.width, colored.height)
            else {
                continue;
            };
            canvas.blend_color_glyph(px, py, &colored, color, silhouette, device_clip);
        } else if color.alpha != 0
            && let Some(bitmap) = fonts.text_glyph(face, glyph.glyph, glyph_size, x, stroke)
        {
            let Some((px, py)) = origin(bitmap.left, bitmap.top, bitmap.width, bitmap.height)
            else {
                continue;
            };
            canvas.blend_coverage_prepared(
                px,
                py,
                &bitmap,
                color,
                device_clip,
                run_bounds,
                gamma,
                subpixel_tables,
                lcd,
                no_planes,
                no_masks,
            );
        }
    }
}

// skia/BUILD.gn blends text in srgb with contrast 1 on windows and with gamma 1.2 and contrast
// 0.2 on linux
const TEXT_GAMMA: (f32, f32) = if cfg!(windows) {
    (0.0, 1.0)
} else {
    (1.2, 0.2)
};

// the coverage correction chromium's skia applies to text, one table per eighth of the text colour's luminance, so light text on dark keeps its weight
pub(crate) fn text_gamma_table(color: Color) -> &'static [u8; 256] {
    // skia's integer luminance of the gamma-encoded channels
    let luminance =
        (u32::from(color.red) * 54 + u32::from(color.green) * 183 + u32::from(color.blue) * 19)
            >> 8;
    text_gamma(luminance as u8)
}

// the table for one luminance, or for one channel of lcd text
fn text_gamma(luminance: u8) -> &'static [u8; 256] {
    static TABLES: std::sync::OnceLock<[[u8; 256]; 8]> = std::sync::OnceLock::new();
    let tables = TABLES.get_or_init(|| {
        std::array::from_fn(|level| {
            let level = level as u32;
            correcting_table(
                ((level << 5) | (level << 2) | (level >> 1)) as f32 / 255.0,
                TEXT_GAMMA,
            )
        })
    });
    &tables[usize::from(luminance >> 5)]
}

// pre-quantized 0..=32 lcd16 blend masks for each luminance bucket
fn subpixel_masks(color: Color) -> [&'static [u8; 256]; 3] {
    // lcd glyphs use rgb565 coverage, with an extra bit for green
    static MASKS: std::sync::OnceLock<[[u8; 256]; 16]> = std::sync::OnceLock::new();
    let masks = MASKS.get_or_init(|| {
        std::array::from_fn(|level| {
            let table = text_gamma(((level % 8) as u8) << 5);
            let shift = if level >= 8 { 2 } else { 3 };
            let max = 255u16 >> shift;
            table.map(|v| ((u16::from(v >> shift) * 255 + max / 2) / max) as u8)
        })
    });
    [
        &masks[usize::from(color.red >> 5)],
        &masks[8 + usize::from(color.green >> 5)],
        &masks[usize::from(color.blue >> 5)],
    ]
}

#[inline]
fn blend_lcd(
    dst: &mut [u8],
    source: [u8; 3],
    coverage: [u8; 3],
    tables: [&[u8; 256]; 3],
    alpha: u8,
) {
    if coverage == [0; 3] || alpha == 0 {
        return;
    }
    let mul = |v: u8, m: u8| ((u16::from(v) * u16::from(m) + 127) / 255) as u8;
    for c in 0..3 {
        let mask = tables[c][usize::from(coverage[c])];
        let m = if alpha == 255 { mask } else { mul(mask, alpha) };
        dst[c] = mul(source[c], m) + mul(dst[c], 255 - m);
    }
}

fn correcting_table(src: f32, (gamma, contrast): (f32, f32)) -> [u8; 256] {
    // a gamma of zero stands for the srgb curve, as in skia
    let to_luma = |value: f32| {
        if gamma == 0.0 {
            srgb_to_linear(value)
        } else {
            value.powf(gamma)
        }
    };
    let from_luma = |value: f32| {
        if gamma == 0.0 {
            linear_to_srgb(value)
        } else {
            value.powf(1.0 / gamma)
        }
    };
    let dst = 1.0 - src;
    let (linear_src, linear_dst) = (to_luma(src), to_luma(dst));
    // contrast fades out as the text approaches white
    let contrast = contrast * linear_dst;
    std::array::from_fn(|index| {
        let raw = index as f32 / 255.0;
        let alpha = raw + (1.0 - raw) * contrast * raw;
        let result = if (src - dst).abs() < 1.0 / 256.0 {
            alpha
        } else {
            let out = from_luma(linear_src * alpha + (1.0 - alpha) * linear_dst);
            // undo the linear blend the blit does next
            (out - dst) / (src - dst)
        };
        (result * 255.0).round().clamp(0.0, 255.0) as u8
    })
}

fn srgb_to_linear(value: f32) -> f32 {
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(value: f32) -> f32 {
    if value <= 0.0031308 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

fn glyph_rows(character: char) -> [u8; 7] {
    match character.to_ascii_uppercase() {
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'C' => [
            0b01111, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b01111,
        ],
        'D' => [
            0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'G' => [
            0b01111, 0b10000, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'I' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b11111,
        ],
        'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b00001, 0b00001, 0b11110,
        ],
        '6' => [
            0b01110, 0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110,
        ],
        '-' => [0, 0, 0, 0b11111, 0, 0, 0],
        '/' => [0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0, 0],
        '.' => [0, 0, 0, 0, 0, 0b00110, 0b00110],
        ':' => [0, 0b00110, 0b00110, 0, 0b00110, 0b00110, 0],
        '!' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0, 0b00100],
        '?' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0, 0b00100],
        '(' => [
            0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010,
        ],
        ')' => [
            0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000,
        ],
        _ => [0, 0, 0, 0, 0, 0, 0],
    }
}

#[cfg(test)]
mod tests {
    // the pairs edge draws a 2px inset border of each color with
    #[test]
    fn pixels_move_the_same_whether_one_thread_or_several_move_them() {
        // wide enough that several do
        let (width, height) = (1300_usize, 1100_usize);
        let stride = width * 4;
        let before: Vec<u8> = (0..stride * height)
            .map(|at| ((at / 4 * 31 + at / stride * 17) % 251) as u8)
            .collect();
        for by in [
            (0, -7),
            (0, 7),
            (0, -60),
            (0, -115),
            (-2, 115),
            (3, 40),
            (-5, -1),
            (9, 0),
            (0, 500),
            (0, -1099),
            (0, 2000),
        ] {
            for area in [[0, 0, 1300, 1100], [10, 20, 1290, 1060]] {
                let mut pixels = before.clone();
                Moved { area, by }.apply(&mut pixels, stride);
                let [left, top, right, bottom] = area.map(|edge| edge as i32);
                for y in 0..height as i32 {
                    for x in (0..width as i32).step_by(97).chain([left, right - 1]) {
                        let (from_x, from_y) = (x - by.0, y - by.1);
                        let inside = |x: i32, y: i32| {
                            (left..right).contains(&x) && (top..bottom).contains(&y)
                        };
                        let from = if inside(x, y) && inside(from_x, from_y) {
                            (from_x, from_y)
                        } else {
                            (x, y)
                        };
                        let at = |(x, y): (i32, i32)| y as usize * stride + x as usize * 4;
                        assert_eq!(
                            pixels[at((x, y))..][..4],
                            before[at(from)..][..4],
                            "{by:?} {area:?} at {x}, {y}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn glyph_clips_end_at_the_nearest_device_edge() {
        let rect = Rect {
            x: 0.75,
            y: 0.125,
            width: 18.5,
            height: 14.5,
        };
        assert_eq!(glyph_bounds(100, 50, Some(rect)), (1, 19, 0, 15));
    }

    #[test]
    fn carved_borders_shade_one_edge_and_light_the_other() {
        let gray = |value| Color::opaque(value, value, value);
        assert_eq!(edge_colors(gray(118)), (gray(202), gray(33)));
        assert_eq!(edge_colors(gray(240)), (gray(240), gray(156)));
        assert_eq!(edge_colors(Color::BLACK), (gray(168), gray(84)));
        assert_eq!(
            edge_colors(Color::opaque(255, 0, 0)).0,
            Color::opaque(255, 0, 0)
        );
    }

    #[test]
    fn a_caption_wider_than_its_video_wraps_onto_a_second_band() {
        let content = Rect {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 100.0,
        };
        let banded_rows = |lines: &[String]| {
            let mut canvas = Canvas::scaled(200.0, 100.0, 1.0, Color::WHITE);
            paint_captions(&mut canvas, content, 100.0, lines, 1.0, None);
            let rgba = canvas.rgba_pixels();
            (0..100)
                .filter(|&y| (0..200).any(|x| rgba[(y * 200 + x) * 4] < 100))
                .count()
        };
        let short = banded_rows(&["short words".to_string()]);
        let long = banded_rows(&["many short words ".repeat(4).trim().to_string()]);
        assert_eq!((short, long), (6, 12));
    }

    #[test]
    fn a_background_with_only_a_ratio_fits_its_area() {
        let layer = |size: BackgroundSize| BackgroundLayer {
            image: LayerImage::None,
            resolution: 1.0,
            size,
            position: (crate::css::Length::px(0.0), crate::css::Length::px(0.0)),
            repeat: crate::css::BackgroundRepeat { x: false, y: false },
            mode: crate::css::MaskMode::MatchSource,
            composite: crate::css::MaskComposite::Add,
            clip: crate::css::MaskBox::BorderBox,
            origin: crate::css::MaskBox::BorderBox,
            mask_insets: None,
            attachment: crate::css::Attachment::Scroll,
            blend: BlendMode::Normal,
            replaces: false,
        };
        let ratio = crate::image::parse_svg(r#"<svg viewBox="0 0 40 20"></svg>"#).expect("svg");
        let sized = Image::new(40, 20);
        let place = |width: f32, height: f32, image: &Image, size: BackgroundSize| {
            let area = Rect {
                x: 0.0,
                y: 0.0,
                width,
                height,
            };
            let tile = background_placement(area, Some(image), &layer(size), 16.0);
            (tile.width, tile.height)
        };
        assert_eq!(
            place(200.0, 50.0, &ratio, BackgroundSize::Auto),
            (100.0, 50.0)
        );
        assert_eq!(
            place(200.0, 50.0, &sized, BackgroundSize::ScaleDown),
            place(200.0, 50.0, &sized, BackgroundSize::Auto)
        );
        assert_eq!(
            place(20.0, 50.0, &sized, BackgroundSize::ScaleDown),
            place(20.0, 50.0, &sized, BackgroundSize::Contain)
        );
        assert_eq!(
            place(50.0, 200.0, &ratio, BackgroundSize::Auto),
            (50.0, 25.0)
        );
        assert_eq!(
            place(200.0, 50.0, &sized, BackgroundSize::Auto),
            (40.0, 20.0)
        );
        let explicit = |width: crate::css::Length, height: crate::css::Length| {
            BackgroundSize::Explicit(width, height)
        };
        assert_eq!(
            place(
                200.0,
                50.0,
                &ratio,
                explicit(crate::css::Length::Auto, crate::css::Length::px(30.0))
            ),
            (60.0, 30.0)
        );
        assert_eq!(
            place(
                200.0,
                50.0,
                &ratio,
                explicit(crate::css::Length::Auto, crate::css::Length::Auto)
            ),
            (100.0, 50.0)
        );
    }

    #[test]
    fn a_video_frame_takes_a_whole_number_of_device_pixels_from_its_fitted_offset() {
        // a 16:9 frame contained in a 3464 by 1948 box at 56, 78
        let fitted = super::Rect {
            x: 56.444,
            y: 78.0,
            width: 3463.111,
            height: 1948.0,
        };
        let sized = super::whole_sized(fitted, 1.0);
        assert_eq!(
            (sized.x, sized.width, sized.height),
            (56.444, 3463.0, 1948.0)
        );
        // the right edge then snaps to 3519, where snapping the fitted rect gave 3520
        assert_eq!((sized.x + sized.width).round(), 3519.0);
        assert_eq!((fitted.x + fitted.width).round(), 3520.0);
        let dense = super::whole_sized(fitted, 1.5);
        assert_eq!(dense.width * 1.5, 5195.0);
    }

    use super::*;

    // how much of a pixel a shape covers once blurred by a gaussian of deviation `sigma`, in
    // device pixels; a blurred edge is the error function of the distance to it, exact axis by
    // axis for a square shape, and an unblurred square covers each pixel by its overlap
    fn shadow_coverage(shape: Shape, sigma: f32, point: (f32, f32)) -> f32 {
        let sharp = sigma < 0.5;
        let scale = sigma * std::f32::consts::SQRT_2;
        if shape.is_square() {
            let axis = |start: f32, length: f32, at: f32| {
                if length <= 0.0 {
                    0.0
                } else if sharp {
                    ((start + length).min(at + 0.5) - start.max(at - 0.5)).clamp(0.0, 1.0)
                } else {
                    0.5 * (erf((at - start) / scale) - erf((at - start - length) / scale))
                }
            };
            return axis(shape.x, shape.width, point.0) * axis(shape.y, shape.height, point.1);
        }
        if sharp {
            return (0.5 - shape.signed_distance(point)).clamp(0.0, 1.0);
        }
        // a rounded shape blurs row by row, as gpui draws shadows: each row is a span whose ends
        // follow the corner curve and blurs exactly across, and four rows under the gaussian sum
        // the blur down
        let half = (shape.width / 2.0, shape.height / 2.0);
        let local = (point.0 - shape.x - half.0, point.1 - shape.y - half.1);
        let corner = match (local.0 > 0.0, local.1 > 0.0) {
            (false, false) => 0,
            (true, false) => 1,
            (true, true) => 2,
            (false, true) => 3,
        };
        let (radius_x, radius_y) = shape.radii[corner];
        let radius = ((radius_x + radius_y) / 2.0).min(half.0).min(half.1);
        let start = (-3.0 * sigma).clamp(local.1 - half.1, local.1 + half.1);
        let end = (3.0 * sigma).clamp(local.1 - half.1, local.1 + half.1);
        let step = (end - start) / 4.0;
        (0..4)
            .map(|sample| {
                let offset = start + step * (sample as f32 + 0.5);
                let row = (half.1 - radius - (local.1 - offset).abs()).min(0.0);
                let reach = half.0 - radius + (radius * radius - row * row).max(0.0).sqrt();
                let span = 0.5 * (erf((local.0 + reach) / scale) - erf((local.0 - reach) / scale));
                let weight = (-offset * offset / (2.0 * sigma * sigma)).exp()
                    / (sigma * (2.0 * std::f32::consts::PI).sqrt());
                span * weight * step
            })
            .sum()
    }

    // a shadow filled a row at a time must come out as it does asking every pixel for the
    // blurred coverage on its own

    #[test]
    fn round_cornered_dashes_run_one_loop_with_the_counts_edge_draws() {
        let rounded = |width: f32, radius: f32, style| {
            let outer = Shape {
                x: 0.0,
                y: 0.0,
                width: 80.0,
                height: 50.0,
                radii: [(radius, radius); 4],
            };
            DashedLoop::new(&outer, width, style).expect("loop")
        };
        for (width, radius, style, count) in [
            (4.0, 12.0, BorderStyle::Dashed, 19.0),
            (6.0, 20.0, BorderStyle::Dotted, 17.0),
            (2.0, 25.0, BorderStyle::Dashed, 21.0),
        ] {
            let path = rounded(width, radius, style);
            assert!((path.starts[8].floor() / path.period - count).abs() < 1e-3);
            for along in [3.0, 40.0, 75.0, 130.0, 190.0] {
                assert!(
                    (path.along(path.point(along)) - along).abs() < 0.01,
                    "{along}"
                );
            }
        }
        let thin = rounded(3.0, 12.0, BorderStyle::Dotted);
        assert_eq!(
            (thin.period, thin.edges[0], thin.radii[0]),
            (6.0, 1.0, 11.0)
        );
        let square = Shape {
            x: 0.0,
            y: 0.0,
            width: 80.0,
            height: 50.0,
            radii: [(0.0, 0.0), (30.0, 30.0), (0.0, 0.0), (0.0, 0.0)],
        };
        assert!(DashedLoop::new(&square, 5.0, BorderStyle::Dashed).is_none());
    }

    #[test]
    fn dashes_take_chromium_lengths_and_fit_whole_along_a_side() {
        let covered = |width: f32, length: f32, along: f32| {
            let spot = BorderSpot {
                along,
                across: 0.0,
                width,
                length,
            };
            border_pixel(BorderStyle::Dashed, Color::BLACK, 0, spot).1
        };
        // 20px dashes and gaps of a third over 8 on a 105px side of a 10px border
        assert_eq!(
            [10.0, 24.0, 30.0, 104.0].map(|along| covered(10.0, 105.0, along)),
            [1.0, 0.0, 1.0, 1.0]
        );
        // a side with no room for two dashes stays solid
        assert_eq!(covered(10.0, 40.0, 25.0), 1.0);
        // 3px dashes on a 1px border, with gaps of 16/7
        assert_eq!(
            [1.0, 4.0, 6.5].map(|along| covered(1.0, 40.0, along)),
            [1.0, 0.0, 1.0]
        );
        // three 10px dots 5px apart fill a 40px side, where rounding to two would leave 20
        let dotted = |along: f32| {
            let spot = BorderSpot {
                along,
                across: 5.0,
                width: 10.0,
                length: 40.0,
            };
            border_pixel(BorderStyle::Dotted, Color::BLACK, 0, spot).1
        };
        assert_eq!([5.0, 12.5, 20.0, 35.0].map(dotted), [1.0, 0.0, 1.0, 1.0]);
        // rows of 2px and 3px dots read from edge, one for each leftover length
        for (width, row) in [
            (2.0, "##..##..##..##..##"),
            (2.0, "##...##..##..##..##"),
            (2.0, "##.##..##..##..##.##"),
            (2.0, "##.##..##..##..##..##"),
            (3.0, "###...###...###...###"),
            (3.0, "###....###...###...###"),
            (3.0, "###....###...###....###"),
            (3.0, "####...###...###....####"),
            (3.0, "###..###...###...###..###"),
            (3.0, "###..###...###...###...###"),
        ] {
            let drawn: String = (0..row.len())
                .map(|x| {
                    let spot = BorderSpot {
                        along: x as f32 + 0.5,
                        across: 1.0,
                        width,
                        length: row.len() as f32,
                    };
                    let coverage = border_pixel(BorderStyle::Dotted, Color::BLACK, 0, spot).1;
                    if coverage > 0.0 { '#' } else { '.' }
                })
                .collect();
            assert_eq!(drawn, row);
        }
    }
    #[test]
    fn shadows_fill_by_rows_as_they_do_pixel_by_pixel() {
        fn fill_each_pixel(canvas: &mut Canvas, shadow: &ShadowFill, clip: Option<Rect>) {
            let shape = canvas.device_shape(shadow.shape);
            let frame = canvas.device_shape(shadow.frame);
            let clip = clip.map(|clip| canvas.device_shape(Shape::square(clip)));
            let sigma = shadow.blur * canvas.scale / 2.0;
            // a shadow is drawn as far as its blur radius and no further
            let reach = if shadow.inset {
                frame
            } else {
                shape.outset(shadow.blur * canvas.scale)
            };
            for pixel_y in 0..canvas.height {
                for pixel_x in 0..canvas.width {
                    let center = (pixel_x as f32 + 0.5, pixel_y as f32 + 0.5);
                    let reached = pixel_x as f32 >= reach.x.floor()
                        && (pixel_x as f32) < (reach.x + reach.width).ceil()
                        && pixel_y as f32 >= reach.y.floor()
                        && (pixel_y as f32) < (reach.y + reach.height).ceil();
                    if !reached || clip.is_some_and(|clip| clip.coverage(center) <= 0.0) {
                        continue;
                    }
                    let inside = shadow_coverage(frame, 0.0, center);
                    let covered = shadow_coverage(shape, sigma, center);
                    let alpha = if shadow.inset {
                        inside * (1.0 - covered)
                    } else {
                        (1.0 - inside) * covered
                    };
                    if alpha > 0.0 {
                        let color = shadow.color.scale_alpha(alpha.min(1.0));
                        canvas.blend_pixel(pixel_x, pixel_y, color);
                    }
                }
            }
        }
        let rounded = [(9.0, 9.0), (2.0, 14.0), (0.0, 0.0), (20.0, 6.0)];
        let boxes = [
            (SQUARE_CORNERS, (12.3, 9.7, 40.4, 30.2)),
            (rounded, (12.3, 9.7, 40.4, 30.2)),
            ([(40.0, 40.0); 4], (20.0, 12.0, 24.0, 24.0)),
            (rounded, (-5.0, 30.0, 30.0, 40.0)),
        ];
        let clips = [
            None,
            Some(Rect {
                x: 9.3,
                y: 4.1,
                width: 33.4,
                height: 27.9,
            }),
        ];
        for (radii, (x, y, width, height)) in boxes {
            for blur in [0.0, 0.4, 3.0, 14.0] {
                for inset in [false, true] {
                    for clip in clips {
                        let frame = Shape {
                            x,
                            y,
                            width,
                            height,
                            radii,
                        };
                        let shadow = |spread: f32| ShadowFill {
                            shape: Shape {
                                x: x + 2.0,
                                y: y + 3.0,
                                ..frame.outset(spread)
                            },
                            blur,
                            frame,
                            inset,
                            color: Color::rgba(10, 20, 30, 200),
                        };
                        let spread = if inset { -2.5 } else { 1.5 };
                        let mut by_rows = Canvas::scaled(66.0, 60.0, 1.5, Color::WHITE);
                        let mut by_pixels = Canvas::scaled(66.0, 60.0, 1.5, Color::WHITE);
                        by_rows.fill_shadow(shadow(spread), clip);
                        fill_each_pixel(&mut by_pixels, &shadow(spread), clip);
                        assert!(
                            by_rows.pixels == by_pixels.pixels,
                            "{frame:?} blurred {blur} inset {inset} in {clip:?}"
                        );
                    }
                }
            }
        }
    }

    // a ramp's table keeps every pixel within a level of its exact color, and a hard stop
    // exactly where it falls
    #[test]
    fn a_tabled_ramp_matches_the_exact_one_to_a_level() {
        let ramp = |repeating: bool| Ramp {
            corner: (4.0, 2.0),
            scale: 1.5,
            size: (300.0, 200.0),
            repeat: (false, false),
            shape: RampShape::Radial((120.0, 60.0), (150.0, 90.0)),
            repeating,
            stops: vec![
                (0.0, [250.0, 240.0, 230.0, 1.0]),
                (0.5317, [10.0, 120.0, 40.0, 0.7]),
                (0.5317, [200.0, 0.0, 90.0, 0.9]),
                (0.8, [0.0, 0.0, 0.0, 0.0]),
            ],
            interpolation: None,
            reach: 225.0,
            table: std::cell::OnceCell::new(),
        };
        for repeating in [false, true] {
            let ramp = ramp(repeating);
            for y in [2.5, 60.25, 93.0, 150.5] {
                // finer than the table, so some points fall in the step a stop splits
                for x in (0..45_000).map(|x| x as f32 / 100.0) {
                    let (exact, tabled) = (ramp.color_at((x, y)), ramp.tabled_color_at((x, y)));
                    let apart = [
                        exact.red.abs_diff(tabled.red),
                        exact.green.abs_diff(tabled.green),
                        exact.blue.abs_diff(tabled.blue),
                        exact.alpha.abs_diff(tabled.alpha),
                    ];
                    assert!(
                        apart.iter().all(|&apart| apart <= 1),
                        "at {x}, {y}: {exact:?} {tabled:?}"
                    );
                }
            }
            assert!(ramp.table.get().is_some_and(Option::is_some));
        }
    }

    // a shape filled by whole runs and by steady rows or columns of its paint must come out
    // as it does asking every pixel for its coverage and color
    #[test]
    fn shapes_fill_by_runs_as_they_do_pixel_by_pixel() {
        fn fill_each_pixel(canvas: &mut Canvas, shape: Shape, paint: &Paint, clip: Option<Rect>) {
            let device = canvas.device_shape(shape);
            let clip = clip.map(|clip| canvas.device_shape(Shape::square(clip)));
            for pixel_y in 0..canvas.height {
                for pixel_x in 0..canvas.width {
                    let center = (pixel_x as f32 + 0.5, pixel_y as f32 + 0.5);
                    let coverage = device.coverage(center);
                    let color = paint.pixel_color(paint.steady(), center);
                    if clip.is_some_and(|clip| clip.coverage(center) <= 0.0)
                        || coverage <= 0.0
                        || color.alpha == 0
                    {
                        continue;
                    }
                    canvas.blend_pixel(pixel_x, pixel_y, color.scale_alpha(coverage.min(1.0)));
                }
            }
        }
        let scale = 1.5;
        let ramp = |axis: (f32, f32), repeat: (bool, bool)| {
            Paint::Ramp(Ramp {
                corner: (9.0, 6.0),
                scale,
                size: (40.0, 30.0),
                repeat,
                shape: RampShape::Linear((0.0, 0.0), axis),
                repeating: false,
                stops: vec![
                    (0.0, [200.0, 30.0, 10.0, 1.0]),
                    (0.6, [5.0, 60.0, 110.0, 0.5]),
                    (1.0, [0.0, 0.0, 0.0, 0.0]),
                ],
                interpolation: None,
                reach: 60.0,
                table: std::cell::OnceCell::new(),
            })
        };
        let paints = [
            Paint::Solid(Color::rgba(20, 90, 200, 255)),
            Paint::Solid(Color::rgba(20, 90, 200, 120)),
            ramp((0.0, 1.0 / 30.0), (false, false)),
            ramp((1.0 / 40.0, 0.0), (false, false)),
            ramp((1.0 / 40.0, 0.0), (true, true)),
            ramp((0.02, 0.02), (false, true)),
        ];
        let shapes = [
            ([(8.0, 8.0); 4], (3.3, 2.7, 50.5, 37.2)),
            (
                [(30.0, 12.0), (0.0, 0.0), (4.0, 20.0), (60.0, 60.0)],
                (0.0, 0.0, 44.0, 41.0),
            ),
            ([(3.0, 3.0); 4], (10.2, 10.6, 0.8, 20.0)),
            ([(2.0, 2.0); 4], (-6.0, -4.0, 30.0, 70.0)),
            // every edge 0.45 of a device pixel past a pixel center
            ([(4.0, 4.0); 4], (4.7, 4.7, 30.6, 22.6)),
        ];
        let clips = [
            None,
            Some(Rect {
                x: 7.3,
                y: 5.1,
                width: 21.4,
                height: 17.9,
            }),
        ];
        for paint in &paints {
            for (radii, (x, y, width, height)) in shapes {
                for clip in clips {
                    let shape = Shape {
                        x,
                        y,
                        width,
                        height,
                        radii,
                    };
                    let mut by_runs = Canvas::scaled(60.0, 44.0, scale, Color::WHITE);
                    let mut by_pixels = Canvas::scaled(60.0, 44.0, scale, Color::WHITE);
                    by_runs.fill_shape(shape, paint, clip);
                    fill_each_pixel(&mut by_pixels, shape, paint, clip);
                    assert!(by_runs.pixels == by_pixels.pixels, "{shape:?} in {clip:?}");
                }
            }
        }
    }

    // a mask with square corners on whole device pixels hides what the same one as a polygon does,
    // which is asked at every pixel
    #[test]
    fn what_masks_hide_is_left_out_as_it_is_pixel_by_pixel() {
        let scale = 1.5;
        let mut state = 0x2545_f491_u32;
        let mut up_to = |most: u32| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state % (most + 1)
        };
        let mut picture = Image::new(19, 13);
        for (index, pixel) in picture.pixels.iter_mut().enumerate() {
            let index = index as u8;
            let alpha = if index.is_multiple_of(5) { 90 } else { 255 };
            *pixel = Color::rgba(index.wrapping_mul(7), index.wrapping_mul(31), index, alpha);
        }
        for case in 0..600 {
            let (x, y) = (up_to(90) as f32, up_to(66) as f32);
            let (width, height) = (up_to(60) as f32, up_to(50) as f32);
            let hides = Shape::square(Rect {
                x,
                y,
                width,
                height,
            });
            let corners = [
                (x, y),
                (x + width, y),
                (x + width, y + height),
                (x, y + height),
            ];
            let mut any = || up_to(700) as f32 / 10.0;
            let round = Shape::from_rect(
                Rect {
                    x: any(),
                    y: any() - 20.0,
                    width: any() + 20.0,
                    height: any() + 20.0,
                },
                [(any(), any()); 4],
            );
            let rect = Rect {
                x: any() - 15.0,
                y: any() - 15.0,
                width: any() + 1.0,
                height: any() + 1.0,
            };
            let curve = any() / 7.0;
            let shape = Shape::from_rect(rect, [(curve, curve); 4]);
            let color = Color::rgba(20, 90, 200, if case % 2 == 0 { 255 } else { 120 });
            let also_round = up_to(2) == 0;
            let paint = |by_pixels: bool| {
                let mut canvas = Canvas::scaled(60.0, 44.0, scale, Color::WHITE);
                canvas.masks.push(match by_pixels {
                    true => Mask::Polygon {
                        even_odd: false,
                        points: corners.to_vec(),
                    },
                    false => Mask::Rounded(hides),
                });
                if also_round {
                    canvas.masks.push(Mask::Background(round));
                }
                match case % 6 {
                    0 => canvas.fill_rect(rect.x, rect.y, rect.width, rect.height, color),
                    1 => canvas.fill_shape(shape, &Paint::Solid(color), None),
                    2 => canvas.fill_border(
                        shape,
                        shape.inset(ResolvedEdges {
                            top: 2.0,
                            right: 2.0,
                            bottom: 2.0,
                            left: 2.0,
                        }),
                        &BorderSides {
                            widths: [2.0; 4],
                            styles: [BorderStyle::Solid; 4],
                            colors: [color; 4],
                        },
                        None,
                    ),
                    3 => canvas.fill_shadow(
                        ShadowFill {
                            shape,
                            blur: 6.0,
                            frame: shape,
                            inset: false,
                            color,
                        },
                        None,
                    ),
                    4 => paint_image(
                        &mut canvas,
                        ImageDraw {
                            image: &picture,
                            placement: rect,
                            area: shape,
                            clip: None,
                            opacity: 1.0,
                            repeat: (false, false),
                            video: None,
                            nearest: false,
                        },
                    ),
                    _ => {
                        let turned = crate::transform::Matrix::translate(3.3, 2.6, 0.0);
                        let layer = canvas.transformed_layer(rect, &turned, None, 0.0, 1.0);
                        if let Some(mut layer) = layer {
                            let whole = layer.canvas.extent();
                            (layer.canvas).fill_shape(shape, &Paint::Solid(color), Some(whole));
                            canvas.composite_transformed(layer, &turned, None, 0.8);
                        }
                    }
                }
                canvas.pixels
            };
            assert!(
                paint(false) == paint(true),
                "case {case}: {shape:?} in {hides:?} and {round:?}, {also_round}"
            );
        }
    }

    #[test]
    fn subpixel_text_uses_the_full_green_mask_and_preserves_opaque_destinations() {
        let masks = subpixel_masks(Color::BLACK);
        for coverage in 0..=255 {
            let raw = u16::from(text_gamma(0)[coverage]);
            let expected = [(raw >> 3) * 255, (raw >> 2) * 255, (raw >> 3) * 255];
            let mut dst = [255; 4];
            blend_lcd(&mut dst, [0; 3], [coverage as u8; 3], masks, 255);
            for (i, max) in [31u16, 63, 31].into_iter().enumerate() {
                assert_eq!(dst[i], 255 - ((expected[i] + max / 2) / max) as u8);
            }
            assert_eq!(dst[3], 255);
        }
        let mut dst = [15, 32, 63, 255];
        blend_lcd(
            &mut dst,
            [255, 255, 255],
            [255; 3],
            subpixel_masks(Color::WHITE),
            0,
        );
        assert_eq!(dst, [15, 32, 63, 255]);
        blend_lcd(
            &mut dst,
            [255, 255, 255],
            [255; 3],
            subpixel_masks(Color::WHITE),
            128,
        );
        assert_eq!(dst, [135, 144, 159, 255]);
    }

    #[test]
    fn text_coverage_thickens_light_text_more_than_dark_text() {
        let white = text_gamma_table(Color::WHITE);
        let black = text_gamma_table(Color::BLACK);
        for table in [white, black] {
            assert_eq!((table[0], table[255]), (0, 255));
            assert!(table.windows(2).all(|pair| pair[0] <= pair[1]));
        }
        // white on black follows the gamma curve while contrast keeps black on white near linear
        let expected = if cfg!(windows) {
            (188, 119)
        } else {
            (144, 124)
        };
        assert_eq!((white[128], black[128]), expected);
    }

    const DAMAGE_PAGE: &str = concat!(
        "<html><body><main><div id='dot'></div><p id='words'>Recording now, 02:42</p>",
        "<section id='list'><div class='row'>alpha</div><div class='row'>beta</div>",
        "<div class='row' id='far'>gamma</div></section><div id='turned'>turned</div>",
        "<div id='soft'></div><input id='field' value='clip name'>",
        "<div id='fade'>fading</div></main></body></html>",
    );

    const DAMAGE_STYLE: &str = concat!(
        "html, body { margin: 0; background: #121315; color: #e8e8e8; font: 13px sans-serif }",
        "main { padding: 13px }",
        "#dot { width: 9px; height: 9px; border-radius: 50%; background: #ff4d4d; margin: 7px }",
        "#list { height: 41px; overflow: auto; border: 1px solid #333; border-radius: 6px }",
        ".row { height: 18px; padding: 0 5px; background: linear-gradient(#202124, #2a2b2e) }",
        ".row { text-shadow: 0 1px 3px #000 } .row:first-child { opacity: 0.8 }",
        "#turned { width: 60px; transform: rotate(8deg); background: #335; margin: 9px 21px }",
        "#soft { width: 30px; height: 12px; background: #4a8; filter: blur(2px); margin: 3px }",
        "#field { outline: 2px solid #8af; outline-offset: 1px; margin: 5px }",
        "#fade { opacity: 0.6; box-shadow: 0 1px 3px #000 }",
    );

    fn damage_layout(extra: &str, scrolled: f32) -> LayoutDocument {
        let document = Document::parse_markup(DAMAGE_PAGE).expect("document should parse");
        let mut state = crate::css::StyleState::default();
        let list = document
            .find_element_by_id("list")
            .expect("the list exists");
        state
            .scroll_offsets
            .make_mut()
            .insert(list, (0.0, scrolled));
        let stylesheet =
            Stylesheet::parse(&format!("{DAMAGE_STYLE}{extra}")).expect("stylesheet should parse");
        crate::layout::layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 157.0,
                height: 233.0,
            },
            &state,
        )
    }

    #[test]
    fn repainting_the_damage_matches_a_whole_frame() {
        let frames = [
            (
                "#dot { box-shadow: 0 0 0 2px rgba(255, 77, 77, 0.2) }",
                "#dot { box-shadow: 0 0 0 6px rgba(255, 77, 77, 0.05) }",
            ),
            ("", "#fade { opacity: 0.35 }"),
            ("", "#far { color: #ff0 }"),
            ("", "#words { text-shadow: 1px 2px 3px #f00 }"),
            (
                "#words { text-decoration: underline }",
                "#words { text-decoration: underline wavy #8af }",
            ),
            ("", "#field { outline-color: #f80 }"),
            ("", "#soft { background: #a48 }"),
            // a rotated box repaints where its corners land
            ("", "#turned { background: #533 }"),
            // two changes far apart, which repaint as two rectangles
            ("", "#dot { background: #4dff4d } #fade { opacity: 0.35 }"),
        ];
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/fonts/ceri-test.ttf"
        );
        let face = crate::font::FontFace::parse(std::fs::read(path).expect("the font should read"))
            .expect("the font should parse");
        let outlines = std::rc::Rc::new(crate::font::FontSet::new(std::rc::Rc::new(face), None));
        for (outlined, scale, scrolled) in [false, true]
            .into_iter()
            .flat_map(|outlined| [1.0, 1.5, 2.0].map(|scale| (outlined, scale)))
            .flat_map(|(outlined, scale)| [0.0, 7.5].map(|scrolled| (outlined, scale, scrolled)))
        {
            let _fonts = outlined.then(|| crate::font::use_fonts(outlines.clone(), 1.0));
            for (before, after) in frames {
                let old = damage_layout(before, scrolled);
                let new = damage_layout(after, scrolled);
                let Damage::Areas(areas) = damage((&old, &[]), (&new, &[]), &[]) else {
                    panic!("{after} should damage an area");
                };
                let mut canvas = paint_with_canvases(&old, &[], scale, false);
                for &area in &areas {
                    repaint(&mut canvas, &new, &[], area);
                }
                let whole = paint_with_canvases(&new, &[], scale, false);
                let width = whole.width() as usize;
                let differing = canvas
                    .rgba_pixels()
                    .chunks(4)
                    .zip(whole.rgba_pixels().chunks(4))
                    .enumerate()
                    .filter(|(_, (a, b))| a != b)
                    .map(|(index, _)| (index % width, index / width))
                    .collect::<Vec<_>>();
                assert!(
                    differing.is_empty(),
                    "{after} at {scale}x scrolled {scrolled} outlined {outlined}: {} pixels from {:?} to {:?} differ, damage {areas:?}",
                    differing.len(),
                    differing.first(),
                    differing.last(),
                );
            }
        }
    }

    const SCROLL_PAGE: &str = concat!(
        "<html><body><header id='bar'>pinned bar</header><main><p>Recordings, 12 today</p>",
        "<section id='list'><div class='row'>alpha</div><div class='row'>beta</div>",
        "<div class='row' id='held'>gamma <i id='tag'>new</i></div><div class='row'>delta</div>",
        "<div class='row'>epsilon</div><div class='row'>zeta</div><div class='row'>eta</div>",
        "<div class='row'>theta</div><div class='row'>iota</div><b id='loose'>loose</b>",
        "</section><div id='over'>over</div><div id='filler'></div></main></body></html>",
    );

    const SCROLL_STYLE: &str = concat!(
        "html, body { margin: 0; background: #121315; color: #e8e8e8; font: 13px sans-serif }",
        "main { padding: 13px } p { margin: 0 0 7px }",
        "#bar { position: fixed; bottom: 3px; left: 40px; width: 70px; height: 14px; background: #345 }",
        "#list { height: 90px; overflow: auto; border: 1px solid #333; border-radius: 6px }",
        ".row { height: 18px; padding: 0 5px; background: linear-gradient(#202124, #2a2b2e) }",
        ".row { text-shadow: 0 1px 3px #000 } #held { position: relative }",
        "#tag { position: absolute; right: 4px; top: 2px; color: #8af }",
        "#loose { position: absolute; left: 90px; top: 50px; background: #533 }",
        "#over { position: absolute; left: 20px; top: 60px; width: 30px; height: 9px }",
        "#over { background: rgba(255, 128, 0, 0.5) } #filler { height: 400px }",
    );

    fn scroll_layout(list: f32, root: f32) -> LayoutDocument {
        let document = Document::parse_markup(SCROLL_PAGE).expect("document should parse");
        let mut state = crate::css::StyleState::default();
        let scroller = document
            .find_element_by_id("list")
            .expect("the list exists");
        state
            .scroll_offsets
            .make_mut()
            .insert(scroller, (0.0, list));
        state
            .scroll_offsets
            .make_mut()
            .insert(document.root(), (0.0, root));
        let stylesheet = Stylesheet::parse(SCROLL_STYLE).expect("stylesheet should parse");
        crate::layout::layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 157.0,
                height: 233.0,
            },
            &state,
        )
    }

    #[test]
    fn scrolling_the_pixels_matches_a_whole_frame_to_a_level() {
        let moves = [
            ((0.0, 0.0), (6.0, 0.0)),
            ((6.0, 0.0), (36.0, 0.0)),
            ((36.0, 0.0), (12.0, 0.0)),
            ((12.0, 30.0), (24.0, 30.0)),
            ((6.0, 0.0), (6.0, 12.0)),
            ((6.0, 12.0), (6.0, 72.0)),
            ((6.0, 72.0), (6.0, 12.0)),
        ];
        for scale in [1.0, 1.5, 2.0] {
            for ((list, root), (next_list, next_root)) in moves {
                let old = scroll_layout(list, root);
                let new = scroll_layout(next_list, next_root);
                let mut canvas = paint_with_canvases(&old, &[], scale, false);
                let plan = scroll_repaint(&canvas, &old, &new, false).unwrap_or_else(|| {
                    panic!("{list},{root} to {next_list},{next_root} should move pixels")
                });
                scroll(&mut canvas, plan, &new, &[], Vec::new());
                // positions moved in f32 can round a gradient channel the other way, a level at most
                let whole = paint_with_canvases(&new, &[], scale, false);
                let width = whole.width() as usize;
                let differing = canvas
                    .rgba_pixels()
                    .chunks(4)
                    .zip(whole.rgba_pixels().chunks(4))
                    .enumerate()
                    .filter(|(_, (a, b))| a.iter().zip(*b).any(|(a, b)| a.abs_diff(*b) > 1))
                    .map(|(index, _)| (index % width, index / width))
                    .collect::<Vec<_>>();
                assert!(
                    differing.is_empty(),
                    "{list},{root} to {next_list},{next_root} at {scale}x: {} pixels from {:?} to {:?} differ",
                    differing.len(),
                    differing.first(),
                    differing.last(),
                );
            }
        }
    }

    #[test]
    fn scrolling_a_busy_page_shares_rows_and_matches_the_settled_frame() {
        let rows = (0..60)
            .map(|n| format!("<article><span>row {n}</span><b>#{n}</b></article>"))
            .collect::<String>();
        let html = format!("<html><body><main id='list'>{rows}</main></body></html>");
        let document = Document::parse_markup(&html).unwrap();
        let list = document.find_element_by_id("list").unwrap();
        let viewport = Size {
            width: 240.0,
            height: 180.0,
        };
        for (nested, sticky) in [(false, false), (true, false), (false, true)] {
            let mut css = String::from(
                "body {margin:0} article {height:24px;display:flex}
                 article:nth-child(even) {background:#ace} span {flex:1} b {width:50px}",
            );
            if nested {
                css.push_str("main {height:120px; overflow:auto; margin:4px}");
            }
            if sticky {
                css.push_str("article:first-child {position:sticky; top:0; background:#ddd}");
            }
            let sheet = Stylesheet::parse(&css).unwrap();
            let scroller = if nested { list } else { document.root() };
            let mut state = crate::css::StyleState::default();
            let mut previous =
                crate::layout::layout_with_state(&document, &sheet, viewport, &state);
            for y in [36.0, 144.0, 72.0, 0.0] {
                state.scroll_offsets.make_mut().insert(scroller, (0.0, y));
                let moved = crate::layout::rescroll_for_now(&previous, &state.scroll_offsets);
                let settled = crate::layout::layout_with_state(&document, &sheet, viewport, &state);
                for scale in [1.0, 1.25, 1.5, 2.0] {
                    let mut canvas = paint_with_canvases(&previous, &[], scale, false);
                    let plan = scroll_repaint(&canvas, &previous, &moved, false).unwrap();
                    scroll(&mut canvas, plan, &moved, &[], Vec::new());
                    let fresh = paint_with_canvases(&settled, &[], scale, false);
                    assert!(
                        canvas.rgba_pixels() == fresh.rgba_pixels(),
                        "{nested} {sticky} {scale} {y}"
                    );
                }
                for y in [8.0, 47.0, 92.0, 160.0] {
                    assert_eq!(moved.hit_test(20.0, y), settled.hit_test(20.0, y));
                }
                assert!(Rc::ptr_eq(
                    &previous.body().children[0].children[5].children[0],
                    &moved.body().children[0].children[5].children[0],
                ));
                previous = moved;
            }
        }
    }

    #[test]
    fn scrolling_falls_back_where_pixels_cannot_move() {
        let old = scroll_layout(0.0, 0.0);
        let canvas = paint_with_canvases(&old, &[], 1.5, false);
        // a css pixel is a pixel and a half at 1.5x
        assert!(scroll_repaint(&canvas, &old, &scroll_layout(1.0, 0.0), false).is_none());
        assert!(scroll_repaint(&canvas, &old, &scroll_layout(6.0, 12.0), false).is_none());
    }

    #[test]
    fn native_checks_respond_to_hover_press_and_disabled_states() {
        let doc = Document::parse_markup(
           "<div><input id=a type=checkbox checked><input id=b type=radio checked disabled><input id=c type=checkbox disabled></div>"
        ).unwrap();
        let sheet = Stylesheet::parse(
           "body{margin:0}div{display:flex;background:white} input{width:32px;height:32px;margin:0}"
        ).unwrap();
        let a = doc.find_element_by_id("a").unwrap();
        for (hovered, active, fill) in [
            (None, None, [0, 117, 255]),
            (Some(a), None, [0, 92, 200]),
            (Some(a), Some(a), [55, 147, 255]),
            (None, None, [0, 117, 255]),
        ] {
            let state = crate::css::StyleState {
                hovered,
                active,
                ..Default::default()
            };
            let tree = crate::layout::layout_with_state(
                &doc,
                &sheet,
                Size {
                    width: 100.0,
                    height: 40.0,
                },
                &state,
            );
            let image = paint(&tree);
            let pixel = |x: usize| {
                let at = (16 * image.width() as usize + x) * 4;
                &image.rgba_pixels()[at..at + 3]
            };
            assert_eq!(pixel(2), &fill);
            for (x, level) in [(48, 209u8), (80, 248)] {
                assert!(
                    pixel(x).iter().all(|v| v.abs_diff(level) <= 2),
                    "{:?}",
                    pixel(x)
                );
            }
        }
    }

    #[test]
    fn native_marks_stay_visible_across_light_and_dark_accents() {
        let gray = |n| [n; 3];
        let white = gray(255);
        let dark = gray(59);
        for (scheme, accent, fill, ink) in [
            ("light", "white", white, dark),
            ("light", "#ff0", [255, 255, 0], dark),
            ("light", "#f00", [255, 0, 0], white),
            ("light", "#949494", gray(148), white),
            ("light", "#959595", gray(149), dark),
            ("light", "auto", [0, 117, 255], white),
            ("dark", "auto", [153, 200, 255], dark),
            ("dark", "#00f", [0, 0, 255], white),
            ("dark", "#949494", gray(148), dark),
            ("dark", "transparent", gray(18), white),
        ] {
            let doc=Document::parse_markup(
              "<div><input type=checkbox checked><input type=radio checked><input id=m type=checkbox checked></div>"
            ).unwrap();
            let sheet=Stylesheet::parse(&format!(
              "body{{margin:0}} div{{display:flex}} input{{width:32px;height:32px;margin:0;color-scheme:{scheme};accent-color:{accent}}}"
            )).unwrap();
            let mut state = crate::css::StyleState::default();
            state
                .indeterminate
                .make_mut()
                .insert(doc.find_element_by_id("m").unwrap());
            let tree = crate::layout::layout_with_state(
                &doc,
                &sheet,
                Size {
                    width: 100.0,
                    height: 40.0,
                },
                &state,
            );
            let image = paint(&tree);
            for (x, color) in [
                (2, fill),
                (16, ink),
                (35, ink),
                (48, fill),
                (66, fill),
                (80, ink),
            ] {
                let at = (16 * image.width() as usize + x) * 4;
                assert_eq!(
                    &image.rgba_pixels()[at..at + 3],
                    &color,
                    "{scheme} {accent} at {x}"
                );
            }
        }
    }

    #[test]
    fn the_canvas_color_is_the_root_background_over_the_used_scheme() {
        let color = |css: &str| {
            let document = Document::parse_markup("<html><body><p>x</p></body></html>")
                .expect("document should parse");
            let stylesheet = Stylesheet::parse(css).expect("stylesheet should parse");
            let size = Size {
                width: 20.0,
                height: 20.0,
            };
            canvas_color(&crate::layout::layout(&document, &stylesheet, size))
        };
        assert_eq!(color(""), [255, 255, 255]);
        assert_eq!(color("html { color-scheme: dark }"), [18, 18, 18]);
        assert_eq!(
            color("html { color-scheme: dark; background: #fff8 }"),
            [144, 144, 144]
        );
        assert_eq!(color("html { background-color: #141414 }"), [20, 20, 20]);
        assert_eq!(
            color("body { background-color: rgba(0, 0, 0, 0.5) }"),
            [127, 127, 127]
        );
    }

    #[test]
    fn only_plain_trailing_labels_draw_outside_the_svg_raster() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/fonts/ceri-test.ttf"
        );
        let face = Rc::new(crate::font::FontFace::parse(std::fs::read(path).unwrap()).unwrap());
        let _fonts = crate::font::use_fonts(Rc::new(crate::font::FontSet::new(face, None)), 1.0);
        let markup = "<svg width='90' height='45'><text y='24'>A</text><rect width='40' height='45' fill='red'/><text x='45' y='24' fill='green'>A<tspan>B</tspan></text></svg>";
        let document = Document::parse_markup(markup).unwrap();
        let stylesheet =
            Stylesheet::parse("html,body{margin:0}svg{display:block}text{font-size:14px}").unwrap();
        let layout = crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 128.0,
                height: 64.0,
            },
        );
        let mut node = &layout.root;
        while node.svg.is_none() {
            node = &node.children[0];
        }
        let scene = node.svg.as_ref().unwrap();
        assert_eq!(scene.label_count(), 2);
        let label = scene.labels(scene.label_count()).next().unwrap();
        assert_eq!(label.origin, (45.0, 24.0));
        assert_eq!(label.size, 14.0);
        for scale in [1.0, 1.5, 2.0] {
            let frame = paint_with_canvases(&layout, &[], scale, false);
            let pixels = frame.rgba_pixels();
            let at =
                ((17.0 * scale) as usize * frame.width() as usize + (5.0 * scale) as usize) * 4;
            assert_eq!(pixels[at..at + 4], [255, 0, 0, 255]);
            let (rgba, _) = pixels.as_chunks::<4>();
            assert!(rgba.iter().any(|p| p[1] > p[0] && p[1] > p[2]));
        }
    }

    #[test]
    fn svg_rasters_are_found_by_scene_and_key_and_evicted_oldest_first() {
        let document = Document::parse_markup(
            "<svg id='a' viewBox='0 0 10 10'><path d='M0 0h10v10z'/></svg><svg id='b' viewBox='0 0 10 10'><path d='M0 0h5v5z'/></svg>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse("svg { display: block; width: 10px; height: 10px }")
            .expect("stylesheet should parse");
        let layout = crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 20.0,
                height: 20.0,
            },
        );
        let mut scenes = Vec::new();
        let mut stack = vec![&layout.root];
        while let Some(layout_box) = stack.pop() {
            scenes.extend(layout_box.svg.clone());
            stack.extend(layout_box.children.iter().map(|child| &**child));
        }
        assert_eq!(scenes.len(), 2);
        let mut rasters = SvgRasters::default();
        let big = || Rc::new(Image::new(2000, 1400));
        rasters.keep(&scenes[0], [1, 0, 0, 2000, 1400, 0], big());
        assert!(rasters.find(&scenes[0], [1, 0, 0, 2000, 1400, 0]).is_some());
        assert!(rasters.find(&scenes[1], [1, 0, 0, 2000, 1400, 0]).is_none());
        assert!(rasters.find(&scenes[0], [2, 0, 0, 2000, 1400, 0]).is_none());
        // an equal scene built again by a later layout finds the raster too
        let again = Rc::new((*scenes[0]).clone());
        assert!(rasters.find(&again, [1, 0, 0, 2000, 1400, 0]).is_some());
        // so does the same drawing in an element made anew
        let copy =
            Document::parse_markup("<p></p><svg viewBox='0 0 10 10'><path d='M0 0h5v5z'/></svg>")
                .expect("document should parse");
        let copy = crate::layout::layout(
            &copy,
            &stylesheet,
            Size {
                width: 20.0,
                height: 20.0,
            },
        );
        let mut stack = vec![&copy.root];
        let mut anew = None;
        while let Some(layout_box) = stack.pop() {
            anew = layout_box.svg.clone().or(anew);
            stack.extend(layout_box.children.iter().map(|child| &**child));
        }
        let anew = anew.expect("the copy should have a scene");
        assert!(anew != scenes[0]);
        assert!(rasters.find(&anew, [1, 0, 0, 2000, 1400, 0]).is_some());
        rasters.keep(&scenes[1], [1, 0, 0, 2000, 1400, 0], big());
        rasters.find(&scenes[0], [1, 0, 0, 2000, 1400, 0]);
        // a third raster passes the budget, and the one used longest ago goes
        rasters.keep(&scenes[1], [3, 0, 0, 2000, 1400, 0], big());
        assert!(rasters.find(&scenes[0], [1, 0, 0, 2000, 1400, 0]).is_some());
        assert!(rasters.find(&scenes[1], [1, 0, 0, 2000, 1400, 0]).is_none());
        assert!(rasters.find(&scenes[1], [3, 0, 0, 2000, 1400, 0]).is_some());
    }
    #[test]
    fn changes_far_apart_damage_separate_rectangles() {
        let old = damage_layout("", 0.0);
        let new = damage_layout("#dot { background: #4dff4d } #fade { opacity: 0.35 }", 0.0);
        let Damage::Areas(areas) = damage((&old, &[]), (&new, &[]), &[]) else {
            panic!("the changes should damage areas");
        };
        assert_eq!(areas.len(), 2, "{areas:?}");
        let covered: f32 = areas.iter().map(|area| area.width * area.height).sum();
        assert!(covered < 157.0 * 233.0 / 3.0, "{areas:?}");
        // a crowd of changes stays within the region's limit
        let mut region = Region::default();
        for step in 0..40 {
            region.add(Rect {
                x: step as f32 * 50.0,
                y: (step % 7) as f32 * 90.0,
                width: 4.0,
                height: 4.0,
            });
        }
        assert!(region.rects.len() <= Region::LIMIT);
    }

    #[test]
    fn large_reordered_picture_sets_damage_only_changed_nodes() {
        let image = std::sync::Arc::new(Image::new(1, 1));
        let layer = |id| ImageLayer {
            node: NodeId::from_raw(id),
            background: None,
            image: image.clone(),
            captions: None,
        };
        let before: Vec<_> = (0u64..12_000)
            .filter(|id| !id.is_multiple_of(3))
            .map(layer)
            .collect();
        assert!(changed_layers(before.iter(), before.iter(), &[]).is_empty());
        assert!(changed_layers(before.iter(), before.iter().rev(), &[]).is_empty());
        let mut after: Vec<_> = (0u64..12_000)
            .rev()
            .filter(|id| !id.is_multiple_of(2))
            .map(layer)
            .collect();
        after[0].image = std::sync::Arc::new(Image::new(1, 1));
        let expected = (0u64..12_000)
            .filter(|&id| id == 11_999 || id.is_multiple_of(3) != id.is_multiple_of(2))
            .map(NodeId::from_raw)
            .collect::<HashSet<_>>();
        assert_eq!(changed_layers(before.iter(), after.iter(), &[]), expected);
    }

    #[test]
    fn the_first_layer_for_a_node_supplies_both_image_and_caption() {
        let node = NodeId::from_raw(1);
        let first = ImageLayer {
            node,
            background: None,
            image: std::sync::Arc::new(Image::new(2, 2)),
            captions: None,
        };
        let second = ImageLayer {
            image: std::sync::Arc::new(Image::new(2, 2)),
            captions: Some(vec!["line".to_string()].into()),
            ..first.clone()
        };
        let mut after = ImageLayer {
            captions: second.captions.clone(),
            ..first.clone()
        };
        let before = [first, second];
        let changes = |layer: &ImageLayer, planes: &[Plane]| {
            changed_layers(before.iter(), std::iter::once(layer), planes)
        };
        assert!(changes(&after, &[]).contains(&node));
        assert!(changes(&before[0], &[]).is_empty());
        assert!(changed_layers(before.iter(), before.iter().rev(), &[]).contains(&node));
        after.captions = None;
        after.image = std::sync::Arc::new(Image::new(2, 2));
        let shown = [Plane {
            node,
            size: (2, 2),
            bounds: [0, 0, 2, 2],
            origin: (0.0, 0.0),
            scale: (1.0, 1.0),
        }];
        assert!(changes(&after, &[]).contains(&node));
        assert!(changes(&after, &shown).is_empty());
        after.captions = Some(vec!["new line".to_string()].into());
        assert!(changes(&after, &shown).contains(&node));
        after.captions = None;
        after.background = crate::image::intern_image_source("test.png");
        let background = ImageLayer {
            background: after.background,
            ..before[0].clone()
        };
        let old = [&before[0], &background];
        let new = [&before[0], &after];
        assert!(changed_layers(old.into_iter(), new.into_iter(), &shown).contains(&node));
    }

    // canvases that trade places in the layer list, one drawn anew and one gone, repaint
    // their own boxes only
    #[test]
    fn layers_that_reorder_come_or_go_repaint_only_their_boxes() {
        let document = Document::parse_markup(
            "<html><body><canvas id='a' width='10' height='10'></canvas><p>between</p><canvas id='b' width='10' height='10'></canvas><canvas id='c' width='10' height='10'></canvas></body></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(
            "html, body { margin: 0; background: #123 } canvas { display: block; margin: 4px }",
        )
        .expect("stylesheet should parse");
        let mut layout = crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 80.0,
                height: 120.0,
            },
        );
        let filled = |red: u8| {
            let mut image = Image::new(10, 10);
            image.pixels.fill(Color {
                red,
                green: 40,
                blue: 90,
                alpha: 255,
            });
            std::sync::Arc::new(image)
        };
        let layer = |id: &str, image: &std::sync::Arc<Image>| ImageLayer {
            node: document.find_element_by_id(id).expect("canvas"),
            image: image.clone(),
            background: None,
            captions: None,
        };
        let (red, blue, green) = (filled(220), filled(30), filled(120));
        let before = [layer("a", &red), layer("b", &blue), layer("c", &green)];
        layout.images.push(layer("a", &green));
        let after = [layer("b", &blue)];
        let Damage::Areas(areas) = damage((&layout, &before), (&layout, &after), &[]) else {
            panic!("a reordered layer list should damage areas");
        };
        let mut canvas = paint_with_canvases(&layout, &before, 1.0, false);
        for &area in &areas {
            repaint(&mut canvas, &layout, &after, area);
        }
        let whole = paint_with_canvases(&layout, &after, 1.0, false);
        assert!(canvas.rgba_pixels() == whole.rgba_pixels());
        let b = document.find_element_by_id("b").expect("canvas");
        let mut unmoved = Region::default();
        assert!(node_area(&layout.root, Around::NOTHING, &[b], &mut unmoved));
        let apart = |a: &Rect, b: &Rect| {
            a.x + a.width <= b.x
                || b.x + b.width <= a.x
                || a.y + a.height <= b.y
                || b.y + b.height <= a.y
        };
        assert!(
            areas
                .iter()
                .all(|area| unmoved.rects.iter().all(|kept| apart(area, kept))),
            "the canvas whose picture held is left alone"
        );
    }

    // a rotated box reaches where its corners land, so the boxes around it can be culled
    #[test]
    fn a_rotated_box_has_ink_where_its_corners_land() {
        let document = Document::parse_markup(
            "<html><body><div id='row'><div id='knob'></div></div></body></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            "html, body { margin: 0 } #row { padding: 20px; width: 100px }",
            "#knob { width: 20px; height: 20px; background: #000; transform: rotate(45deg) }",
        ))
        .expect("stylesheet should parse");
        let layout = crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 100.0,
            },
        );
        let row_node = document.find_element_by_id("row").expect("row");
        fn find(layout: &LayoutBox, node: crate::dom::NodeId) -> Option<&LayoutBox> {
            (layout.node == node)
                .then_some(layout)
                .or_else(|| layout.children.iter().find_map(|child| find(child, node)))
        }
        let row = find(&layout.root, row_node).expect("row box");
        let knob = &row.children[0];
        let placed = ink(knob, Around::NOTHING).expect("a rotated box has ink");
        // the diagonal of a 20px square, centered where the square was
        let diagonal = 20.0 * std::f32::consts::SQRT_2;
        assert!((placed.width - diagonal).abs() < 0.5, "{placed:?}");
        assert!(
            (placed.x - (30.0 - diagonal / 2.0)).abs() < 0.5,
            "{placed:?}"
        );
        assert!(
            ink(row, Around::NOTHING).is_some(),
            "the box around it has ink too"
        );
    }

    // cells changed down a table repaint as cells, not as the block around them
    #[test]
    fn a_dozen_changes_apart_stay_apart() {
        let mut region = Region::default();
        for row in 0..12 {
            region.add(Rect {
                x: (row % 3) as f32 * 300.0,
                y: row as f32 * 40.0,
                width: 60.0,
                height: 14.0,
            });
        }
        assert_eq!(region.rects.len(), 12);
        let covered: f32 = region
            .rects
            .iter()
            .map(|rect| rect.width * rect.height)
            .sum();
        assert_eq!(covered, 12.0 * 60.0 * 14.0);
    }

    // a repaint over a large gradient backdrop copies it from the backdrop painted whole, and
    // comes out as painting each layer over the area does
    #[test]
    fn a_repaint_over_a_cached_backdrop_matches_a_whole_frame() {
        let markup = |text: &str| {
            format!(
                "<html><body><div id='app'><p id='cell'>{text}</p><p>beside</p></div></body></html>"
            )
        };
        let stylesheet = Stylesheet::parse(concat!(
            "html, body { margin: 0 } #app { width: 600px; height: 500px; padding: 40px;",
            " background: radial-gradient(130% 60% at 50% -12%, #ffffff0b, #0000 60%),",
            " radial-gradient(100% 120% at 50% 120%, #00000073, #0000 55%),",
            " linear-gradient(179deg, #181818 0%, #101010 45%, #080808 100%) }",
            " p { color: #eee; margin: 0 0 8px; font: 14px sans-serif }",
        ))
        .expect("stylesheet should parse");
        let lay_out = |text: &str| {
            let document = Document::parse_markup(&markup(text)).expect("document should parse");
            crate::layout::layout(
                &document,
                &stylesheet,
                Size {
                    width: 680.0,
                    height: 580.0,
                },
            )
        };
        for scale in [1.0, 1.5] {
            forget_backdrop();
            let (old, new) = (lay_out("12.4 KB"), lay_out("980 KB"));
            let Damage::Areas(areas) = damage((&old, &[]), (&new, &[]), &[]) else {
                panic!("a changed cell should damage an area");
            };
            let mut canvas = paint_with_canvases(&old, &[], scale, false);
            for &area in &areas {
                repaint(&mut canvas, &new, &[], area);
            }
            assert!(
                BACKDROP.with(|backdrop| backdrop
                    .borrow()
                    .as_ref()
                    .is_some_and(|kept| kept.pixels.is_some())),
                "the repaint should have kept the backdrop"
            );
            let whole = paint_with_canvases(&new, &[], scale, false);
            assert!(canvas.rgba_pixels() == whole.rgba_pixels(), "at {scale}x");
        }
    }

    #[test]
    fn local_background_tracks_content_outside_the_visible_scrollport() {
        let doc =
            Document::parse_markup("<html><body><main><div></div></main></body></html>").unwrap();
        let size = Size {
            width: 200.0,
            height: 120.0,
        };
        for overflow in ["auto", "hidden"] {
            let frame = |height| {
                let sheet = Stylesheet::parse(&format!(
                    "body{{margin:0}} main{{overflow:{overflow};width:120px;height:80px;
                       background-image:linear-gradient(red,blue);background-attachment:local}}
                     div{{height:{height}px}}"
                ))
                .unwrap();
                crate::layout::layout(&doc, &sheet, size)
            };
            let (old, new) = (frame(128), frame(256));
            let mut canvas = paint_with_canvases(&old, &[], 1.0, false);
            let fresh = paint_with_canvases(&new, &[], 1.0, false);
            let probe = (40 * canvas.width() as usize + 20) * 4;
            assert_ne!(canvas.rgba_pixels()[probe], fresh.rgba_pixels()[probe]);
            let damage = damage((&old, &[]), (&new, &[]), &[]);
            let Damage::Areas(areas) = damage else {
                panic!("{overflow}: {damage:?}")
            };
            repaint_areas(&mut canvas, &new, &[], &areas);
            assert!(
                canvas.rgba_pixels() == fresh.rgba_pixels(),
                "{overflow}: {areas:?}"
            );
        }
    }

    #[test]
    fn changing_a_caption_moves_the_table_border() {
        let doc = Document::parse_markup(
            "<html><body><aside></aside><main><div></div></main></body></html>",
        )
        .unwrap();
        let size = Size {
            width: 200.0,
            height: 220.0,
        };
        let frame = |height| {
            let sheet = Stylesheet::parse(&format!(
                "body{{display:table;margin:0;border-top:6px solid red}}
                 aside{{display:table-caption;height:{height}px}}
                 main{{display:table-row}} div{{display:table-cell;width:100px;height:100px}}"
            ))
            .unwrap();
            crate::layout::layout(&doc, &sheet, size)
        };
        let (old, new) = (frame(20), frame(50));
        let mut canvas = paint_with_canvases(&old, &[], 1.0, false);
        let fresh = paint_with_canvases(&new, &[], 1.0, false);
        let probe = (22 * canvas.width() as usize + 20) * 4;
        assert_ne!(
            canvas.rgba_pixels()[probe + 1],
            fresh.rgba_pixels()[probe + 1]
        );
        let damage = damage((&old, &[]), (&new, &[]), &[]);
        match damage {
            Damage::Everything => return,
            Damage::Areas(areas) => repaint_areas(&mut canvas, &new, &[], &areas),
            Damage::Nothing => (),
        }
        assert!(canvas.rgba_pixels() == fresh.rgba_pixels());
    }

    #[test]
    fn resizing_a_panel_only_repaints_its_area_as_the_body_grows() {
        let doc = Document::parse_markup(
            "<html><body><main><p>one</p><p>two</p></main><footer>after</footer></body></html>",
        )
        .unwrap();
        let size = Size {
            width: 340.0,
            height: 260.0,
        };
        for extra in [
            "",
            "body{background:#edf}",
            "html{background:#ffe}body{background:#dfd9}",
        ] {
            let frame = |height| {
                let sheet = Stylesheet::parse(&format!(
                    "body{{margin:0}} main{{overflow:auto;width:180px;height:{height}px;background:#fea}}
                     p{{height:96px}}footer{{border:1px solid red}} {extra}"
                )).unwrap();
                crate::layout::layout(&doc, &sheet, size)
            };
            let (a, b) = (frame(116), frame(128));
            for (old, new) in [(&a, &b), (&b, &a)] {
                let Damage::Areas(areas) = damage((old, &[]), (new, &[]), &[]) else {
                    panic!("expected a partial repaint for {extra}");
                };
                assert!(
                    areas.iter().all(|rect| rect.bottom() < size.height),
                    "{areas:?}"
                );
                for scale in [1.0, 1.5, 2.0] {
                    let mut canvas = paint_with_canvases(old, &[], scale, false);
                    repaint_areas(&mut canvas, new, &[], &areas);
                    let fresh = paint_with_canvases(new, &[], scale, false);
                    assert!(
                        canvas.rgba_pixels() == fresh.rgba_pixels(),
                        "{extra} at {scale}x"
                    );
                }
            }
        }
    }

    #[test]
    fn damage_falls_back_to_the_whole_frame_where_it_cannot_bound_a_change() {
        let base = damage_layout("", 0.0);
        assert_eq!(
            damage((&base, &[]), (&damage_layout("", 0.0), &[]), &[]),
            Damage::Nothing
        );
        assert_eq!(
            damage(
                (&base, &[]),
                (&damage_layout("body { background: #000 }", 0.0), &[]),
                &[]
            ),
            Damage::Everything
        );
    }

    // a box that filters or blends with what is beneath it paints again whole when a change
    // comes near it, and leaves a change elsewhere to its own area
    #[test]
    fn a_change_near_a_box_that_reads_its_backdrop_matches_a_whole_frame() {
        let document = Document::parse_markup(concat!(
            "<html><body><div id='dot'></div><div id='glass'></div><div id='tint'></div>",
            "<div id='clip'><div id='pane'></div></div></body></html>",
        ))
        .expect("document should parse");
        let lay_out = |(x, y): (u32, u32)| {
            let stylesheet = Stylesheet::parse(&format!(
                "html, body {{ margin: 0; background: linear-gradient(90deg, #fff, #08f) }}
                 div {{ position: absolute }}
                 #dot {{ left: {x}px; top: {y}px; width: 14px; height: 9px; background: #e10 }}
                 #glass {{ left: 0; top: 0; width: 300px; height: 40px; background: #fff8;
                    backdrop-filter: blur(6px) }}
                 #tint {{ left: 200px; top: 30px; width: 50px; height: 60px; background: #fc0;
                    mix-blend-mode: multiply }}
                 #clip {{ left: 20px; top: 120px; width: 90px; height: 30px; overflow: hidden }}
                 #pane {{ left: 10px; top: 10px; width: 70px; height: 60px; border-radius: 12px;
                    backdrop-filter: blur(4px) invert(1) }}"
            ))
            .expect("stylesheet should parse");
            let size = Size {
                width: 300.0,
                height: 200.0,
            };
            crate::layout::layout(&document, &stylesheet, size)
        };
        let far = damage((&lay_out((130, 70)), &[]), (&lay_out((140, 70)), &[]), &[]);
        let Damage::Areas(far) = far else {
            panic!("a change away from the readers has an area of its own, got {far:?}");
        };
        assert!(
            far.iter()
                .all(|area| area.width < 40.0 && area.height < 20.0)
        );
        let mut seed = 7_u32;
        let mut random = |limit: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % limit
        };
        for scale in [1.0, 1.5] {
            let mut old = lay_out((0, 0));
            let mut front = paint_with_canvases(&old, &[], scale, false);
            let mut spare = front.clone();
            let mut behind = Vec::new();
            for step in 0..60 {
                let at = (random(300), random(200));
                let new = lay_out(at);
                let areas = match damage((&old, &[]), (&new, &[]), &[]) {
                    Damage::Areas(areas) => areas,
                    Damage::Nothing => continue,
                    Damage::Everything => panic!("the change to {at:?} should have an area"),
                };
                repaint_behind(&mut spare, &new, &[], (&behind, &areas), front.revision.id);
                std::mem::swap(&mut front, &mut spare);
                let whole = paint_with_canvases(&new, &[], scale, false);
                assert!(
                    front.rgba_pixels() == whole.rgba_pixels(),
                    "step {step} to {at:?} at {scale}x"
                );
                behind = areas;
                old = new;
            }
        }
    }

    // the rows blended at once hold what blending each pixel by itself gives
    #[test]
    fn a_scaled_picture_blends_its_rows_as_it_would_each_pixel() {
        let picture = |clear: Option<(u32, u32)>| {
            let mut image = Image::new(37, 23);
            for (index, pixel) in image.pixels.iter_mut().enumerate() {
                let index = index as u32;
                *pixel = Color::opaque((index * 7) as u8, (index * 31) as u8, (index * 101) as u8);
            }
            if let Some((x, y)) = clear {
                image.pixels[(y * 37 + x) as usize].alpha = 90;
            }
            image
        };
        for (clear, rounded) in [(None, 0.0), (None, 9.0), (Some((12, 8)), 9.0)] {
            for (width, height) in [(80.0, 61.0), (30.0, 15.0), (37.0, 23.0), (55.5, 23.0)] {
                let image = picture(clear);
                let placement = Rect {
                    x: 3.25,
                    y: 2.5,
                    width,
                    height,
                };
                let area = Shape::from_rect(placement, [(rounded, rounded); 4]);
                let mut canvas = Canvas::new(90, 70, Color::WHITE);
                let mut expected = canvas.clone();
                paint_image(
                    &mut canvas,
                    ImageDraw {
                        image: &image,
                        placement,
                        area,
                        clip: None,
                        opacity: 1.0,
                        repeat: (false, false),
                        video: Some(crate::dom::NodeId::from_raw(1)),
                        nearest: false,
                    },
                );
                let step = (37.0 / width, 23.0 / height);
                let shape = expected.device_shape(area);
                let plain = shape.is_square();
                for y in 2..(2.5 + height).ceil() as u32 {
                    let row = Tap::at((y as f32 + 0.5 - 2.5) * step.1 - 0.5, 23, false);
                    for x in 3..(3.25 + width).ceil() as u32 {
                        let column = Tap::at((x as f32 + 0.5 - 3.25) * step.0 - 0.5, 37, false);
                        let color = blend_taps(&image, column, row);
                        let shape = (!plain).then_some(&shape);
                        let at = ((y * expected.width + x) * 4) as usize;
                        let mut pixel = *expected.pixels[at..].first_chunk().expect("a pixel");
                        put_image_pixel(
                            &expected,
                            &mut pixel,
                            (x, y),
                            color,
                            (plain, 1.0, shape),
                            false,
                        );
                        expected.pixels[at..at + 4].copy_from_slice(&pixel);
                    }
                }
                assert!(
                    canvas.rgba_pixels() == expected.rgba_pixels(),
                    "{width} by {height}, corners {rounded}, clear {clear:?}"
                );
            }
        }
    }

    #[test]
    fn a_text_shadow_cast_into_view_paints_from_a_box_outside_it() {
        let document = Document::parse_markup("<html><body><div><p>shadow</p></div></body></html>")
            .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            "html, body { margin: 0; background: #ffffff }",
            "div { height: 40px; overflow: hidden } p { margin: -80px 0 0; font: 16px sans-serif }",
            "p { color: #fff; text-shadow: 0 90px 0 #f00 }",
        ))
        .expect("stylesheet should parse");
        let canvas = paint(&crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 60.0,
                height: 40.0,
            },
        ));
        assert!(
            canvas
                .rgba_pixels()
                .chunks(4)
                .any(|pixel| pixel[0] > 200 && pixel[1] < 100),
            "the shadow should show in the viewport"
        );
    }

    #[test]
    fn an_underline_under_the_text_hangs_from_the_descent() {
        let mut l4 = crate::css::TextDecorationL4Data::default();
        // edge's auto lines at 20 and 22px: two pixels thick, one and two below the baseline
        assert_eq!(resolve_underline_y(30.0, 20.0, 5.0, &l4), 31.0);
        assert_eq!(resolve_underline_y(30.0, 22.0, 5.0, &l4), 32.0);
        assert_eq!(
            [15.0, 20.0, 29.0, 48.0].map(auto_decoration_thickness),
            [1.0, 2.0, 2.0, 4.0]
        );
        l4.underline_under = true;
        assert_eq!(resolve_underline_y(30.0, 20.0, 5.0, &l4), 35.0);
        l4.underline_offset = crate::css::UnderlineOffset::Length(crate::css::Length::px(4.0));
        assert_eq!(resolve_underline_y(30.0, 20.0, 5.0, &l4), 39.0);
        assert_eq!(
            crate::css::parse_underline_position("Left Under"),
            Some(true)
        );
        assert_eq!(
            crate::css::parse_underline_position("from-font"),
            Some(false)
        );
        assert_eq!(crate::css::parse_underline_position("under under"), None);
    }

    #[test]
    fn the_layers_of_a_background_blend_with_each_other() {
        let render = |css: &str| {
            let document = Document::parse_markup("<div></div>").expect("document should parse");
            let sheet = format!(
                "html, body {{ margin: 0; background: #ffffff }} div {{ height: 20px; {css} }}"
            );
            let stylesheet = Stylesheet::parse(&sheet).expect("stylesheet should parse");
            let size = Size {
                width: 20.0,
                height: 20.0,
            };
            let canvas = paint(&crate::layout::layout(&document, &stylesheet, size));
            let start = (10 * canvas.width as usize + 10) * 4;
            canvas.rgba_pixels()[start..start + 3].to_vec()
        };
        let layers = "background: linear-gradient(#ff0000, #ff0000), #00ff00";
        assert_eq!(render(layers), [255, 0, 0]);
        assert_eq!(
            render(&format!("{layers}; background-blend-mode: screen")),
            [255, 255, 0]
        );
        assert_eq!(
            render(&format!("{layers}; background-blend-mode: multiply")),
            [0, 0, 0]
        );
    }

    #[test]
    fn a_border_image_takes_the_place_of_the_border() {
        let render = |css: &str| {
            let document = Document::parse_markup("<div></div>").expect("document should parse");
            let sheet = format!(
                "html, body {{ margin: 0; background: #ffffff }}
                 div {{ width: 20px; height: 20px; border: 10px solid #00ff00; {css} }}"
            );
            let stylesheet = Stylesheet::parse(&sheet).expect("stylesheet should parse");
            let size = Size {
                width: 40.0,
                height: 40.0,
            };
            let canvas = paint(&crate::layout::layout(&document, &stylesheet, size));
            move |x: usize, y: usize| {
                let start = (y * canvas.width as usize + x) * 4;
                canvas.rgba_pixels()[start..start + 3].to_vec()
            }
        };
        let (red, blue) = (vec![255, 0, 0], vec![0, 0, 255]);
        let (green, white) = (vec![0, 255, 0], vec![255, 255, 255]);
        let halves = "border-image: linear-gradient(90deg, red 50%, blue 50%) 25%";
        let at = render(halves);
        assert_eq!(
            [at(2, 2), at(37, 37)],
            [red.clone(), blue.clone()],
            "corners"
        );
        assert_eq!([at(15, 2), at(25, 37)], [red.clone(), blue], "sides");
        assert_eq!(at(20, 20), white, "the middle is left out");
        let at = render(&format!("{halves} fill"));
        assert_eq!(at(15, 20), red, "the middle is filled");
        let at = render(&format!("{halves}; border: 10px solid #00ff00"));
        assert_eq!(at(2, 2), green, "a later border takes the image away");
    }

    #[test]
    fn a_row_background_shows_under_its_cells_and_not_in_the_spacing() {
        let document = Document::parse_markup("<table><tr><td></td><td></td></tr></table>")
            .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            "html, body { margin: 0; background: #ffffff }",
            "table { border-spacing: 10px 0; background: #0000ff }",
            "tr { background: #ff0000 } td { width: 20px; height: 10px; padding: 0 }",
        ))
        .expect("stylesheet should parse");
        let canvas = paint(&crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 80.0,
                height: 20.0,
            },
        ));
        let at = |x: usize| {
            let pixels = canvas.rgba_pixels();
            let start = (5 * canvas.width as usize + x) * 4;
            [pixels[start], pixels[start + 1], pixels[start + 2]]
        };
        // cells at 10 and 40, with the spacing between them showing the table
        assert_eq!(at(15), [255, 0, 0]);
        assert_eq!(at(35), [0, 0, 255]);
        assert_eq!(at(45), [255, 0, 0]);
    }

    #[test]
    fn a_clip_that_leaves_nothing_hides_the_children() {
        let document = Document::parse_markup(
            "<html><body><div id='outer'><div id='inner'><p>hidden</p></div></div></body></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            "html, body { margin: 0; background: #ffffff }",
            "#outer { width: 40px; height: 20px; overflow: hidden }",
            "#inner { margin-top: 30px; height: 10px; overflow: hidden }",
            "p { position: relative; top: -30px; margin: 0; height: 20px; background: #ff0000 }",
        ))
        .expect("stylesheet should parse");
        let canvas = paint(&crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 40.0,
                height: 40.0,
            },
        ));
        assert!(
            canvas
                .rgba_pixels()
                .chunks(4)
                .all(|pixel| pixel[..3] == [255, 255, 255]),
            "nothing of the paragraph should show outside its clips"
        );
    }

    #[test]
    fn rect_edges_snap_to_whole_device_pixels() {
        assert_eq!(snap_span(538.7, 1.0, 1000), (539, 540));
        assert_eq!(snap_span(10.2, 0.3, 1000), (10, 11));
        assert_eq!(snap_span(0.5, 10.0, 1000).1, snap_span(10.5, 5.0, 1000).0);
        assert_eq!(snap_span(-4.0, 10.0, 3), (0, 3));
    }

    // node ids for hand-built layout trees, taken from one fixed document shape
    fn node(path: &[usize]) -> NodeId {
        crate::dom::Document::parse_markup("<i></i><i><i></i></i>")
            .expect("fixture parses")
            .node_at(path)
    }
    use crate::css::Stylesheet;
    use crate::dom::{Document, NodeId};
    use crate::layout::{LayoutBox, LayoutDocument, Rect, Size};

    #[test]
    fn prose_selection_highlight_covers_the_selected_glyph_span() {
        let document = LayoutDocument {
            environment: crate::css::layout_environment(),
            canvas_base: Color::WHITE,
            viewport: Size {
                width: 64.0,
                height: 24.0,
            },
            root: LayoutBox {
                node: node(&[]),
                tag: "#document".to_string(),
                rect: Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 64.0,
                    height: 24.0,
                },
                background: Color::opaque(245, 248, 250),
                backgrounds: Vec::new(),
                masks: Box::default(),
                background_clip_text: false,
                object_fit: crate::css::ObjectFit::Fill,
                zoom: 1.0,
                pixelated: false,
                replaced: None,
                top_layer: false,
                transform: None,
                backface_hidden: false,
                text_layer: TextLayer::Inherited,
                preserve_3d: false,
                clip_path: None,
                radii: SQUARE_CORNERS,
                opacity: 1.0,
                mix_blend_mode: BlendMode::Normal,
                view_transition_name: None,
                view_transition_snapshot: None,
                shadows: Vec::new(),
                filters: Default::default(),
                border: BoxBorder::NONE,
                outline: None,
                text: vec![TextRun {
                    text: "ABCDEF".to_string(),
                    x: 4.0,
                    y: 2.0,
                    width: 36.0,
                    font_size: 12.0,
                    letter_spacing: 0.0,
                    font_stack: crate::font::FontStack::default(),
                    color: Color::BLACK,
                    font: crate::font::FontStyle::NORMAL,
                    node: Some(node(&[1, 0])),
                    node_offset: 0,
                    source_len: 6,
                    rtl: false,
                    writing_mode: crate::css::WritingMode::HorizontalTb,
                    text_orientation: crate::css::TextOrientation::Mixed,
                    decoration: Default::default(),
                    line_advance: 0.0,
                    relative_y: 0.0,
                }],
                control_value: None,
                control_selection: None,
                control_focused: false,
                resize: crate::css::Resize::None,
                control_insets: None,
                children: Vec::new(),
                position: crate::css::Position::Static,
                visual_offset: (0.0, 0.0),
                z_index: 0,
                creates_stacking_context: true,
                placement: None,
                font_size: 16.0,
                overflow: Overflow::Visible,
                overflow_axes: [Overflow::Visible; 2],
                visible: true,
                pointer_events: true,
                selectable: true,
                keeps_breaks: false,
                cursor: crate::css::Cursor::Auto,
                floated: false,
                inline: false,
                control: None,
                selection: None,
                selection_color: None,
                scroll_content: Size {
                    width: 64.0,
                    height: 24.0,
                },
                scroll_offset: (0.0, 0.0),
                overscroll_behavior: [crate::css::OverscrollBehavior::Auto; 2],
                scroll_snap: None,
                anchor_style: None,
                svg: None,
                scrollbar: Default::default(),
                stable_gutter: crate::css::ScrollbarGutter::Auto,
                from_right: false,
                flow_meta: crate::layout::BoxFlowMeta::None,
                margin: Default::default(),
                child_shift: (0.0, 0.0),
                has_child_shift: false,
                has_sticky: false,
                has_stacking_descendant: false,
                has_backdrop_filter: false,
                has_blend_descendant: false,
                has_blend_subtree: false,
                has_auto_visibility: false,
                has_anchor_data: false,
                has_motion_path: false,
                anchoring: crate::layout::Anchoring::default(),
                cached_extent: Default::default(),
                grid_tracks: None,
            },
            images: Vec::new(),
            prose_selections: vec![crate::layout::ProseSpan {
                node: node(&[1, 0]),
                start: 1,
                end: 2,
                continued: false,
                highlight: None,
                caret: None,
            }],
            fonts: None,
            followed_scrollers: Vec::new(),
            scroll_paths: Default::default(),
            unscrollable: Default::default(),
            marker_sources: Vec::new(),
            topmost_modal: None,
        };

        let canvas = paint(&document);
        let pixels = canvas.rgba_pixels();
        let stride = canvas.width() as usize;
        let page_background = [245, 248, 250];
        let cell = text_advance(12.0);
        let glyph_x = (4.0 + cell) as usize;
        for row in 0..7 {
            for column in 0..5 {
                let x = glyph_x + column as usize;
                let y = 2 + row as usize;
                let index = (y * stride + x) * 4;
                assert_ne!(
                    pixels[index..index + 3],
                    page_background,
                    "pixel ({x},{y}) inside the selected glyph should sit on the highlight"
                );
            }
        }
    }

    #[test]
    fn a_text_decoration_shorthand_takes_back_a_weaker_rule_s_line_but_not_an_ancestor_s() {
        let pixels = |markup: &str, css: &str| {
            let document = Document::parse_markup(markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&format!(
                "html, body {{ margin: 0; background: #ffffff; color: #000000; font: 20px sans-serif }} {css}"
            ))
            .expect("stylesheet should parse");
            paint(&crate::layout::layout(
                &document,
                &stylesheet,
                Size {
                    width: 80.0,
                    height: 30.0,
                },
            ))
            .rgba_pixels()
            .to_vec()
        };
        let link = "<html><body><p style='margin:0'><a class='z'>link</a></p></body></html>";
        let plain = pixels(link, "a { text-decoration: none }");
        assert_eq!(
            pixels(
                link,
                "a { text-decoration-line: underline } p .z { text-decoration: none }"
            ),
            plain
        );
        let underlined = pixels(link, "a { text-decoration: underline }");
        assert_ne!(underlined, plain);
        assert_eq!(
            pixels(
                link,
                "p { text-decoration: underline } a { text-decoration-line: overline } p .z { text-decoration: none }"
            ),
            underlined,
            "the paragraph's underline still runs through the link"
        );
    }

    // where a style paints something red or blue, by row, in a canvas of 200 by 100
    fn spans(markup: &str, style: &str) -> Vec<(u32, [u8; 3], u32, u32)> {
        let document = Document::parse_markup(markup).expect("document should parse");
        let base = "html, body, p { margin: 0; background: #ffffff; color: #ffffff }";
        let stylesheet = Stylesheet::parse(&format!("{base} {style}")).expect("css should parse");
        let canvas = paint(&crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 100.0,
            },
        ));
        let mut spans: Vec<(u32, [u8; 3], u32, u32)> = Vec::new();
        for y in 0..100 {
            for x in 0..200 {
                let index = (y * canvas.width() + x) as usize * 4;
                let color = <[u8; 3]>::try_from(&canvas.rgba_pixels()[index..index + 3]).unwrap();
                if color == [255; 3] {
                    continue;
                }
                match spans.last_mut() {
                    Some(last) if (last.0, last.1, last.3) == (y, color, x) => last.3 += 1,
                    _ => spans.push((y, color, x, x + 1)),
                }
            }
        }
        spans
    }

    #[test]
    fn an_inline_box_on_two_lines_shows_its_background_image_and_sides_once() {
        let (red, blue) = ([255, 0, 0], [0, 0, 255]);
        let drawn = |style: &str| {
            let markup = "<html><body><p dir='ltr'><a><b></b> <b></b></a></p></body></html>";
            let style = format!(
                "p {{ width: 50px; font-size: 10px; line-height: 20px }} \
                 b {{ display: inline-block; width: 40px; height: 2px }} a {{ {style} }}"
            );
            let mut lines: Vec<Vec<([u8; 3], u32, u32)>> = vec![Vec::new(); 2];
            for (y, color, from, to) in spans(markup, &style) {
                let line = &mut lines[(y / 20) as usize];
                if !line.contains(&(color, from, to)) {
                    line.push((color, from, to));
                }
            }
            lines
        };
        let bar = "linear-gradient(#ff0000, #ff0000) no-repeat";
        assert_eq!(
            drawn(&format!("background: {bar} right / 6px 100%")),
            [vec![], vec![(red, 34, 40)]]
        );
        assert_eq!(
            drawn(&format!("background: {bar} left / 6px 100%")),
            [vec![(red, 0, 6)], vec![]]
        );
        // the middle of both lines set side by side
        assert_eq!(
            drawn(&format!("background: {bar} center / 6px 100%")),
            [vec![(red, 37, 40)], vec![(red, 0, 3)]]
        );
        assert_eq!(
            drawn(&format!(
                "background: {bar} right / 6px 100%; box-decoration-break: clone"
            )),
            [vec![(red, 34, 40)], vec![(red, 34, 40)]]
        );
        assert_eq!(
            drawn("box-shadow: inset 3px 0 #0000ff"),
            [vec![(blue, 0, 3)], vec![]]
        );
        assert_eq!(
            drawn("box-shadow: inset 0 -1px #0000ff"),
            [vec![(blue, 0, 40)], vec![(blue, 0, 40)]]
        );
    }

    #[test]
    fn an_underline_is_cut_only_where_a_letter_crosses_it() {
        let font = crate::font::tests::space_kerning_font();
        let face = Rc::new(crate::font::FontFace::parse(font).expect("the font should parse"));
        let fonts = Rc::new(crate::font::FontSet::new(face, None));
        let _fonts = crate::font::use_fonts(fonts, 1.0);
        // two squares that stand on the baseline, 5px wide with 1px beside them
        let widths = |style: &str| {
            let markup = "<html><body><p>A<u>A</u></p></body></html>";
            let style = format!(
                "p {{ font-size: 10px }} u {{ text-decoration: underline #ff0000; {style} }}"
            );
            (spans(markup, &style).into_iter())
                .map(|(_, _, from, to)| to - from)
                .collect::<Vec<_>>()
        };
        assert_eq!(widths("text-underline-offset: 0px"), [6]);
        assert_eq!(widths("text-underline-offset: 1px"), [6]);
        assert!(widths("text-underline-offset: -1px").is_empty());
        assert_eq!(
            widths("text-underline-offset: -1px; text-decoration-skip-ink: none"),
            [6]
        );
    }

    #[test]
    fn rem_sized_backgrounds_paint_against_the_root_font_the_layout_used() {
        let document =
            Document::parse_markup("<html><body><div></div></body></html>").expect("document");
        let stylesheet = Stylesheet::parse(concat!(
            "html { font-size: 10px } html, body { margin: 0; background: #ffffff }",
            "div { width: 40px; height: 40px;",
            " background: linear-gradient(#ff0000, #ff0000) no-repeat 0 0 / 2rem 2rem }",
        ))
        .expect("stylesheet should parse");
        let canvas = paint(&crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 40.0,
                height: 40.0,
            },
        ));
        let pixel = |x: usize, y: usize| {
            let index = (y * canvas.width() as usize + x) * 4;
            <[u8; 3]>::try_from(&canvas.rgba_pixels()[index..index + 3]).expect("a pixel")
        };
        assert_eq!(
            [pixel(19, 19), pixel(25, 25)],
            [[255, 0, 0], [255, 255, 255]]
        );
    }

    #[test]
    fn background_layers_and_color_keep_to_the_box_each_is_clipped_to() {
        let document = Document::parse_markup(
            "<html><body><div id='a'></div><div id='b'></div><div id='c'></div></body></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            "html, body { margin: 0; background: #ffffff }",
            "div { width: 20px; height: 20px; border: 5px solid transparent }",
            "#a { background: linear-gradient(#0000ff, #0000ff) padding-box, linear-gradient(#ff0000, #ff0000) border-box }",
            "#b { background: #00ff00 padding-box }",
            "#c { background-image: linear-gradient(#0000ff, #0000ff); background-clip: padding-box;",
            " background-origin: border-box; background-size: 10px 10px; background-repeat: no-repeat }",
        ))
        .expect("stylesheet should parse");
        let canvas = paint(&crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 30.0,
                height: 90.0,
            },
        ));
        let pixel = |x: usize, y: usize| {
            let index = (y * canvas.width() as usize + x) * 4;
            <[u8; 3]>::try_from(&canvas.rgba_pixels()[index..index + 3]).expect("a pixel")
        };
        assert_eq!(
            [pixel(2, 2), pixel(15, 15)],
            [[255, 0, 0], [0, 0, 255]],
            "the lower layer shows only under the border"
        );
        assert_eq!(
            [pixel(2, 45), pixel(15, 45)],
            [[255, 255, 255], [0, 255, 0]],
            "the color stops at the padding box"
        );
        assert_eq!(
            [pixel(2, 62), pixel(7, 67), pixel(12, 72)],
            [[255, 255, 255], [0, 0, 255], [255, 255, 255]],
            "placed from the border box, clipped to the padding box"
        );
    }

    #[test]
    fn conic_gradients_turn_clockwise_from_their_starting_angle() {
        let document = Document::parse_markup(
            "<html><body><div id='a'></div><div id='b'></div><div id='c'></div></body></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            "html, body { margin: 0; background: #ffffff } div { width: 40px; height: 40px }",
            "#a { background: conic-gradient(#ff0000 0 25%, #0000ff 0 50%, #00ff00 0 75%, #000000 0) }",
            "#b { background: conic-gradient(from 90deg at 0 0, #ff0000 0deg 90deg, #0000ff 90deg) }",
            "#c { background: repeating-conic-gradient(#000000 0 90deg, #ffffff 0 180deg) }",
        ))
        .expect("stylesheet should parse");
        let canvas = paint(&crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 40.0,
                height: 120.0,
            },
        ));
        let pixel = |x: usize, y: usize| {
            let index = (y * canvas.width() as usize + x) * 4;
            <[u8; 3]>::try_from(&canvas.rgba_pixels()[index..index + 3]).expect("a pixel")
        };
        assert_eq!(
            [pixel(30, 10), pixel(30, 30), pixel(10, 30), pixel(10, 10)],
            [[255, 0, 0], [0, 0, 255], [0, 255, 0], [0, 0, 0]],
            "the quarters run clockwise from up"
        );
        assert_eq!(
            pixel(20, 50),
            [255, 0, 0],
            "turned to start at east, the box below and right of its corner is the first quarter"
        );
        assert_eq!(
            [pixel(30, 90), pixel(30, 110), pixel(10, 110), pixel(10, 90)],
            [[0, 0, 0], [255, 255, 255], [0, 0, 0], [255, 255, 255]],
            "the stripes repeat each half turn"
        );
    }

    // the colors of a page a hundred pixels wide, asked for by the pixel
    fn painted(page: &str) -> impl Fn(usize, usize) -> [u8; 3] + use<> {
        let html = format!("<html><body>{page}</body></html>");
        let document = Document::parse_markup(&html).expect("document should parse");
        let stylesheet = Stylesheet::parse("body { margin: 0; background: #ffffff }")
            .expect("stylesheet should parse");
        let size = Size {
            width: 100.0,
            height: 100.0,
        };
        let canvas = paint(&crate::layout::layout(&document, &stylesheet, size));
        move |x, y| {
            let index = (y * canvas.width() as usize + x) * 4;
            <[u8; 3]>::try_from(&canvas.rgba_pixels()[index..index + 3]).expect("a pixel")
        }
    }

    #[test]
    fn blocks_are_painted_under_floats_and_those_under_lines() {
        let (red, green, blue) = ([255, 0, 0], [0, 255, 0], [0, 0, 255]);
        let square =
            |style: &str| format!("<div style='width: 20px; height: 20px; {style}'></div>");
        let line = square("background: #ff0000; display: inline-block; vertical-align: top");
        let float = square("background: #00ff00; float: left");
        let block = square("background: #0000ff; margin-top: -10px");
        let over = |first: &str, second: &str| painted(&format!("{first}{second}"))(5, 15);
        assert_eq!(over(&line, &block), red);
        assert_eq!(over(&float, &square("background: #0000ff")), green);
        let apart = format!("<div style='overflow: hidden'>{block}</div>");
        assert_eq!(
            over(&format!("<div style='height: 10px'>{line}</div>"), &apart),
            red
        );
        // an item is painted with all it holds, as if it were on a line
        let item = format!(
            "<div style='display: flex; margin-top: -20px'>{}</div>",
            square("background: #0000ff")
        );
        assert_eq!(over(&line, &item), blue);
    }

    #[test]
    fn a_gradient_bends_around_its_midpoint() {
        let style = "height: 100px; background: linear-gradient(90deg, #000000, 20%, #ffffff)";
        let pixel = painted(&format!("<div style='{style}'></div>"));
        let gray = |x: usize| pixel(x, 50)[0];
        assert!((120..=136).contains(&gray(20)), "{}", gray(20));
        assert!(gray(10) > 80 && gray(60) < 220, "{} {}", gray(10), gray(60));
    }

    #[test]
    fn what_is_only_moved_or_scaled_is_as_sharp_as_what_is_not() {
        let drawn = |style: &str| {
            let html = format!("<html><body><p style='{style}'>Ag</p></body></html>");
            let document = Document::parse_markup(&html).expect("document should parse");
            let stylesheet = Stylesheet::parse(
                "html, body { background: #ffffff } body, p { margin: 0 } p { width: 2em; \
                 background: #004488; color: #ffffff; line-height: 1.25; transform-origin: 0 0 }",
            )
            .expect("stylesheet should parse");
            let size = Size {
                width: 90.0,
                height: 60.0,
            };
            paint(&crate::layout::layout(&document, &stylesheet, size))
                .rgba_pixels()
                .to_vec()
        };
        let still = drawn("font-size: 16px");
        assert!(drawn("font-size: 16px; transform: translate(.4px, -.3px)") == still);
        assert!(drawn("font-size: 8px; transform: scale(2)") == still);
    }

    #[test]
    fn gradient_layers_tile_repeat_and_blend_premultiplied() {
        let document = Document::parse_markup(
            "<html><body><div id='a'></div><div id='b'></div><div id='c'></div></body></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            "html, body { margin: 0; background: #ffffff } div { width: 40px; height: 40px }",
            "#a { background: linear-gradient(#ff0000, #ff0000) 10px 0 / 10px 100% no-repeat, linear-gradient(to right, #0000ff, #0000ff) }",
            "#b { background: repeating-linear-gradient(to right, #000000 0 2px, transparent 2px 4px) }",
            "#c { background: radial-gradient(circle closest-side, #ff0000, transparent) }",
        ))
        .expect("stylesheet should parse");
        let canvas = paint(&crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 40.0,
                height: 120.0,
            },
        ));
        let pixel = |x: usize, y: usize| {
            let index = (y * canvas.width() as usize + x) * 4;
            <[u8; 3]>::try_from(&canvas.rgba_pixels()[index..index + 3]).expect("a pixel")
        };
        assert_eq!(pixel(15, 20), [255, 0, 0], "the first layer lies on top");
        assert_eq!(
            pixel(5, 20),
            [0, 0, 255],
            "outside its tile the lower layer shows"
        );
        assert_eq!(pixel(25, 20), [0, 0, 255]);
        assert_eq!(pixel(1, 60), [0, 0, 0]);
        assert_eq!(pixel(3, 60), [255, 255, 255], "a hard stop starts the gap");
        assert_eq!(pixel(33, 60), [0, 0, 0], "the stripes repeat every 4px");
        let center = pixel(20, 100);
        assert!(
            center[0] == 255 && center[1] < 16,
            "the center holds the first stop, got {center:?}"
        );
        let halfway = pixel(30, 100);
        assert!(
            halfway[0] >= 250 && (110..150).contains(&halfway[1]),
            "a fade to transparent keeps its hue, got {halfway:?}"
        );
        assert_eq!(
            pixel(0, 81),
            [255, 255, 255],
            "past the closest side is clear"
        );
    }

    #[test]
    fn a_fixed_box_draws_grayscale_text_when_its_layer_is_not_opaque() {
        let document = Document::parse_markup(
            "<html><body><p id='plain'>a</p><p id='shadow'>a</p><p id='round'>a</p><p id='clear'>a</p></body></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            "p { position: fixed; width: 100px; height: 20px; background: #1c1c1c }",
            "#shadow { box-shadow: 0 2px 8px #000 } #round { border-radius: 8px }",
            "#clear { background: rgba(28, 28, 28, 0.9) }",
        ))
        .expect("stylesheet should parse");
        let layout = crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 200.0,
            },
        );
        let mut fixed = Vec::new();
        let mut stack = vec![&layout.root];
        while let Some(layout_box) = stack.pop() {
            if layout_box.position == Position::Fixed {
                fixed.push(layout_box);
            }
            stack.extend(layout_box.children.iter().rev().map(|child| &**child));
        }
        let layered = |scale: f32| {
            let canvas = Canvas::scaled(1.0, 1.0, scale, Color::WHITE);
            fixed
                .iter()
                .map(|layout_box| floats_in_own_layer(canvas.scale, layout_box))
                .collect::<Vec<_>>()
        };
        assert_eq!(layered(1.0), [false, true, false, true]);
        assert_eq!(layered(2.0), [false, true, true, true]);
    }

    #[test]
    fn text_layers_retain_the_compositing_intent_of_identity_transforms() {
        let check = |style: &str, body: &str, gray: bool| {
            let document =
                Document::parse_markup(&format!("<html><body><main>{body}</main></body></html>"))
                    .unwrap();
            let sheet = Stylesheet::parse(&format!("main {{ height: 100px; {style} }}")).unwrap();
            let layout = crate::layout::layout(
                &document,
                &sheet,
                Size {
                    width: 260.0,
                    height: 180.0,
                },
            );
            let mut node = &layout.root;
            while node.tag != "main" {
                node = &node.children[0];
            }
            let canvas = Canvas::scaled(1.0, 1.0, 1.0, Color::WHITE);
            assert_eq!(
                floats_in_own_layer(canvas.scale, node),
                gray,
                "{style} {body}"
            );
        };
        for style in [
            "transform:translateZ(0)",
            "transform:rotateX(0deg)",
            "transform:scale3d(1,1,1)",
            "rotate:x 0deg",
            "will-change:opacity",
            "backface-visibility:hidden",
        ] {
            check(style, "sample", true);
            check(&format!("{style};background:white"), "sample", false);
            check(style, "<div style='background:white'>sample</div>", false);
            check(
                style,
                "<div style='background:white'>sample</div><div>second</div>",
                true,
            );
        }
        for style in [
            "transform:translateX(0)",
            "transform:rotateZ(0deg)",
            "translate:0 0 0",
            "contain:paint",
            "isolation:isolate",
            "will-change:scroll-position",
        ] {
            check(style, "sample", false);
        }
        check(
            "background:white;will-change:transform,opacity",
            "sample",
            true,
        );
        check("background:white;will-change:translate", "sample", true);
    }

    #[test]
    fn only_a_sticky_box_that_moves_separates_later_positioned_text() {
        let check = |style: &str, height: f32, layered: bool| {
            let document = Document::parse_markup(
                "<html><body><header>top</header><main>entry</main><article>body</article></body></html>"
            ).unwrap();
            let sheet = Stylesheet::parse(&format!(
                "header {{ position: sticky; {style} }} main {{ position:relative }} article {{ height:500px }}"
            )).unwrap();
            let layout = crate::layout::layout(
                &document,
                &sheet,
                Size {
                    width: 260.0,
                    height,
                },
            );
            let root = &layout.root;
            let mut entries = stacking_context_entries(root, None, Around::NOTHING);
            order_for_paint(root, &mut entries);
            let main = entries.iter().find(|e| e.layout.tag == "main").unwrap();
            assert_eq!(main.grayscale_text, layered, "{style} {height}");
        };
        check("top:0", 120.0, true);
        check("bottom:0", 120.0, true);
        check("top:0", 800.0, false);
        check("top:0;z-index:1", 120.0, false);
        check("left:0", 120.0, false);
        check("top:auto", 120.0, false);
        check("top:0;visibility:hidden", 120.0, false);
        check("position:fixed;top:0;width:150px", 120.0, true);
        check("position:fixed;left:300px;top:0;width:30px", 120.0, false);
        check("position:fixed;bottom:0;width:150px", 800.0, false);
        check("position:fixed;bottom:0;width:150px", 120.0, false);
    }

    #[test]
    fn background_clip_text_paints_the_background_through_the_glyphs_alone() {
        let document = Document::parse_markup(
            "<html><body><div id='a'>HH<span>H</span></div><div id='b'>HH</div></body></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            "html, body { margin: 0; background: #ffffff }",
            "div { width: 160px; height: 50px; font-size: 32px; color: #00ff00; background: #ff0000 }",
            "#a { -webkit-background-clip: text; background-clip: text; -webkit-text-fill-color: transparent }",
        ))
        .expect("stylesheet should parse");
        let canvas = paint(&crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 160.0,
                height: 100.0,
            },
        ));
        let count = |rows: std::ops::Range<usize>, wanted: fn([u8; 3]) -> bool| {
            rows.flat_map(|y| (0..160).map(move |x| (x, y)))
                .filter(|&(x, y)| {
                    let index = (y * canvas.width() as usize + x) * 4;
                    wanted([0, 1, 2].map(|channel| canvas.rgba_pixels()[index + channel]))
                })
                .count()
        };
        let red = |[r, g, b]: [u8; 3]| r > 200 && g < 60 && b < 60;
        let white = |[r, g, b]: [u8; 3]| r > 250 && g > 250 && b > 250;
        let green = |[r, g, _]: [u8; 3]| g > 200 && r < 60;
        let painted = count(0..50, red);
        assert!(
            painted > 40,
            "the glyphs show the background, {painted} red pixels"
        );
        assert!(
            count(0..50, white) > painted,
            "the box around the glyphs stays clear"
        );
        assert_eq!(
            count(0..50, green),
            0,
            "a transparent fill hides the text colour"
        );
        assert_eq!(
            count(50..100, white),
            0,
            "a border-box background fills its box"
        );
    }

    #[test]
    fn nearest_sampling_takes_the_lower_texel_halfway_between_two() {
        let mut quad = Image::new(2, 2);
        quad.pixels = vec![
            Color::opaque(255, 0, 0),
            Color::opaque(0, 0, 255),
            Color::opaque(0, 255, 0),
            Color::opaque(0, 0, 0),
        ];
        let mut canvas = Canvas::new(23, 17, Color::opaque(255, 255, 255));
        let rect = Rect {
            x: 0.0,
            y: 0.0,
            width: 23.0,
            height: 17.0,
        };
        paint_image(
            &mut canvas,
            ImageDraw {
                image: &quad,
                placement: rect,
                area: Shape::from_rect(rect, CornerRadii::default()),
                clip: None,
                opacity: 1.0,
                repeat: (false, false),
                video: None,
                nearest: true,
            },
        );
        // column 11 and row 8 sample exactly between the two texels
        let at = |x: usize, y: usize| {
            canvas.rgba_pixels()[(y * 23 + x) * 4..(y * 23 + x) * 4 + 3].to_vec()
        };
        assert_eq!(at(11, 8), [255, 0, 0]);
        assert_eq!(at(12, 8), [0, 0, 255]);
        assert_eq!(at(11, 9), [0, 255, 0]);
        assert_eq!(at(12, 9), [0, 0, 0]);
    }

    #[test]
    fn images_shrunk_past_half_sample_their_mipmaps() {
        // every fourth column white, four times smaller, is a quarter grey; bilinear taps
        // at the texel centres would only find the black columns
        let mut board = Image::new(64, 64);
        for (index, pixel) in board.pixels.iter_mut().enumerate() {
            let shade = if index % 4 == 3 { 255 } else { 0 };
            *pixel = Color::opaque(shade, shade, shade);
        }
        let mut canvas = Canvas::new(16, 16, Color::opaque(255, 0, 0));
        let rect = Rect {
            x: 0.0,
            y: 0.0,
            width: 16.0,
            height: 16.0,
        };
        paint_image(
            &mut canvas,
            ImageDraw {
                image: &board,
                placement: rect,
                area: Shape::from_rect(rect, CornerRadii::default()),
                clip: None,
                opacity: 1.0,
                repeat: (false, false),
                video: None,
                nearest: false,
            },
        );
        for pixel in canvas.rgba_pixels().as_chunks::<4>().0 {
            assert!(
                pixel[..3].iter().all(|channel| channel.abs_diff(64) <= 2),
                "{pixel:?}"
            );
        }
        assert_eq!((board.level(2).width, board.level(9).width), (16, 1));
    }

    #[test]
    fn what_scrolls_by_whole_pixels_keeps_its_rows() {
        let mut red = Image::new(4, 4);
        red.pixels.fill(Color::opaque(255, 0, 0));
        let scale = 1.5;
        let rows = |draw: &dyn Fn(&mut Canvas)| {
            let mut canvas = Canvas::scaled(4.0, 120.0, scale, Color::WHITE);
            draw(&mut canvas);
            let pixels = canvas.rgba_pixels().as_chunks::<4>().0;
            let red = |row: usize| pixels[row * canvas.width() as usize + 2][1] < 128;
            (0..canvas.height() as usize)
                .filter(|row| red(*row))
                .count()
        };
        // heights with half a device pixel, and offsets that no float holds to the fraction
        for (height, down) in [(33.0, 40.0), (41.0, 7.0), (52.666_668, 21.0), (17.5, 3.5)] {
            let mut seen = Vec::new();
            for step in 0..900 {
                let way = step as f32 * (11.0 / scale) + 0.123_4;
                let rect = Rect {
                    x: 0.0,
                    y: (way + down) - way,
                    width: 4.0,
                    height,
                };
                seen.push([
                    rows(&|canvas| {
                        canvas.fill_rect(0.0, rect.y, 4.0, height, Color::opaque(255, 0, 0))
                    }),
                    rows(&|canvas| {
                        let placement = canvas.snap_rect(rect);
                        paint_image(
                            canvas,
                            ImageDraw {
                                image: &red,
                                placement,
                                area: Shape::from_rect(placement, CornerRadii::default()),
                                clip: None,
                                opacity: 1.0,
                                repeat: (false, false),
                                video: None,
                                nearest: false,
                            },
                        );
                    }),
                ]);
            }
            let other = seen.iter().position(|rows| *rows != [seen[0][0]; 2]);
            assert_eq!(other, None, "{height} high at {down}: {:?}", seen[0]);
        }
    }

    #[test]
    fn mask_images_scale_the_box_and_its_subtree_by_their_alpha() {
        let document = Document::parse_markup(
            "<html><body><div id='a'><p></p></div><div id='b'></div></body></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            "html, body { margin: 0; background: #ffffff } div { width: 40px; height: 40px; background: #ff0000 }",
            "#a { mask-image: linear-gradient(to right, transparent 50%, #000 50%) }",
            "p { margin: 0; width: 80px; height: 10px; background: #0000ff }",
            "#b { -webkit-mask: linear-gradient(#000, #000) 0 0 / 10px 10px no-repeat }",
        ))
        .expect("stylesheet should parse");
        let canvas = paint(&crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 80.0,
                height: 80.0,
            },
        ));
        let pixel = |x: usize, y: usize| {
            let index = (y * canvas.width() as usize + x) * 4;
            <[u8; 3]>::try_from(&canvas.rgba_pixels()[index..index + 3]).expect("a pixel")
        };
        assert_eq!(
            pixel(10, 20),
            [255, 255, 255],
            "the transparent half hides the box"
        );
        assert_eq!(pixel(30, 20), [255, 0, 0]);
        assert_eq!(pixel(10, 5), [255, 255, 255], "the mask covers descendants");
        assert_eq!(pixel(30, 5), [0, 0, 255]);
        assert_eq!(
            pixel(60, 5),
            [255, 255, 255],
            "nothing shows past the border box"
        );
        assert_eq!(pixel(5, 45), [255, 0, 0]);
        assert_eq!(
            pixel(15, 45),
            [255, 255, 255],
            "an unrepeated tile masks the rest"
        );
        assert_eq!(pixel(5, 55), [255, 255, 255]);
    }

    #[test]
    fn transformed_layers_paint_the_part_that_shows_as_the_whole_would() {
        let document = Document::parse_markup(concat!(
            "<html><body><div class='box'><p>some words that wrap over lines</p><i></i><b></b>",
            "</div></body></html>",
        ))
        .expect("document should parse");
        let boxes = [
            "transform: rotate(20deg)",
            "transform: translate(-130.4px, 33.7px)",
            "transform: scale(2.3, 0.8) skewX(12deg); opacity: 0.7",
            "transform: perspective(900px) rotateY(50deg); filter: blur(6px)",
            "transform: rotate(-7deg); filter: drop-shadow(9px 14px 5px #00f) saturate(0.4)",
            "transform: rotate(9deg); mix-blend-mode: multiply",
            "transform: rotateX(30deg); transform-style: preserve-3d",
        ];
        for style in boxes {
            let stylesheet = Stylesheet::parse(&format!(
                "html, body {{ margin: 0; background: #fff }}
                 .box {{ position: absolute; left: -200px; top: -150px; width: 1500px; height: 1300px;
                   border-radius: 45% 25% / 30% 50%; {style};
                   background: linear-gradient(35deg, #f80, #08f) }}
                 p {{ position: absolute; left: 640px; top: 520px; width: 90px }}
                 i {{ position: absolute; left: 560px; top: 480px; width: 170px; height: 90px;
                   transform: rotate(33deg); background: #171; border-radius: 50% }}
                 b {{ position: absolute; left: 700px; top: 650px; width: 60px; height: 60px;
                   filter: blur(3px); background: #a0a }}"
            ))
            .expect("stylesheet should parse");
            let size = Size {
                width: 900.0,
                height: 700.0,
            };
            let layout = crate::layout::layout(&document, &stylesheet, size);
            let whole = paint(&layout);
            let mut part = Canvas::new(900, 700, Color::WHITE);
            let area = Rect {
                x: 410.0,
                y: 330.0,
                width: 120.0,
                height: 90.0,
            };
            repaint(&mut part, &layout, &[], area);
            let apart = (330..420)
                .flat_map(|y| (y * 900 + 410) * 4..(y * 900 + 530) * 4)
                .map(|at| part.rgba_pixels()[at].abs_diff(whole.rgba_pixels()[at]))
                .collect::<Vec<_>>();
            let most = *apart.iter().max().expect("the area has pixels");
            let differing = apart.iter().filter(|&&by| by > 0).count();
            // a scale that is no whole number and a perspective leave the last bits of a position
            // to rounding
            let near = u8::from(style.contains("scale") || style.contains("perspective"));
            assert!(
                most <= near,
                "{style}: {differing} channels differ by up to {most}"
            );
            let bounds = Rect {
                x: -200.0,
                y: -150.0,
                width: 1500.0,
                height: 1300.0,
            };
            let turned = crate::transform::Matrix::translate(4.0, 3.0, 0.0);
            let layer = part
                .transformed_layer(bounds, &turned, Some(area), 0.0, 1.0)
                .expect("the area should show some of it");
            assert!(layer.canvas.width <= 384 && layer.canvas.height <= 384);
            let away = crate::transform::Matrix::translate(3000.0, 0.0, 0.0);
            assert!(
                part.transformed_layer(bounds, &away, None, 9.0, 1.0)
                    .is_none()
            );
        }
    }

    #[test]
    fn rows_of_a_curved_shape_end_where_its_coverage_does() {
        let rect = Rect {
            x: 3.3,
            y: 2.6,
            width: 400.0,
            height: 150.0,
        };
        for radii in [
            [(200.0, 75.0); 4],
            [(75.0, 75.0); 4],
            [(280.0, 90.0), (120.0, 40.0), (280.0, 110.0), (120.0, 60.0)],
            [(390.0, 150.0), (0.0, 0.0), (0.0, 0.0), (0.0, 0.0)],
            [(0.0, 0.0), (100.0, 20.0), (0.0, 0.0), (300.0, 130.0)],
        ] {
            let shape = Shape::from_rect(rect, radii);
            for row in 0..160 {
                let y = row as f32 + 0.5;
                let (touched, whole) = shape.runs(y, 0..410);
                assert!(whole.start >= touched.start && whole.end <= touched.end);
                for x in 0..410 {
                    let coverage = shape.coverage((x as f32 + 0.5, y));
                    if whole.contains(&x) {
                        assert!(
                            coverage > 0.9999,
                            "{radii:?} covers {coverage} at {x},{row}"
                        );
                    } else if !touched.contains(&x) {
                        assert!(
                            coverage < 0.0001,
                            "{radii:?} covers {coverage} at {x},{row}"
                        );
                    }
                }
                let middle = shape.runs(75.5, 0..410).1;
                assert!(middle.len() > 200, "{radii:?} covers {middle:?} whole");
            }
        }
    }

    #[test]
    fn filters_and_backdrop_filters_land_on_the_pixels_chromium_draws() {
        let document = Document::parse_markup(concat!(
            "<html><body><div id='blurred'></div><div id='shadowed'></div>",
            "<div id='stripes'></div><div id='frosted'></div><div id='clip'><div></div></div>",
            "</body></html>",
        ))
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            "html, body { margin: 0; background: #fff } body > div { position: absolute }",
            "#blurred, #shadowed { width: 60px; height: 40px; background: #e01020; left: 20px }",
            "#blurred { top: 20px; filter: blur(4px) }",
            "#shadowed { top: 100px; filter: drop-shadow(4px 6px 6px #000) }",
            "#stripes { left: 200px; top: 20px; width: 200px; height: 120px;",
            " background: repeating-linear-gradient(90deg, #000 0 10px, #fff 10px 20px) }",
            "#frosted { left: 240px; top: 50px; width: 120px; height: 80px; border-radius: 12px;",
            " backdrop-filter: blur(6px) }",
            "#clip { left: 300px; top: 150px; width: 80px; height: 40px; overflow: hidden }",
            "#clip div { position: absolute; inset: 0; background: #000; filter: blur(18px) }",
        ))
        .expect("stylesheet should parse");
        let canvas = paint(&crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 420.0,
                height: 220.0,
            },
        ));
        let pixel = |x: usize, y: usize| {
            let index = (y * canvas.width() as usize + x) * 4;
            <[u8; 3]>::try_from(&canvas.rgba_pixels()[index..index + 3]).expect("a pixel")
        };
        // every expected value was read from edge rendering the same page in software
        let blurred = (8..24).step_by(2).map(|x| pixel(x, 40)).collect::<Vec<_>>();
        assert_eq!(
            blurred,
            [
                [255, 255, 255],
                [255, 253, 253],
                [254, 247, 247],
                [252, 232, 233],
                [249, 205, 209],
                [244, 168, 174],
                [238, 125, 133],
                [233, 83, 95],
            ]
        );
        let shadow = (140..156)
            .step_by(2)
            .map(|y| pixel(50, y)[0])
            .collect::<Vec<_>>();
        assert_eq!(shadow, [42, 69, 102, 136, 170, 200, 223, 239]);
        assert_eq!(pixel(50, 138), [224, 16, 32], "the box stays on its shadow");
        let frosted = (240..260).map(|x| pixel(x, 90)[0]).collect::<Vec<_>>();
        assert_eq!(
            frosted,
            [
                17, 20, 25, 32, 42, 55, 68, 83, 98, 112, 125, 137, 147, 154, 158, 158, 155, 149,
                141, 132
            ]
        );
        assert_eq!(
            pixel(240, 50),
            [0, 0, 0],
            "the rounded corner leaves the stripe behind it unfiltered"
        );
        assert_eq!(
            pixel(385, 170),
            [255, 255, 255],
            "the blur stays inside the overflow clip"
        );
        assert!(pixel(378, 170)[0] < 200);
    }

    #[test]
    fn rounded_overflow_cuts_contexts_painted_by_a_stacking_ancestor() {
        let document = Document::parse_markup(
            "<html><body><div id='frame'><div id='faded'></div></div></body></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            "html, body { margin: 0; background: #ffffff }",
            "#frame { position: relative; width: 40px; height: 40px; border-radius: 20px; overflow: hidden }",
            "#faded { width: 40px; height: 40px; background: #000000; opacity: 0.5 }",
        ))
        .expect("stylesheet should parse");
        let canvas = paint(&crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 40.0,
                height: 40.0,
            },
        ));
        let pixel = |x: usize, y: usize| {
            let index = (y * canvas.width() as usize + x) * 4;
            <[u8; 3]>::try_from(&canvas.rgba_pixels()[index..index + 3]).expect("a pixel")
        };
        assert_eq!(
            pixel(1, 1),
            [255, 255, 255],
            "the frame's rounded corner cuts the fade"
        );
        assert!((120..136).contains(&pixel(20, 20)[0]));
    }

    #[test]
    fn uneven_rounding_uses_the_corner_bounds_even_beyond_the_midpoint() {
        let rect = Rect {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 60.0,
        };
        for i in 0..4 {
            let mut radii = SQUARE_CORNERS;
            radii[i] = (90.0, 60.0);
            let shape = Shape::from_rect(rect, radii);
            let point = |x, y| {
                (
                    if i == 0 || i == 3 { x } else { 100.0 - x },
                    if i < 2 { y } else { 60.0 - y },
                )
            };
            for p in [point(51.5, 1.5), point(1.5, 31.5)] {
                assert_eq!(shape.coverage(p), 0.0);
                assert!(!shape.whole_run(p.1, 0..100).contains(&(p.0 as u32)));
            }
            assert_eq!(shape.coverage(point(95.5, 1.5)), 1.0);
            for row in 0..60 {
                let y = row as f32 + 0.5;
                assert!(
                    shape
                        .whole_run(y, 0..100)
                        .all(|x| shape.coverage((x as f32 + 0.5, y)) == 1.0)
                );
            }
        }
        let scaled = Shape::from_rect(
            rect,
            [(100.0, 20.0), (25.0, 20.0), (10.0, 10.0), (10.0, 10.0)],
        );
        assert_eq!(
            scaled.radii,
            [(80.0, 16.0), (20.0, 16.0), (8.0, 8.0), (8.0, 8.0)]
        );
    }

    #[test]
    fn ellipse_edges_keep_their_coverage_on_rows_beside_the_cutout() {
        for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0] {
            let outer = Shape::from_rect(
                Rect {
                    x: 8.0,
                    y: 8.0,
                    width: 48.0,
                    height: 48.0,
                },
                [(24.0, 3.0); 4],
            );
            let width = (2.0 * scale).floor() / scale;
            let inner = outer.inset(ResolvedEdges {
                top: width,
                bottom: width,
                left: width,
                right: width,
            });
            let sides = BorderSides {
                widths: [width; 4],
                styles: [BorderStyle::Solid; 4],
                colors: [Color::BLACK; 4],
            };
            let mut canvas = Canvas::scaled(64.0, 64.0, scale, Color::WHITE);
            canvas.fill_border(outer, inner, &sides, None);
            let outer = canvas.device_shape(outer);
            let inner = canvas.device_shape(inner);
            let y = (inner.y + inner.height).round() as usize;
            let pixels = canvas.rgba_pixels();
            for x in 0..canvas.width() as usize {
                let center = (x as f32 + 0.5, y as f32 + 0.5);
                let covered = outer.coverage(center) * (1.0 - inner.inner_coverage(center));
                let gray = pixels[(y * canvas.width() as usize + x) * 4];
                assert_eq!(
                    gray,
                    255 - Color::BLACK.scale_alpha(covered).alpha,
                    "scale {scale} at {x},{y}"
                );
            }
        }
    }

    #[test]
    fn rounded_backgrounds_stop_inside_opaque_borders_only() {
        let outer = Shape::from_rect(
            Rect {
                x: 0.0,
                y: 0.0,
                width: 40.0,
                height: 24.0,
            },
            [(10.0, 6.0); 4],
        );
        let mut border = BoxBorder {
            widths: ResolvedEdges {
                top: 2.0,
                right: 4.0,
                bottom: 3.0,
                left: 1.0,
            },
            styles: [BorderStyle::Solid; 4],
            colors: [Color::WHITE; 4],
        };
        let under = border_background(outer, &border);
        assert_eq!(under.radii[0], (9.5, 5.0));
        assert_eq!(under.radii[2], (8.0, 4.5));
        assert_eq!((under.x, under.y), (0.5, 1.0));
        border.styles[2] = BorderStyle::Dashed;
        assert_eq!(border_background(outer, &border).radii, outer.radii);
        border.styles[2] = BorderStyle::Solid;
        border.colors[0].alpha = 128;
        assert_eq!(border_background(outer, &border).radii, outer.radii);
    }

    #[test]
    fn rounded_boxes_snap_to_device_pixels_like_square_ones() {
        let document = Document::parse_markup("<html><body><div id='track'></div></body></html>")
            .expect("document should parse");
        let stylesheet = Stylesheet::parse(
            "html, body { margin: 0; background: #ffffff } #track { margin: 10.5px 0 0 0.5px; width: 40px; height: 4px; border-radius: 2px; background: #ff0000 }",
        )
        .expect("stylesheet should parse");
        let layout = crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 48.0,
                height: 24.0,
            },
        );
        let canvas = paint(&layout);
        let pixel = |x: usize, y: usize| {
            let index = (y * canvas.width() as usize + x) * 4;
            canvas.rgba_pixels()[index..index + 3].to_vec()
        };
        let column = (8..18).map(|y| pixel(20, y)).collect::<Vec<_>>();
        let red = vec![255, 0, 0];
        let white = vec![255, 255, 255];
        assert_eq!(column[..3], [white.clone(), white.clone(), white.clone()]);
        assert_eq!(column[3..7], [red.clone(), red.clone(), red.clone(), red]);
        assert_eq!(column[7..], [white.clone(), white.clone(), white]);
        assert_eq!(pixel(0, 13), vec![255, 255, 255]);
        assert_ne!(
            pixel(1, 11),
            vec![255, 0, 0],
            "the corner should stay rounded"
        );
    }

    #[test]
    fn rounded_gradient_and_faded_surfaces_reach_the_pixels() {
        #[cfg_attr(debug_assertions, inline(never))]
        fn render_card(document: &Document, css: &str) -> Canvas {
            let stylesheet = Stylesheet::parse(css).expect("stylesheet should parse");
            paint(&crate::layout::layout(
                document,
                &stylesheet,
                Size {
                    width: 40.0,
                    height: 40.0,
                },
            ))
        }

        let document = Document::parse_markup("<html><body><div id='card'></div></body></html>")
            .expect("document should parse");

        let canvas = render_card(
            &document,
            "html, body { margin: 0 } #card { width: 40px; height: 40px; border-radius: 12px; background: #ff0000 }",
        );
        let pixel = |x: usize, y: usize| {
            let index = (y * canvas.width() as usize + x) * 4;
            canvas.rgba_pixels()[index..index + 3].to_vec()
        };
        assert_eq!(
            pixel(20, 20),
            vec![255, 0, 0],
            "the centre should be filled"
        );
        assert_ne!(pixel(0, 0), vec![255, 0, 0], "the corner should be rounded");

        let canvas = render_card(
            &document,
            "html, body { margin: 0 } #card { width: 40px; height: 40px; background: #ff0000; opacity: 0.5 }",
        );
        let index = (20 * canvas.width() as usize + 20) * 4;
        let blended = canvas.rgba_pixels()[index];
        assert!(
            (240..=255).contains(&blended),
            "half opacity should blend towards the page background, got {blended}"
        );

        let canvas = render_card(
            &document,
            "html, body { margin: 0 } #card { width: 40px; height: 40px; background: linear-gradient(90deg, #000000, #ffffff) }",
        );
        let left = canvas.rgba_pixels()[(20 * canvas.width() as usize + 2) * 4];
        let right = canvas.rgba_pixels()[(20 * canvas.width() as usize + 37) * 4];
        assert!(
            right > left + 100,
            "the gradient should brighten across the box, got {left} then {right}"
        );
    }

    #[test]
    fn borders_paint_each_side_by_style_and_rounded_overflow_clips_children() {
        let render = |html: &str, css: &str| {
            let document = Document::parse_markup(&format!("<html><body>{html}</body></html>"))
                .expect("document should parse");
            let stylesheet = Stylesheet::parse(css).expect("stylesheet should parse");
            paint(&crate::layout::layout(
                &document,
                &stylesheet,
                Size {
                    width: 80.0,
                    height: 80.0,
                },
            ))
        };
        let pixel = |canvas: &Canvas, x: usize, y: usize| {
            let index = (y * canvas.width() as usize + x) * 4;
            canvas.rgba_pixels()[index..index + 3].to_vec()
        };
        let sides = render(
            "<div id='box'></div>",
            "html, body { margin: 0; background: #ffffff } #box { width: 20px; height: 20px; border-style: solid; border-width: 4px 8px 12px 6px; border-color: #ff0000 #00ff00 #0000ff #000000 }",
        );
        assert_eq!(pixel(&sides, 15, 1), vec![255, 0, 0], "top side");
        assert_eq!(pixel(&sides, 31, 15), vec![0, 255, 0], "right side");
        assert_eq!(pixel(&sides, 15, 30), vec![0, 0, 255], "bottom side");
        assert_eq!(pixel(&sides, 2, 15), vec![0, 0, 0], "left side");
        assert_eq!(
            pixel(&sides, 15, 15),
            vec![255, 255, 255],
            "the inside stays clear"
        );

        let styled = render(
            "<div id='none'></div><div id='double'></div><div id='dashed'></div>",
            "html, body { margin: 0; background: #ffffff } div { width: 60px; height: 9px; margin-bottom: 4px } #none { border: 9px #ff0000 } #double { border-top: 9px double #000000 } #dashed { border-top: 2px dashed #000000 }",
        );
        assert_eq!(
            pixel(&styled, 30, 4),
            vec![255, 255, 255],
            "a border with no style takes no space and paints nothing"
        );
        assert_eq!(
            pixel(&styled, 30, 14),
            vec![0, 0, 0],
            "outer line of a double border"
        );
        assert_eq!(
            pixel(&styled, 30, 17),
            vec![255, 255, 255],
            "gap of a double border"
        );
        assert_eq!(
            pixel(&styled, 30, 21),
            vec![0, 0, 0],
            "inner line of a double border"
        );
        let dashes = (0..60)
            .filter(|x| pixel(&styled, *x, 36) == vec![0, 0, 0])
            .count();
        assert!(
            (20..45).contains(&dashes),
            "dashes leave gaps, got {dashes} dark pixels"
        );

        let clipped = render(
            "<div id='clip'><div id='child'></div></div><div id='outlined'></div>",
            "html, body { margin: 0; background: #ffffff } #clip { width: 40px; height: 40px; overflow: hidden; border-radius: 20px } #child { width: 40px; height: 40px; background: #ff0000 } #outlined { width: 10px; height: 10px; margin: 10px; outline: 2px solid #0000ff; outline-offset: 2px }",
        );
        assert_eq!(
            pixel(&clipped, 20, 20),
            vec![255, 0, 0],
            "the child shows inside"
        );
        assert_eq!(
            pixel(&clipped, 1, 1),
            vec![255, 255, 255],
            "the rounded clip hides the child's corner"
        );
        assert_eq!(
            pixel(&clipped, 7, 55),
            vec![0, 0, 255],
            "the outline sits outside the box"
        );
        assert_eq!(
            pixel(&clipped, 9, 55),
            vec![255, 255, 255],
            "the offset leaves a gap"
        );

        let hidden = render(
            "<div id='hidden'><div id='shown'></div></div>",
            "html, body { margin: 0; background: #ffffff } #hidden { visibility: hidden; width: 40px; height: 40px; background: #ff0000; border: 2px solid #000000 } #shown { visibility: visible; width: 10px; height: 10px; background: #00ff00 }",
        );
        assert_eq!(
            pixel(&hidden, 5, 5),
            vec![0, 255, 0],
            "a visible child still paints"
        );
        assert_eq!(
            pixel(&hidden, 30, 30),
            vec![255, 255, 255],
            "a hidden box paints nothing"
        );
        assert_eq!(pixel(&hidden, 0, 30), vec![255, 255, 255], "nor its border");
    }

    #[test]
    fn text_decorations_shadows_and_ellipses_paint() {
        let document = Document::parse_markup(
            "<html><body><p id='under'>ab</p><p id='shadow'>ab</p><p id='cut'>abcdefghijklmnop</p></body></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(
            "html, body, p { margin: 0; background: #ffffff; color: #000000; font-size: 20px; line-height: 30px } #under { text-decoration: underline #ff0000 } #shadow { text-shadow: 3px 3px 0 #00ff00 } #cut { width: 60px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis }",
        )
        .expect("stylesheet should parse");
        let layout = crate::layout::layout(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 120.0,
            },
        );
        let canvas = paint(&layout);
        let row_has = |y: usize, color: [u8; 3]| {
            (0..40).any(|x| {
                let index = (y * canvas.width() as usize + x) * 4;
                canvas.rgba_pixels()[index..index + 3] == color
            })
        };
        // a 20px glyph box centred in a 30px line has its baseline 25px down; the underline sits
        // two pixels below it
        assert!(
            row_has(27, [255, 0, 0]),
            "the underline is drawn in its color"
        );
        assert!(
            (30..60).any(|y| row_has(y, [0, 255, 0])),
            "the shadow is drawn"
        );
        let cut = &layout.root.children[0].children[0].children[2];
        let text = cut
            .text
            .iter()
            .map(|run| run.text.as_str())
            .collect::<String>();
        assert!(
            text.ends_with('\u{2026}'),
            "an overflowing nowrap line ends in an ellipsis: {text}"
        );
        assert!(cut.text.iter().map(|run| run.width).sum::<f32>() <= 60.0);
    }

    #[test]
    fn an_underline_runs_under_the_spaces_of_balanced_and_justified_text() {
        for wrap in [
            "text-wrap: balance",
            "text-wrap: pretty",
            "text-align: justify",
        ] {
            let document = Document::parse_markup(
                "<html><body><p><u>ab cd ef gh ij kl mn</u> op</p></body></html>",
            )
            .expect("document should parse");
            let stylesheet = Stylesheet::parse(&format!(
                "html, body, p {{ margin: 0; background: #ffffff; color: #000000; font-size: 20px; line-height: 30px }} p {{ width: 130px; {wrap} }} u {{ text-decoration: underline #ff0000; text-decoration-skip-ink: none }}"
            ))
            .expect("stylesheet should parse");
            let layout = crate::layout::layout(
                &document,
                &stylesheet,
                Size {
                    width: 200.0,
                    height: 200.0,
                },
            );
            let canvas = paint(&layout);
            let mut runs = Vec::new();
            let mut stack = vec![&layout.root];
            while let Some(layout_box) = stack.pop() {
                runs.extend(layout_box.text.iter());
                stack.extend(layout_box.children.iter().map(|child| &**child));
            }
            let words = runs.into_iter().filter(|run| {
                run.y < 10.0 && run.decoration.has_lines() && !run.text.trim().is_empty()
            });
            let (left, right) = words.fold((f32::MAX, 0.0_f32), |(left, right), run| {
                (left.min(run.x), right.max(run.x + run.width))
            });
            assert!(right - left > 50.0, "{wrap}: the first line holds words");
            let red = |x: u32| {
                (26..=28).any(|y| {
                    let index = (y * canvas.width() + x) as usize * 4;
                    let pixel = &canvas.rgba_pixels()[index..index + 3];
                    pixel[0] > 200 && pixel[1] < 80
                })
            };
            let gaps: Vec<u32> = (left.ceil() as u32..right.floor() as u32)
                .filter(|&x| !red(x))
                .collect();
            assert!(gaps.is_empty(), "{wrap}: no line under {gaps:?}");
        }
    }

    #[test]
    fn painting_changes_pixels_and_writes_a_ppm_header() {
        let document = LayoutDocument {
            environment: crate::css::layout_environment(),
            canvas_base: Color::WHITE,
            viewport: Size {
                width: 32.0,
                height: 24.0,
            },
            root: LayoutBox {
                node: node(&[]),
                tag: "#document".to_string(),
                rect: Rect {
                    x: 2.0,
                    y: 3.0,
                    width: 20.0,
                    height: 10.0,
                },
                background: Color::opaque(10, 20, 30),
                backgrounds: Vec::new(),
                masks: Box::default(),
                background_clip_text: false,
                object_fit: crate::css::ObjectFit::Fill,
                zoom: 1.0,
                pixelated: false,
                replaced: None,
                top_layer: false,
                transform: None,
                backface_hidden: false,
                text_layer: TextLayer::Inherited,
                preserve_3d: false,
                clip_path: None,
                radii: SQUARE_CORNERS,
                opacity: 1.0,
                mix_blend_mode: BlendMode::Normal,
                view_transition_name: None,
                view_transition_snapshot: None,
                shadows: Vec::new(),
                filters: Default::default(),
                border: BoxBorder::NONE,
                outline: None,
                text: vec![TextRun {
                    text: "A".to_string(),
                    x: 4.0,
                    y: 5.0,
                    width: 8.0,
                    font_size: 12.0,
                    letter_spacing: 0.0,
                    font_stack: crate::font::FontStack::default(),
                    color: Color::WHITE,
                    font: crate::font::FontStyle::NORMAL,
                    node: None,
                    node_offset: 0,
                    source_len: 0,
                    rtl: false,
                    writing_mode: crate::css::WritingMode::HorizontalTb,
                    text_orientation: crate::css::TextOrientation::Mixed,
                    decoration: Default::default(),
                    line_advance: 0.0,
                    relative_y: 0.0,
                }],
                control_value: None,
                control_selection: None,
                control_focused: false,
                resize: crate::css::Resize::None,
                control_insets: None,
                children: Vec::new(),
                position: crate::css::Position::Static,
                visual_offset: (0.0, 0.0),
                z_index: 0,
                creates_stacking_context: true,
                placement: None,
                font_size: 16.0,
                overflow: Overflow::Visible,
                overflow_axes: [Overflow::Visible; 2],
                visible: true,
                pointer_events: true,
                selectable: true,
                keeps_breaks: false,
                cursor: crate::css::Cursor::Auto,
                floated: false,
                inline: false,
                control: None,
                selection: None,
                selection_color: None,
                scroll_content: Size {
                    width: 20.0,
                    height: 10.0,
                },
                scroll_offset: (0.0, 0.0),
                overscroll_behavior: [crate::css::OverscrollBehavior::Auto; 2],
                scroll_snap: None,
                anchor_style: None,
                svg: None,
                scrollbar: Default::default(),
                stable_gutter: crate::css::ScrollbarGutter::Auto,
                from_right: false,
                flow_meta: crate::layout::BoxFlowMeta::None,
                margin: Default::default(),
                child_shift: (0.0, 0.0),
                has_child_shift: false,
                has_sticky: false,
                has_stacking_descendant: false,
                has_backdrop_filter: false,
                has_blend_descendant: false,
                has_blend_subtree: false,
                has_auto_visibility: false,
                has_anchor_data: false,
                has_motion_path: false,
                anchoring: crate::layout::Anchoring::default(),
                cached_extent: Default::default(),
                grid_tracks: None,
            },
            images: Vec::new(),
            prose_selections: Vec::new(),
            fonts: None,
            followed_scrollers: Vec::new(),
            scroll_paths: Default::default(),
            unscrollable: Default::default(),
            marker_sources: Vec::new(),
            topmost_modal: None,
        };
        let canvas = paint(&document);
        assert!(canvas.non_background_pixels() > 0);

        let mut focused = document.clone();
        focused.root.text[0].source_len = 1;
        focused.root.control_value = Some("A".into());
        focused.root.control_selection = Some(Box::new((0, 1, false)));
        focused.root.control_focused = true;
        focused.root.control_insets = Some(Box::new((0.0, 0.0, Color::BLACK)));
        let focused_canvas = paint(&focused);
        assert_ne!(
            focused_canvas.rgba_pixels(),
            canvas.rgba_pixels(),
            "focused controls should highlight the selection"
        );
        let caret_x = (4.0 + text_advance(12.0)) as u32;
        let caret_index = ((5 * focused_canvas.width() + caret_x) * 4) as usize;
        assert_eq!(
            focused_canvas.rgba_pixels()[caret_index..caret_index + 3],
            canvas.rgba_pixels()[caret_index..caret_index + 3]
        );
        let selection_index = ((5 * focused_canvas.width() + 4) * 4) as usize;
        assert_eq!(
            &focused_canvas.rgba_pixels()[selection_index..selection_index + 3],
            &[170, 205, 238]
        );
        focused.root.control_selection = Some(Box::new((0, 1, true)));
        let backward_canvas = paint(&focused);
        assert_eq!(backward_canvas.rgba_pixels(), focused_canvas.rgba_pixels());
        focused.root.selection_color = Some(Color::opaque(198, 0, 20));
        let colored = paint(&focused);
        assert!(
            colored
                .rgba_pixels()
                .as_chunks::<4>()
                .0
                .contains(&[198, 0, 20, 255])
        );
        focused.root.control_selection = Some(Box::new((1, 1, false)));
        let has_caret_green =
            |canvas: &Canvas| (canvas.rgba_pixels().as_chunks::<4>().0).contains(&[0, 180, 0, 255]);
        assert!(!has_caret_green(&paint(&focused)));
        focused.root.control_insets = Some(Box::new((0.0, 0.0, Color::opaque(0, 180, 0))));
        assert!(has_caret_green(&paint(&focused)));

        let path = std::env::temp_dir().join(format!("ceri-engine-{}.bmp", std::process::id()));
        canvas.write_bmp(&path).expect("bmp should write");
        let bytes = std::fs::read(&path).expect("bmp should be readable");
        assert_eq!(&bytes[..2], b"BM");
        std::fs::remove_file(path).expect("test bmp should be removable");
    }

    // a see-through surface writes its alpha, with colors as they are before the blend
    #[test]
    fn a_see_through_canvas_writes_a_png_with_straight_alpha() {
        let mut canvas = Canvas::new(4, 2, Color::transparent());
        canvas.fill_rect(0.0, 0.0, 2.0, 2.0, Color::rgba(200, 100, 40, 128));
        let path =
            std::env::temp_dir().join(format!("ceri-engine-clear-{}.png", std::process::id()));
        canvas.write_png(&path).expect("png should write");
        let image = crate::png::decode_png(&std::fs::read(&path).expect("png should read"))
            .expect("png should decode");
        std::fs::remove_file(path).expect("test png should be removable");
        let (filled, clear) = (image.pixels[0], image.pixels[3]);
        assert_eq!(clear.alpha, 0);
        assert_eq!(filled.alpha, 128);
        for (got, want) in [(filled.red, 200), (filled.green, 100), (filled.blue, 40)] {
            assert!(got.abs_diff(want) <= 1, "{filled:?}");
        }
    }

    #[test]
    fn painting_textarea_selection_and_caret_use_line_offsets() {
        let mut document = LayoutDocument {
            environment: crate::css::layout_environment(),
            canvas_base: Color::WHITE,
            viewport: Size {
                width: 40.0,
                height: 40.0,
            },
            root: LayoutBox {
                node: node(&[]),
                tag: "textarea".to_string(),
                rect: Rect {
                    x: 2.0,
                    y: 3.0,
                    width: 32.0,
                    height: 28.0,
                },
                background: Color::opaque(10, 20, 30),
                backgrounds: Vec::new(),
                masks: Box::default(),
                background_clip_text: false,
                object_fit: crate::css::ObjectFit::Fill,
                zoom: 1.0,
                pixelated: false,
                replaced: None,
                top_layer: false,
                transform: None,
                backface_hidden: false,
                text_layer: TextLayer::Inherited,
                preserve_3d: false,
                clip_path: None,
                radii: SQUARE_CORNERS,
                opacity: 1.0,
                mix_blend_mode: BlendMode::Normal,
                view_transition_name: None,
                view_transition_snapshot: None,
                shadows: Vec::new(),
                filters: Default::default(),
                border: BoxBorder::NONE,
                outline: None,
                text: vec![
                    TextRun {
                        text: "AB".to_string(),
                        x: 4.0,
                        y: 5.0,
                        width: 6.0,
                        font_size: 12.0,
                        letter_spacing: 0.0,
                        font_stack: crate::font::FontStack::default(),
                        color: Color::WHITE,
                        font: crate::font::FontStyle::NORMAL,
                        node: None,
                        node_offset: 0,
                        source_len: 2,
                        rtl: false,
                        writing_mode: crate::css::WritingMode::HorizontalTb,
                        text_orientation: crate::css::TextOrientation::Mixed,
                        decoration: Default::default(),
                        line_advance: 0.0,
                        relative_y: 0.0,
                    },
                    TextRun {
                        text: "CD".to_string(),
                        x: 4.0,
                        y: 20.0,
                        width: 6.0,
                        font_size: 12.0,
                        letter_spacing: 0.0,
                        font_stack: crate::font::FontStack::default(),
                        color: Color::WHITE,
                        font: crate::font::FontStyle::NORMAL,
                        node: None,
                        node_offset: 2,
                        source_len: 2,
                        rtl: false,
                        writing_mode: crate::css::WritingMode::HorizontalTb,
                        text_orientation: crate::css::TextOrientation::Mixed,
                        decoration: Default::default(),
                        line_advance: 0.0,
                        relative_y: 0.0,
                    },
                ],
                control_value: Some("ABCD".into()),
                control_selection: Some(Box::new((2, 3, false))),
                control_focused: true,
                resize: crate::css::Resize::None,
                control_insets: Some(Box::new((0.0, 0.0, Color::WHITE))),
                children: Vec::new(),
                position: crate::css::Position::Static,
                visual_offset: (0.0, 0.0),
                z_index: 0,
                creates_stacking_context: true,
                placement: None,
                font_size: 12.0,
                overflow: Overflow::Visible,
                overflow_axes: [Overflow::Visible; 2],
                visible: true,
                pointer_events: true,
                selectable: true,
                keeps_breaks: false,
                cursor: crate::css::Cursor::Auto,
                floated: false,
                inline: false,
                control: None,
                selection: None,
                selection_color: None,
                scroll_content: Size {
                    width: 32.0,
                    height: 28.0,
                },
                scroll_offset: (0.0, 0.0),
                overscroll_behavior: [crate::css::OverscrollBehavior::Auto; 2],
                scroll_snap: None,
                anchor_style: None,
                svg: None,
                scrollbar: Default::default(),
                stable_gutter: crate::css::ScrollbarGutter::Auto,
                from_right: false,
                flow_meta: crate::layout::BoxFlowMeta::None,
                margin: Default::default(),
                child_shift: (0.0, 0.0),
                has_child_shift: false,
                has_sticky: false,
                has_stacking_descendant: false,
                has_backdrop_filter: false,
                has_blend_descendant: false,
                has_blend_subtree: false,
                has_auto_visibility: false,
                has_anchor_data: false,
                has_motion_path: false,
                anchoring: crate::layout::Anchoring::default(),
                cached_extent: Default::default(),
                grid_tracks: None,
            },
            images: Vec::new(),
            prose_selections: Vec::new(),
            fonts: None,
            followed_scrollers: Vec::new(),
            scroll_paths: Default::default(),
            unscrollable: Default::default(),
            marker_sources: Vec::new(),
            topmost_modal: None,
        };
        let canvas = paint(&document);
        let selection_index = ((20 * canvas.width() + 9) * 4) as usize;
        assert_eq!(
            &canvas.rgba_pixels()[selection_index..selection_index + 3],
            &[170, 205, 238]
        );
        let caret_index = ((20 * canvas.width() + 10) * 4) as usize;
        document.root.control_selection = Some(Box::new((3, 3, false)));
        let collapsed = paint(&document);
        assert_eq!(
            &collapsed.rgba_pixels()[caret_index..caret_index + 3],
            &[255, 255, 255]
        );
        document.root.control_selection = Some(Box::new((0, 0, false)));
        assert_ne!(paint(&document).rgba_pixels(), canvas.rgba_pixels());
    }

    #[test]
    fn layer_pool_caps_total_bytes_and_clears_on_forget() {
        forget_layers();
        recycle_layer(Vec::with_capacity(1024));
        recycle_layer(Vec::with_capacity(MAX_POOLED_LAYER_BYTES));
        recycle_layer(Vec::with_capacity(MAX_POOLED_LAYER_BYTES));
        recycle_layer(Vec::with_capacity(MAX_POOLED_LAYER_BYTES + 1));
        LAYER_BUFFERS.with(|pool| {
            let pool = pool.borrow();
            let total: usize = pool.iter().map(Vec::capacity).sum();
            assert!(total <= MAX_POOLED_LAYER_TOTAL_BYTES);
            assert_eq!(pool.len(), 2);
        });
        let mut small = clear_layer_buffer(4096);
        assert_eq!(small, [0; 4096]);
        small.fill(7);
        recycle_layer(small);
        let part = take_layer_buffer(4096, 1024..2048);
        assert_eq!(part.len(), 4096);
        assert_eq!(part[1024..2048], [0; 1024]);
        recycle_layer(part);
        forget_layers();
        LAYER_BUFFERS.with(|pool| {
            assert!(pool.borrow().is_empty());
        });
    }

    #[test]
    fn fast_div255_blend_matches_exact_division_across_all_byte_products() {
        for alpha in 0_u16..=255 {
            let inverse = 255 - alpha;
            for src in [0_u16, 1, 127, 128, 254, 255] {
                for dst in [0_u16, 1, 63, 128, 200, 255] {
                    let sum = src * alpha + dst * inverse;
                    let fast = ((sum + 1 + (sum >> 8)) >> 8) as u8;
                    let exact = (sum / 255) as u8;
                    assert_eq!(fast, exact, "alpha={alpha} src={src} dst={dst}");
                }
            }
        }
    }

    #[test]
    fn box_blur_monochrome_and_color_paths_match_reference() {
        fn reference_blur(
            pixels: &mut [u8],
            width: usize,
            height: usize,
            radius: usize,
            passes: usize,
        ) {
            let window = (radius * 2 + 1) as u32;
            let mut buf = vec![0_u8; pixels.len()];
            for _ in 0..passes {
                for y in 0..height {
                    for x in 0..width {
                        let mut sum = [0_u32; 4];
                        let x0 = x.saturating_sub(radius);
                        let x1 = (x + radius).min(width - 1);
                        for sx in x0..=x1 {
                            let at = (y * width + sx) * 4;
                            for c in 0..4 {
                                sum[c] += u32::from(pixels[at + c]);
                            }
                        }
                        let dst = (y * width + x) * 4;
                        for c in 0..4 {
                            buf[dst + c] = (sum[c] / window) as u8;
                        }
                    }
                }
                for y in 0..height {
                    for x in 0..width {
                        let mut sum = [0_u32; 4];
                        let y0 = y.saturating_sub(radius);
                        let y1 = (y + radius).min(height - 1);
                        for sy in y0..=y1 {
                            let at = (sy * width + x) * 4;
                            for c in 0..4 {
                                sum[c] += u32::from(buf[at + c]);
                            }
                        }
                        let dst = (y * width + x) * 4;
                        for c in 0..4 {
                            pixels[dst + c] = (sum[c] / window) as u8;
                        }
                    }
                }
            }
        }
        let (width, height) = (37_u32, 23_u32);
        for mode in [0_u8, 1, 2] {
            let mut layer = Canvas::transparent(
                Rect {
                    x: 0.0,
                    y: 0.0,
                    width: width as f32,
                    height: height as f32,
                },
                1.0,
            );
            for y in 4..18 {
                for x in 7..29 {
                    let v = (((x * 19 + y * 31) % 251) + 1) as u8;
                    let at = (y * width as usize + x) * 4;
                    layer.pixels[at..at + 4].copy_from_slice(&match mode {
                        0 => [v, v, v, v],
                        1 => [0, 0, 0, v],
                        _ => [v / 2, v / 3, v, v],
                    });
                }
            }
            let mut expected = layer.pixels.clone();
            reference_blur(&mut expected, width as usize, height as usize, 4, 3);
            box_blur_passes(&mut layer, 4, 3);
            assert_eq!(layer.pixels, expected, "mode={mode}");
        }
    }

    #[test]
    fn occlusion_culling_matches_unoccluded_paint_bit_exact() {
        let html = r#"<!doctype html><html><head><style>
            body { margin: 0; background: linear-gradient(180deg, #112233, #334455); }
            .app { position: relative; width: 320px; height: 240px;
                   background: repeating-linear-gradient(90deg, rgba(255,255,255,0.08) 0 1px, transparent 1px 3px); }
            .panel { position: relative; margin: 16px; width: 260px; height: 190px;
                     border-radius: 6px; background: linear-gradient(180deg, #191919, #101010); }
            .inner { padding: 12px; color: #f4f4f4; }
            .over { position: absolute; top: 8px; right: 8px; width: 40px; height: 40px;
                    background: rgba(255, 80, 40, 0.5); z-index: 2; }
        </style></head><body>
            <div class="app"><div class="panel"><div class="inner">live 127.4</div></div><div class="over"></div></div>
        </body></html>"#;
        let doc = crate::dom::Document::parse(html).unwrap();
        let sheet = crate::css::Stylesheet::parse(
            "body { margin: 0; background: linear-gradient(180deg, #112233, #334455); }
            .app { position: relative; width: 320px; height: 240px;
                   background: repeating-linear-gradient(90deg, rgba(255,255,255,0.08) 0 1px, transparent 1px 3px); }
            .panel { position: relative; margin: 16px; width: 260px; height: 190px;
                     border-radius: 6px; background: linear-gradient(180deg, #191919, #101010); }
            .inner { padding: 12px; color: #f4f4f4; }
            .over { position: absolute; top: 8px; right: 8px; width: 40px; height: 40px;
                    background: rgba(255, 80, 40, 0.5); z-index: 2; }",
        )
        .unwrap();
        let layout = crate::layout::layout(
            &doc,
            &sheet,
            Size {
                width: 320.0,
                height: 240.0,
            },
        );
        for clip in [
            None,
            Some(Rect {
                x: 24.0,
                y: 28.0,
                width: 240.0,
                height: 160.0,
            }),
            Some(Rect {
                x: 8.0,
                y: 8.0,
                width: 280.0,
                height: 200.0,
            }),
        ] {
            let mut fast = Canvas::scaled(320.0, 240.0, 1.0, BASE);
            let mut ref_canvas = Canvas::scaled(320.0, 240.0, 1.0, BASE);
            paint_document(&mut fast, &layout, &[], clip);
            paint_document_unoccluded(&mut ref_canvas, &layout, &[], clip);
            assert_eq!(
                fast.rgba_pixels(),
                ref_canvas.rgba_pixels(),
                "clip={clip:?}"
            );
        }
    }

    #[test]
    fn a_repaint_shows_nothing_of_what_was_there_around_what_covers_most_of_it() {
        let document = Document::parse_markup(
            "<html><body><div id='wide'></div><div id='card'>words on a card</div></body></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            "html, body { margin: 0 } div { position: absolute }",
            "#wide { left: 11px; top: 9px; width: 211px; height: 133px; background: #abc }",
            "#card { left: 31px; top: 27px; width: 151px; height: 97px; background: #222;",
            " color: #eee; border-radius: 13px }",
        ))
        .expect("stylesheet should parse");
        let size = Size {
            width: 240.0,
            height: 160.0,
        };
        let layout = crate::layout::layout(&document, &stylesheet, size);
        let mut state = 0x9e37_79b9_u32;
        let mut up_to = |most: u32| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state % (most * 8 + 1)) as f32 / 8.0
        };
        for scale in [1.0, 1.25, 1.5] {
            let whole = paint_with_canvases(&layout, &[], scale, false);
            for _ in 0..60 {
                let area = Rect {
                    x: up_to(120),
                    y: up_to(80),
                    width: up_to(200) + 1.0,
                    height: up_to(120) + 1.0,
                };
                let mut canvas = whole.clone();
                canvas.pixels.fill(99);
                repaint(&mut canvas, &layout, &[], area);
                let (_, boxes) = canvas.revision.changed.expect("the area should repaint");
                let stride = canvas.bytes_per_row();
                for [left, top, right, bottom] in boxes.iter().map(|all| all.map(|at| at as usize))
                {
                    for row in top..bottom {
                        let run = row * stride + left * 4..row * stride + right * 4;
                        assert!(
                            canvas.pixels[run.clone()] == whole.pixels[run],
                            "row {row} of {area:?} at {scale}x"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn round_channel_matches_f32_round_clamped() {
        for value in [
            f32::NAN,
            f32::NEG_INFINITY,
            -10.0,
            -0.5,
            -0.0,
            0.0,
            0.49999997,
            0.5,
            1.4999999,
            1.5,
            127.5,
            254.49998,
            254.5,
            254.99998,
            255.0,
            255.5,
            1000.0,
            f32::INFINITY,
        ] {
            let expected = value.round().clamp(0.0, 255.0) as u8;
            assert_eq!(round_channel(value), expected, "value={value}");
        }
    }

    #[test]
    fn offscreen_overflow_damage_clips_to_nothing_and_scroll_content_only_damages_scrollbar() {
        let html_a = concat!(
            "<style>body { margin: 0 } #sc { width: 120px; height: 60px; overflow: auto; }",
            ".item { height: 24px; } #pad { height: 140px; }</style>",
            "<div id='sc'><div class='item'>top</div><div id='pad'></div><div id='off'>old</div></div>",
        );
        let html_b = html_a.replace(">old<", ">new<");
        let html_c = html_a.replace("height: 140px", "height: 220px");
        let viewport = Size {
            width: 200.0,
            height: 120.0,
        };
        let layout_of = |markup: &str| {
            let doc = crate::dom::Document::parse_markup(markup).unwrap();
            let sheet = crate::css::Stylesheet::parse(&doc.style_text()).unwrap();
            crate::layout::layout(&doc, &sheet, viewport)
        };
        let a = layout_of(html_a);
        let b = layout_of(&html_b);
        let c = layout_of(&html_c);
        assert!(matches!(damage((&a, &[]), (&b, &[]), &[]), Damage::Nothing));
        match damage((&a, &[]), (&c, &[]), &[]) {
            Damage::Areas(rects) => {
                assert!(!rects.is_empty());
                assert!(
                    rects.iter().all(|r| r.x >= 90.0),
                    "expected scrollbar-only damage, got {rects:?}"
                );
            }
            other => panic!("expected scrollbar-only areas, got {other:?}"),
        }
    }

    #[test]
    fn multi_clip_grain_panel_and_shifted_table_match_whole_frame_bit_exact() {
        let make = |rate: &str, tile: &str| {
            format!(
                concat!(
                    "<style>",
                    "body {{ margin: 0; background: #0b0b0b; color: #ececec; font-size: 12px; }}",
                    ".app {{ position: relative; width: 420px; height: 280px; padding: 12px;",
                    "  background: linear-gradient(180deg, #141414, #0c0c0c); }}",
                    ".app::before {{ content: ''; position: absolute; inset: 0; z-index: 0;",
                    "  background: repeating-linear-gradient(90deg, #ffffff05 0 1px, transparent 1px 3px);",
                    "  opacity: 0.5; }}",
                    ".tile {{ position: relative; z-index: 1; display: inline-block; width: 90px; height: 34px;",
                    "  margin-bottom: 12px; padding: 6px; border-radius: 6px; background: #181818; }}",
                    ".panel {{ position: relative; z-index: 1; width: 390px; height: 190px; border-radius: 7px;",
                    "  background: linear-gradient(180deg, #191919, #101010);",
                    "  box-shadow: inset 0 1px 0 #ffffff0f, inset 0 -1px 0 #00000080; overflow: hidden; }}",
                    ".panel::before {{ content: ''; position: absolute; inset: 0; border-radius: inherit;",
                    "  background: repeating-linear-gradient(90deg, #ffffff05 0 1px, transparent 1px 3px);",
                    "  opacity: 0.5; }}",
                    "table {{ width: 100%; border-collapse: collapse; }}",
                    "tr {{ background: #141414; border-bottom: 1px solid #2a2a2a; }}",
                    "td {{ padding: 6px 8px; white-space: nowrap; }}",
                    ".over {{ position: absolute; top: 8px; right: 8px; width: 36px; height: 24px;",
                    "  background: rgba(255, 80, 40, 0.4); z-index: 2; }}",
                    "</style>",
                    "<div class='app'><div class='tile'>{tile}</div>",
                    "<div class='panel'><table>",
                    "<tr><td>alpha</td><td>{rate}</td><td>12</td><td>ok</td></tr>",
                    "<tr><td>beta</td><td>4.2 KiB/s</td><td>34</td><td>ok</td></tr>",
                    "<tr><td>gamma</td><td>9.8 KiB/s</td><td>56</td><td>ok</td></tr>",
                    "</table></div><div class='over'></div></div>"
                ),
                tile = tile,
                rate = rate
            )
        };
        let viewport = Size {
            width: 420.0,
            height: 280.0,
        };
        let layout_of = |markup: &str| {
            let doc = crate::dom::Document::parse_markup(markup).unwrap();
            let sheet = crate::css::Stylesheet::parse(&doc.style_text()).unwrap();
            crate::layout::layout(&doc, &sheet, viewport)
        };
        let first = layout_of(&make("204.1 KiB/s", "10"));
        let second = layout_of(&make("891 B/s", "11"));
        let rects = match damage((&first, &[]), (&second, &[]), &[]) {
            Damage::Areas(rects) => rects,
            other => panic!("expected partial damage areas, got {other:?}"),
        };
        assert!(
            rects.len() >= 2,
            "tile and table should stay separate: {rects:?}"
        );
        let damaged_px: f32 = rects.iter().map(|r| r.width * r.height).sum();
        assert!(
            damaged_px < 390.0 * 190.0,
            "damage should stay strictly smaller than the whole panel: {damaged_px} in {rects:?}"
        );
        for scale in [1.0_f32, 1.5, 2.0] {
            let mut incremental = paint_frame(&first, &[], scale, false, BASE);
            repaint_areas(&mut incremental, &second, &[], &rects);
            let whole = paint_frame(&second, &[], scale, false, BASE);
            assert_eq!(
                incremental.rgba_pixels(),
                whole.rgba_pixels(),
                "scale={scale} rects={rects:?}"
            );
        }
    }

    #[test]
    fn marks_drawn_far_out_or_without_end_stop() {
        use crate::css::DecorationStyle;
        let mut canvas = Canvas::new(20, 20, Color::WHITE);
        let paint = Paint::Solid(Color::BLACK);
        fill_arrow(
            &mut canvas,
            (3e9, 3e9 + 512.0),
            (5.0, 3.0),
            true,
            &paint,
            None,
        );
        assert!(canvas.rgba_pixels().iter().all(|&value| value == 255));
        for style in [
            DecorationStyle::Dotted,
            DecorationStyle::Dashed,
            DecorationStyle::Wavy,
        ] {
            for (left, width) in [(3e9, 1e12), (-1e12, 2e12), (0.0, f32::INFINITY)] {
                draw_decoration_stroke(
                    &mut canvas,
                    style,
                    left,
                    5.0,
                    width,
                    1.0,
                    Color::BLACK,
                    None,
                );
            }
        }
        assert!(canvas.rgba_pixels().contains(&0));
    }
}
