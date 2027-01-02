// a canvas element's 2d context over a premultiplied RGBA bitmap, drawn the way Skia draws
// it on the cpu: rectangles cover pixels by area, and scaled pictures sample as chromium's
// image smoothing settings choose, measured against its output

use super::object::{
    JsObject, ObjectClass, ObjectHandle, ObjectWeak, PRIVATE_PREFIX, Property, Slot, new_object,
};
use super::operations::is_primitive;
use super::realm::{Builder, Native};
use super::typed::{ElementKind, new_typed};
use super::*;
use crate::css::BlendMode;
use crate::dom::Namespace;
use crate::image::Image;
use crate::layout::ImageLayer;
use crate::svg::{Affine, Coverage, IDENTITY, LineCap, LineJoin, Pen, Segment};
use std::cell::Cell;

type Rect4 = (f32, f32, f32, f32);
// a drawImage source's pixels and the width and height script measures it in
type Measured = (Bitmap, (f32, f32));

// a VideoFrame's visible pixels, alpha not multiplied in, and the size it is shown at
pub(super) struct FramePicture {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) display: (u32, u32),
    pub(super) rgba: Vec<u8>,
}

// every method with the length its function reports
const METHODS: &[(&str, u32)] = &[
    ("save", 0),
    ("restore", 0),
    ("scale", 2),
    ("rotate", 1),
    ("translate", 2),
    ("transform", 6),
    ("setTransform", 0),
    ("resetTransform", 0),
    ("getTransform", 0),
    ("beginPath", 0),
    ("closePath", 0),
    ("moveTo", 2),
    ("lineTo", 2),
    ("bezierCurveTo", 6),
    ("quadraticCurveTo", 4),
    ("arc", 5),
    ("ellipse", 7),
    ("rect", 4),
    ("arcTo", 5),
    ("roundRect", 4),
    ("isPointInPath", 2),
    ("isPointInStroke", 2),
    ("fill", 0),
    ("stroke", 0),
    ("strokeRect", 4),
    ("clip", 0),
    ("setLineDash", 1),
    ("getLineDash", 0),
    ("createLinearGradient", 4),
    ("createRadialGradient", 6),
    ("createConicGradient", 3),
    ("createPattern", 2),
    ("fillText", 3),
    ("strokeText", 3),
    ("measureText", 1),
    ("fillRect", 4),
    ("clearRect", 4),
    ("drawImage", 3),
    ("getImageData", 4),
    ("putImageData", 3),
    ("createImageData", 1),
    ("reset", 0),
    ("isContextLost", 0),
    ("getContextAttributes", 0),
];

const ATTRIBUTES: &[&str] = &[
    "fillStyle",
    "strokeStyle",
    "lineWidth",
    "miterLimit",
    "lineCap",
    "lineJoin",
    "lineDashOffset",
    "globalAlpha",
    "globalCompositeOperation",
    "shadowColor",
    "shadowBlur",
    "shadowOffsetX",
    "shadowOffsetY",
    "font",
    "textAlign",
    "textBaseline",
    "direction",
    "imageSmoothingEnabled",
    "imageSmoothingQuality",
    "letterSpacing",
    "wordSpacing",
    "fontKerning",
    "fontStretch",
    "fontVariantCaps",
    "textRendering",
    "lang",
    "filter",
];

#[derive(Clone, Copy, Debug)]
pub(super) enum CanvasMember {
    Call(&'static str),
    Get(&'static str),
    Set(&'static str),
}

// what a context object holds: the canvas it draws on and the drawing state
pub(super) struct Context2d {
    canvas: Value,
    data: CanvasContextHandle,
}

impl Context2d {
    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        tracer.trace_value(&self.canvas);
        self.data.borrow().trace(tracer);
    }
}

// the members both 2d context interfaces share, on each one's own prototype
pub(super) fn define_context_members(build: &Builder, prototype: &ObjectHandle) {
    for &(name, length) in METHODS {
        let function = build.function(Native::Canvas(CanvasMember::Call(name)), name, length);
        prototype.borrow_mut().define(
            name.to_string(),
            Property {
                enumerable: true,
                ..Property::data(Value::Object(function))
            },
        );
    }
    for &name in ["canvas"].iter().chain(ATTRIBUTES) {
        let accessor = |member, label: &str, length| {
            Value::Object(build.function(
                Native::Canvas(member),
                &format!("{label} {name}"),
                length,
            ))
        };
        let get = accessor(CanvasMember::Get(name), "get", 0);
        let set = (name != "canvas").then(|| accessor(CanvasMember::Set(name), "set", 1));
        prototype.borrow_mut().define(
            name.to_string(),
            Property {
                slot: Slot::accessor(Some(get), set),
                enumerable: true,
                writable: false,
                configurable: true,
            },
        );
    }
}

#[derive(Clone, Default)]
pub(super) struct Bitmap {
    pub(super) width: u32,
    pub(super) height: u32,
    // shared with every picture taken of it until either is drawn on
    pub(super) pixels: Rc<Vec<[u8; 4]>>,
}

impl Bitmap {
    pub(super) fn from_raw(width: u32, height: u32, pixels: Vec<[u8; 4]>) -> Self {
        Self {
            width,
            height,
            pixels: Rc::new(pixels),
        }
    }

    fn from_straight_rgba(width: u32, height: u32, rgba: &[u8]) -> Self {
        let mut bitmap = Self::new(width, height);
        let whole = (0.0, 0.0, width as f32, height as f32);
        bitmap.put_image_data(rgba, (width, height), (0, 0), whole);
        bitmap
    }

    fn crop_rect(&self, sx: i64, sy: i64, sw: i64, sh: i64) -> Option<Self> {
        let w = u32::try_from(sw.unsigned_abs()).ok()?;
        let h = u32::try_from(sh.unsigned_abs()).ok()?;
        if w == 0 || h == 0 || crate::image::check_dimensions(w, h).is_err() {
            return None;
        }
        let x0 = if sw < 0 {
            i128::from(sx) + i128::from(sw)
        } else {
            i128::from(sx)
        };
        let y0 = if sh < 0 {
            i128::from(sy) + i128::from(sh)
        } else {
            i128::from(sy)
        };
        let mut out = Self::new(w, h);
        let expected_len = (w as usize).checked_mul(h as usize)?;
        if out.width != w || out.height != h || out.pixels.len() < expected_len {
            return None;
        }
        let src_w = self.width as usize;
        let src_h = self.height as usize;
        if src_w == 0 || src_h == 0 || self.pixels.len() < src_w.saturating_mul(src_h) {
            return Some(out);
        }
        let dy_start = (-y0).clamp(0, i128::from(h)) as u32;
        let dy_end = (i128::from(self.height) - y0).clamp(0, i128::from(h)) as u32;
        let dx_start = (-x0).clamp(0, i128::from(w)) as u32;
        let dx_end = (i128::from(self.width) - x0).clamp(0, i128::from(w)) as u32;
        if dy_start >= dy_end || dx_start >= dx_end {
            return Some(out);
        }
        let copy_len = (dx_end - dx_start) as usize;
        let src_x = (x0 + i128::from(dx_start)) as usize;
        let dst_x = dx_start as usize;
        let dst_w = w as usize;
        for dy in dy_start..dy_end {
            let py = (y0 + i128::from(dy)) as usize;
            let src_row = py * src_w + src_x;
            let dst_row = dy as usize * dst_w + dst_x;
            Rc::make_mut(&mut out.pixels)[dst_row..dst_row + copy_len]
                .copy_from_slice(&self.pixels[src_row..src_row + copy_len]);
        }
        Some(out)
    }

    fn flip_y(&mut self) {
        let w = self.width as usize;
        let h = self.height as usize;
        if w == 0 || h <= 1 || self.pixels.len() < w * h {
            return;
        }
        for y in 0..h / 2 {
            let top = y * w;
            let bot = (h - 1 - y) * w;
            let (first, second) = Rc::make_mut(&mut self.pixels).split_at_mut(bot);
            first[top..top + w].swap_with_slice(&mut second[..w]);
        }
    }

    fn resize_bitmap(&self, target_w: u32, target_h: u32, pixelated: bool) -> Option<Self> {
        if target_w == 0
            || target_h == 0
            || crate::image::check_dimensions(target_w, target_h).is_err()
        {
            return None;
        }
        if target_w == self.width && target_h == self.height {
            return Some(self.clone());
        }
        let sw = self.width as usize;
        let sh = self.height as usize;
        if sw == 0 || sh == 0 || self.pixels.len() < sw.saturating_mul(sh) {
            return None;
        }
        let mut out = Self::new(target_w, target_h);
        let dw = target_w as usize;
        let dh = target_h as usize;
        if out.width != target_w
            || out.height != target_h
            || out.pixels.len() < dw.checked_mul(dh)?
        {
            return None;
        }
        for y in 0..dh {
            let fy = ((y as f64 + 0.5) * sh as f64 / dh as f64) - 0.5;
            for x in 0..dw {
                let fx = ((x as f64 + 0.5) * sw as f64 / dw as f64) - 0.5;
                if pixelated {
                    let sx = (fx.round().clamp(0.0, (sw - 1) as f64)) as usize;
                    let sy = (fy.round().clamp(0.0, (sh - 1) as f64)) as usize;
                    Rc::make_mut(&mut out.pixels)[y * dw + x] = self.pixels[sy * sw + sx];
                } else {
                    let x0 = fx.floor().clamp(0.0, (sw - 1) as f64) as usize;
                    let y0 = fy.floor().clamp(0.0, (sh - 1) as f64) as usize;
                    let x1 = (x0 + 1).min(sw - 1);
                    let y1 = (y0 + 1).min(sh - 1);
                    let tx = (fx - x0 as f64).clamp(0.0, 1.0);
                    let ty = (fy - y0 as f64).clamp(0.0, 1.0);
                    let p00 = self.pixels[y0 * sw + x0];
                    let p10 = self.pixels[y0 * sw + x1];
                    let p01 = self.pixels[y1 * sw + x0];
                    let p11 = self.pixels[y1 * sw + x1];
                    let mut px = [0u8; 4];
                    for c in 0..4 {
                        let top = f64::from(p00[c]) * (1.0 - tx) + f64::from(p10[c]) * tx;
                        let bot = f64::from(p01[c]) * (1.0 - tx) + f64::from(p11[c]) * tx;
                        px[c] = (top * (1.0 - ty) + bot * ty).round().clamp(0.0, 255.0) as u8;
                    }
                    Rc::make_mut(&mut out.pixels)[y * dw + x] = px;
                }
            }
        }
        Some(out)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Smoothing {
    Low,
    Medium,
    High,
}

impl Smoothing {
    fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

// how drawImage samples its source, as chromium picks it from the smoothing settings and
// whether the draw is a strict upscale
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sampling {
    Nearest,
    // skia's legacy bilinear: 16.16 fixed point positions with four bits of subpixel
    FixedBilinear,
    Bilinear,
    // linear between bilinear samples of the two mip levels around this level
    Mipmapped(f32),
    Mitchell,
}

// a gradient a context made: its line or its two circles in the user space of whatever
// later paints with it, and the stops script adds
pub(super) struct Gradient {
    // the start point and radius, then the end point and radius; a line has no radii, and a
    // conic gradient keeps its centre and start angle in the first
    from: (f32, f32, f32),
    to: (f32, f32, f32),
    shape: Shape,
    stops: Vec<(f32, Color)>,
}

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Linear,
    Radial,
    Conic,
}

// a CanvasPattern: the picture with alpha multiplied in, which axes repeat, and the matrix
// setTransform gave from pattern space to the user space of what paints with it
pub(super) struct Pattern {
    bitmap: Bitmap,
    repeat: (bool, bool),
    transform: Cell<[f32; 6]>,
    tainted: bool,
}

pub(super) type PatternHandle = Rc<Pattern>;

impl Pattern {
    // the pixel the pattern puts at a point of user space, alpha already multiplied in,
    // filtered between its four nearest texels when smoothing is on; transparent past the
    // picture along an axis that does not repeat
    fn pixel_at(&self, point: (f32, f32), smooth: bool) -> Option<[u8; 4]> {
        let (width, height) = (self.bitmap.width as i64, self.bitmap.height as i64);
        if width == 0 || height == 0 {
            return None;
        }
        let (x, y) = crate::svg::map(crate::svg::invert(self.transform.get())?, point);
        let place = |at: i64, size: i64, repeat: bool| -> Option<i64> {
            if repeat {
                Some(at.rem_euclid(size))
            } else {
                (0..size).contains(&at).then_some(at)
            }
        };
        let texel = |column: i64, row: i64| -> Option<[u8; 4]> {
            let column = place(column, width, self.repeat.0)?;
            let row = place(row, height, self.repeat.1)?;
            Some(self.bitmap.pixels[(row * width + column) as usize])
        };
        if !smooth {
            return texel(x.floor() as i64, y.floor() as i64);
        }
        // skia's legacy bilinear, as drawImage samples: 16.16 fixed point with four bits of
        // subpixel weight
        let (fixed_x, fixed_y) = (Bitmap::fixed(x) - (1 << 15), Bitmap::fixed(y) - (1 << 15));
        let (left, top) = (fixed_x >> 16, fixed_y >> 16);
        let (sub_x, sub_y) = (((fixed_x >> 12) & 15) as u32, ((fixed_y >> 12) & 15) as u32);
        let corners = [
            (texel(left, top), (16 - sub_x) * (16 - sub_y)),
            (texel(left + 1, top), sub_x * (16 - sub_y)),
            (texel(left, top + 1), (16 - sub_x) * sub_y),
            (texel(left + 1, top + 1), sub_x * sub_y),
        ];
        if corners.iter().all(|(found, _)| found.is_none()) {
            return None;
        }
        Some(std::array::from_fn(|channel| {
            let total: u32 = corners
                .iter()
                .map(|(found, weight)| u32::from(found.unwrap_or([0; 4])[channel]) * weight)
                .sum();
            (total >> 8) as u8
        }))
    }
}

pub(super) type GradientHandle = Rc<RefCell<Gradient>>;

impl Gradient {
    // the colour at a point, none where a radial gradient reaches no circle or there are no
    // stops; channels are mixed as they stand, not premultiplied, as canvas gradients are
    fn color_at(&self, point: (f32, f32)) -> Option<Color> {
        let (first, last) = (self.stops.first()?, self.stops.last()?);
        let (dx, dy) = (self.to.0 - self.from.0, self.to.1 - self.from.1);
        let (px, py) = (point.0 - self.from.0, point.1 - self.from.1);
        let at = if self.shape == Shape::Conic {
            // the angle from the start angle, clockwise as the y axis runs down, in (0, 1] so
            // the seam itself takes the last stop as skia's sweep does
            let turn = (py.atan2(px) - self.from.2) / std::f32::consts::TAU;
            turn - turn.ceil() + 1.0
        } else if self.shape == Shape::Radial {
            // the largest t whose circle, between the two, passes through the point
            let dr = self.to.2 - self.from.2;
            let a = dx * dx + dy * dy - dr * dr;
            let b = px * dx + py * dy + self.from.2 * dr;
            let c = px * px + py * py - self.from.2 * self.from.2;
            // the circle through the point with the larger t, among those of a radius that
            // is not negative
            let grows = |t: f32| self.from.2 + t * dr >= 0.0;
            if a.abs() < 1e-6 {
                (b.abs() > 1e-6)
                    .then_some(c / (2.0 * b))
                    .filter(|&t| grows(t))?
            } else {
                let root = b * b - a * c;
                if root < 0.0 {
                    return None;
                }
                let (one, other) = ((b + root.sqrt()) / a, (b - root.sqrt()) / a);
                [one.max(other), one.min(other)]
                    .into_iter()
                    .find(|&t| grows(t))?
            }
        } else {
            let length = dx * dx + dy * dy;
            if length <= 0.0 {
                return None;
            }
            (px * dx + py * dy) / length
        };
        if at <= first.0 {
            return Some(first.1);
        }
        if at >= last.0 {
            return Some(last.1);
        }
        let after = self.stops.iter().position(|stop| stop.0 > at)?;
        let (low, high) = (self.stops[after - 1], self.stops[after]);
        let share = (at - low.0) / (high.0 - low.0);
        let mix = |from: u8, to: u8| {
            (f32::from(from) + (f32::from(to) - f32::from(from)) * share).round() as u8
        };
        Some(Color {
            red: mix(low.1.red, high.1.red),
            green: mix(low.1.green, high.1.green),
            blue: mix(low.1.blue, high.1.blue),
            alpha: mix(low.1.alpha, high.1.alpha),
        })
    }
}

// what a fill or a stroke takes its colour from
#[derive(Clone)]
enum Paint {
    Color(Color),
    // the gradient or pattern, and the object script holds it by
    Gradient(GradientHandle, Value),
    Pattern(PatternHandle, Value),
}

// how what is drawn meets what is there
impl Paint {
    fn pixel_at(&self, point: (f32, f32), smooth: bool) -> Option<[u8; 4]> {
        match self {
            Paint::Color(color) => Some(premultiply([
                color.red,
                color.green,
                color.blue,
                color.alpha,
            ])),
            Paint::Gradient(gradient, _) => gradient
                .borrow()
                .color_at(point)
                .map(|color| premultiply([color.red, color.green, color.blue, color.alpha])),
            Paint::Pattern(pattern, _) => pattern.pixel_at(point, smooth),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Composite {
    SourceOver,
    SourceIn,
    SourceOut,
    SourceAtop,
    DestinationOver,
    DestinationIn,
    DestinationOut,
    DestinationAtop,
    Lighter,
    Copy,
    Xor,
    Blend(BlendMode),
}

impl Composite {
    const NAMES: &[(&str, Self)] = &[
        ("source-over", Self::SourceOver),
        ("source-in", Self::SourceIn),
        ("source-out", Self::SourceOut),
        ("source-atop", Self::SourceAtop),
        ("destination-over", Self::DestinationOver),
        ("destination-in", Self::DestinationIn),
        ("destination-out", Self::DestinationOut),
        ("destination-atop", Self::DestinationAtop),
        ("lighter", Self::Lighter),
        ("copy", Self::Copy),
        ("xor", Self::Xor),
        ("multiply", Self::Blend(BlendMode::Multiply)),
        ("screen", Self::Blend(BlendMode::Screen)),
        ("overlay", Self::Blend(BlendMode::Overlay)),
        ("darken", Self::Blend(BlendMode::Darken)),
        ("lighten", Self::Blend(BlendMode::Lighten)),
        ("color-dodge", Self::Blend(BlendMode::ColorDodge)),
        ("color-burn", Self::Blend(BlendMode::ColorBurn)),
        ("hard-light", Self::Blend(BlendMode::HardLight)),
        ("soft-light", Self::Blend(BlendMode::SoftLight)),
        ("difference", Self::Blend(BlendMode::Difference)),
        ("exclusion", Self::Blend(BlendMode::Exclusion)),
        ("hue", Self::Blend(BlendMode::Hue)),
        ("saturation", Self::Blend(BlendMode::Saturation)),
        ("color", Self::Blend(BlendMode::Color)),
        ("luminosity", Self::Blend(BlendMode::Luminosity)),
    ];

    // whether a pixel the shape leaves alone is drawn on too, as by a clear source
    fn reaches_everywhere(self) -> bool {
        matches!(
            self,
            Self::SourceIn
                | Self::SourceOut
                | Self::DestinationIn
                | Self::DestinationAtop
                | Self::Copy
        )
    }

    // a premultiplied source onto a premultiplied pixel
    fn blend(self, source: [u8; 4], pixel: &mut [u8; 4]) {
        let unit = |pixel: [u8; 4]| pixel.map(|channel| f32::from(channel) / 255.0);
        let (from, onto) = (unit(source), unit(*pixel));
        let (sa, ba) = (from[3], onto[3]);
        // how much of the source and of what is there stays
        let (keep, stay) = match self {
            Self::SourceOver => return source_over(pixel, source),
            Self::Blend(mode) => {
                let pixel = std::slice::from_mut(pixel);
                return crate::mix::mix_row(pixel, &[source], (None, 1.0), mode);
            }
            Self::SourceIn => (ba, 0.0),
            Self::SourceOut => (1.0 - ba, 0.0),
            Self::SourceAtop => (ba, 1.0 - sa),
            Self::DestinationOver => (1.0 - ba, 1.0),
            Self::DestinationIn => (0.0, sa),
            Self::DestinationOut => (0.0, 1.0 - sa),
            Self::DestinationAtop => (1.0 - ba, sa),
            Self::Lighter => (1.0, 1.0),
            Self::Copy => (1.0, 0.0),
            Self::Xor => (1.0 - ba, 1.0 - sa),
        };
        *pixel = std::array::from_fn(|channel| {
            let value = from[channel] * keep + onto[channel] * stay;
            (value.min(1.0) * 255.0).round() as u8
        });
    }
}

const DEFAULT_FONT: &str = "10px sans-serif";

// the value of an enumerated attribute among those it takes, which a setter keeps
fn keyword(value: &str, known: &[&'static str]) -> Option<&'static str> {
    known.iter().copied().find(|name| *name == value)
}

// how much of each pixel in a box of the bitmap drawing may reach, row by row; outside the
// box it is none
struct Clip {
    values: Vec<u8>,
    columns: std::ops::Range<usize>,
    rows: std::ops::Range<usize>,
}

impl Clip {
    fn at(&self, column: usize, row: usize) -> u8 {
        if self.columns.contains(&column) && self.rows.contains(&row) {
            let across = self.columns.len();
            self.values[(row - self.rows.start) * across + column - self.columns.start]
        } else {
            0
        }
    }
}

// calls paint with each covered pixel, its place on the bitmap and how much of it is covered
fn each_covered(coverage: &Coverage, mut paint: impl FnMut(usize, usize, u8)) {
    const STEP: usize = 32;
    if coverage.width == 0 {
        return;
    }
    let left = coverage.left as usize;
    for (y, row) in (coverage.top as usize..).zip(coverage.values.chunks_exact(coverage.width)) {
        for (from, values) in (left..).step_by(STEP).zip(row.chunks(STEP)) {
            // most of a line's box is empty
            if values.iter().fold(0, |any, value| any | value) == 0 {
                continue;
            }
            for (x, &value) in (from..).zip(values) {
                if value != 0 {
                    paint(x, y, value);
                }
            }
        }
    }
}

// the same with the pixels that follow one another covered alike, and how many they are
fn for_runs(coverage: &Coverage, mut paint: impl FnMut(usize, usize, usize, u8)) {
    if coverage.width == 0 {
        return;
    }
    let left = coverage.left as usize;
    for (y, row) in (coverage.top as usize..).zip(coverage.values.chunks_exact(coverage.width)) {
        let mut rest = row;
        while let Some(&value) = rest.first() {
            let eights = (rest.as_chunks::<8>().0.iter())
                .take_while(|eight| u64::from_ne_bytes(**eight) == u64::from_ne_bytes([value; 8]));
            let sure = eights.count() * 8;
            let more = rest[sure..].iter().take_while(|next| **next == value);
            let count = sure + more.count();
            if value != 0 {
                paint(left + row.len() - rest.len(), y, count, value);
            }
            rest = &rest[count..];
        }
    }
}

// how much of a covered pixel to paint once the global alpha and the clip have thinned it
fn thinned(value: u8, alpha: f32, clip: Option<&Clip>, (x, y): (usize, usize)) -> u32 {
    match clip {
        Some(clip) => {
            let reach = f32::from(clip.at(x, y));
            crate::font::nearest(f32::from(value) * alpha * reach / 255.0)
        }
        None if alpha == 1.0 => u32::from(value),
        None => crate::font::nearest(f32::from(value) * alpha),
    }
}

// the drawing state save pushes and restore pops
#[derive(Clone)]
struct DrawState {
    // user space to the bitmap's pixels
    transform: Affine,
    fill_style: Paint,
    stroke_style: Paint,
    line_width: f32,
    cap: LineCap,
    join: LineJoin,
    miter_limit: f32,
    dash: Vec<f32>,
    dash_offset: f32,
    alpha: f32,
    composite: Composite,
    // the font as script gave it, and its size in pixels, families and face
    font: (Rc<str>, f32, crate::font::FontStack, crate::font::FontStyle),
    text_align: &'static str,
    text_baseline: &'static str,
    direction: &'static str,
    // the spacing after each character and after each space, as script gave it and in pixels
    letter_spacing: (Rc<str>, f32),
    word_spacing: (Rc<str>, f32),
    font_kerning: &'static str,
    font_stretch: &'static str,
    font_variant_caps: &'static str,
    text_rendering: &'static str,
    lang: Rc<str>,
    // the filter as script gave it, and its functions in pixels
    filter: (Rc<str>, Rc<[crate::filter::Filter]>),
    // how much of each pixel of the bitmap drawing may reach, out of 255; none is all of it
    clip: Option<Rc<Clip>>,
    // the shadow a shape casts: its colour, how far it blurs and where it falls, in pixels of
    // the bitmap whatever the transform
    shadow_color: Color,
    shadow_blur: f32,
    shadow_offset: (f32, f32),
}

impl Default for DrawState {
    fn default() -> Self {
        Self {
            transform: IDENTITY,
            fill_style: Paint::Color(Color::BLACK),
            stroke_style: Paint::Color(Color::BLACK),
            line_width: 1.0,
            cap: LineCap::Butt,
            join: LineJoin::Miter,
            miter_limit: 10.0,
            dash: Vec::new(),
            dash_offset: 0.0,
            alpha: 1.0,
            composite: Composite::SourceOver,
            font: crate::css::canvas_font(DEFAULT_FONT).map_or(
                (
                    DEFAULT_FONT.into(),
                    10.0,
                    Default::default(),
                    crate::font::FontStyle::NORMAL,
                ),
                |(size, stack, style)| (DEFAULT_FONT.into(), size, stack, style),
            ),
            text_align: "start",
            text_baseline: "alphabetic",
            direction: "inherit",
            letter_spacing: ("0px".into(), 0.0),
            word_spacing: ("0px".into(), 0.0),
            font_kerning: "auto",
            font_stretch: "normal",
            font_variant_caps: "normal",
            text_rendering: "auto",
            lang: "inherit".into(),
            filter: ("none".into(), Rc::from(Vec::new())),
            clip: None,
            shadow_color: Color::transparent(),
            shadow_blur: 0.0,
            shadow_offset: (0.0, 0.0),
        }
    }
}

// the inverse of a transform, none when it flattens the plane
fn inverse(matrix: Affine) -> Option<Affine> {
    let [a, b, c, d, e, f] = matrix;
    let determinant = a * d - b * c;
    (determinant.is_finite() && determinant.abs() > f32::EPSILON).then_some([
        d / determinant,
        -b / determinant,
        -c / determinant,
        a / determinant,
        (c * f - d * e) / determinant,
        (b * e - a * f) / determinant,
    ])
}

fn map_segment(matrix: Affine, segment: Segment) -> Segment {
    let at = |point| crate::svg::map(matrix, point);
    match segment {
        Segment::Move(point) => Segment::Move(at(point)),
        Segment::Line(point) => Segment::Line(at(point)),
        Segment::Cubic(first, second, end) => Segment::Cubic(at(first), at(second), at(end)),
        Segment::Close => Segment::Close,
    }
}

// an arc of an ellipse as cubics, a quarter turn at most in each, from its start point on;
// the sweep is what the canvas arc rules leave of the two angles
fn arc_points(
    center: (f32, f32),
    radii: (f32, f32),
    rotation: f32,
    (start, end): (f32, f32),
    counterclockwise: bool,
) -> ((f32, f32), Vec<Segment>) {
    let turn = std::f32::consts::TAU;
    let sweep = if counterclockwise {
        if start - end >= turn {
            -turn
        } else {
            -(start - end).rem_euclid(turn)
        }
    } else if end - start >= turn {
        turn
    } else {
        (end - start).rem_euclid(turn)
    };
    let (sin, cos) = rotation.sin_cos();
    let place = |x: f32, y: f32| {
        let (x, y) = (x * radii.0, y * radii.1);
        (center.0 + x * cos - y * sin, center.1 + x * sin + y * cos)
    };
    let pieces = (sweep.abs() / std::f32::consts::FRAC_PI_2).ceil().max(1.0);
    let step = sweep / pieces;
    let reach = 4.0 / 3.0 * (step / 4.0).tan();
    let mut cubics = Vec::new();
    for piece in 0..pieces as usize {
        let (from, to) = (
            start + step * piece as f32,
            start + step * (piece + 1) as f32,
        );
        let ((from_sin, from_cos), (to_sin, to_cos)) = (from.sin_cos(), to.sin_cos());
        cubics.push(Segment::Cubic(
            place(from_cos - reach * from_sin, from_sin + reach * from_cos),
            place(to_cos + reach * to_sin, to_sin - reach * to_cos),
            place(to_cos, to_sin),
        ));
    }
    (place(start.cos(), start.sin()), cubics)
}

// a picture for a WebGL upload: width, height and straight-alpha pixels from the top row
pub(super) type TexturePixels = (u32, u32, Vec<[u8; 4]>);

// an ImageBitmap's pixels, gone once it is closed, and whether they came from another origin
pub(crate) struct HeldBitmap {
    pub(super) pixels: RefCell<Option<Bitmap>>,
    pub(super) tainted: bool,
}

pub(crate) type ImageBitmapHandle = Rc<HeldBitmap>;

impl HeldBitmap {
    pub(super) fn readable(bitmap: Bitmap) -> ImageBitmapHandle {
        Rc::new(Self {
            pixels: RefCell::new(Some(bitmap)),
            tainted: false,
        })
    }
}

// what a canvas with a "bitmaprenderer" context shows
pub(super) struct BitmapRenderer {
    object: ObjectWeak,
    alpha: bool,
    shown: Option<Arc<Image>>,
    tainted: bool,
}

pub(super) struct CanvasContextData {
    node: NodeId,
    state: DrawState,
    saved: Vec<DrawState>,
    // the current path, already in the bitmap's pixels
    path: Vec<Segment>,
    // where the path's pen is and where its subpath began, in the bitmap's pixels
    pen: Option<((f32, f32), (f32, f32))>,
    smoothing_enabled: bool,
    smoothing_quality: Smoothing,
    bitmap: Bitmap,
    // the bitmap as paint reads it, rebuilt after the next change
    // the picture of it since it was last drawn on, with plain colors and with those multiplied by
    // alpha
    snapshots: [Option<std::sync::Arc<Image>>; 2],
    // pixels of another origin were drawn in without cors, so script may not read any back
    tainted: bool,
    // the object script holds the context by
    object: Option<ObjectWeak>,
    // what the first getContext call asked for
    settings: Settings,
}

#[derive(Clone)]
struct Settings {
    alpha: bool,
    color_space: &'static str,
    desynchronized: bool,
    will_read_frequently: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            alpha: true,
            color_space: "srgb",
            desynchronized: false,
            will_read_frequently: false,
        }
    }
}

// where a "bitmaprenderer" context object keeps its canvas
fn renderer_canvas_key() -> String {
    format!("{PRIVATE_PREFIX}canvas")
}

impl CanvasContextData {
    fn present(&mut self, premultiplied: bool) -> Option<Arc<Image>> {
        if self.bitmap.pixels.is_empty() {
            return None;
        }
        let kept = usize::from(premultiplied);
        if self.snapshots[kept].is_none() {
            self.snapshots[kept] = Some(Arc::new(self.shown().to_image(premultiplied)));
        }
        self.snapshots[kept].clone()
    }

    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        for state in self.saved.iter().chain([&self.state]) {
            for paint in [&state.fill_style, &state.stroke_style] {
                if let Paint::Gradient(_, object) | Paint::Pattern(_, object) = paint {
                    tracer.trace_value(object);
                }
            }
        }
    }
}

fn mul255(a: u32, b: u32) -> u32 {
    let product = a * b + 128;
    (product + (product >> 8)) >> 8
}

fn premultiply([red, green, blue, alpha]: [u8; 4]) -> [u8; 4] {
    let scale = |channel: u8| mul255(channel.into(), alpha.into()) as u8;
    [scale(red), scale(green), scale(blue), alpha]
}

// chromium's unpremultiply, skia's raster pipeline in float32: each channel over 255 times the
// reciprocal of alpha over 255, back to bytes rounding half to even; it matches every value
// getImageData returns in Edge, and premultiplying again gives back the same pixel
fn unpremultiply([red, green, blue, alpha]: [u8; 4]) -> [u8; 4] {
    if alpha == 0 {
        return [0; 4];
    }
    let inverse = (1.0_f64 / 255.0) as f32;
    let reciprocal = 1.0 / (f32::from(alpha) * inverse);
    let scale = |channel: u8| {
        ((f32::from(channel) * inverse * reciprocal) * 255.0)
            .round_ties_even()
            .min(255.0) as u8
    };
    [scale(red), scale(green), scale(blue), alpha]
}

fn scale(pixel: [u8; 4], amount: u32) -> [u8; 4] {
    pixel.map(|channel| mul255(channel.into(), amount) as u8)
}

// lays one premultiplied color over a run of pixels
fn lay_color(run: &mut [[u8; 4]], color: [u8; 4]) {
    if color[3] == 255 {
        return run.fill(color);
    }
    if color == [0; 4] {
        return;
    }
    let inverse = 255 - u16::from(color[3]);
    let mut across = [0; 16];
    for (at, channel) in across.iter_mut().enumerate() {
        *channel = color[at % 4];
    }
    let (fours, rest) = run.as_flattened_mut().as_chunks_mut::<16>();
    for four in fours {
        // as mul255 has it, in the sixteen bits that a product takes at most
        let mut products = [0_u16; 16];
        for at in 0..16 {
            products[at] = u16::from(four[at]) * inverse + 128;
        }
        for at in 0..16 {
            let part = (products[at] + (products[at] >> 8)) >> 8;
            four[at] = (part as u8).saturating_add(across[at]);
        }
    }
    for pixel in rest.as_chunks_mut::<4>().0 {
        source_over(pixel, color);
    }
}

fn source_over(pixel: &mut [u8; 4], source: [u8; 4]) {
    let inverse = 255 - u32::from(source[3]);
    for (channel, source) in pixel.iter_mut().zip(source) {
        *channel = (u32::from(source) + mul255((*channel).into(), inverse)).min(255) as u8;
    }
}

// the share of the pixel starting at `pixel` that the span from start to end covers
fn overlap(start: f32, end: f32, pixel: i64) -> f32 {
    (end.min(pixel as f32 + 1.0) - start.max(pixel as f32)).max(0.0)
}

// a rectangle with its width and height made positive, as the canvas methods take them
fn normalized((x, y, width, height): Rect4) -> Rect4 {
    (
        x.min(x + width),
        y.min(y + height),
        width.abs(),
        height.abs(),
    )
}

impl CanvasContextData {
    fn new(node: NodeId, width: u32, height: u32) -> Self {
        Self {
            node,
            state: DrawState::default(),
            saved: Vec::new(),
            path: Vec::new(),
            pen: None,
            smoothing_enabled: true,
            smoothing_quality: Smoothing::Low,
            bitmap: Bitmap::new(width, height),
            snapshots: Default::default(),
            tainted: false,
            object: None,
            settings: Settings::default(),
        }
    }

    // the bitmap as anything outside the context sees it: a canvas without alpha shows its
    // pixels over opaque black, which leaves premultiplied colour as it is
    fn shown(&self) -> std::borrow::Cow<'_, Bitmap> {
        if self.settings.alpha {
            return std::borrow::Cow::Borrowed(&self.bitmap);
        }
        let mut bitmap = self.bitmap.clone();
        bitmap.make_opaque();
        std::borrow::Cow::Owned(bitmap)
    }

    // a point of user space where the transform puts it now
    fn place(&self, point: (f32, f32)) -> (f32, f32) {
        crate::svg::map(self.state.transform, point)
    }

    fn move_to(&mut self, point: (f32, f32)) {
        let point = self.place(point);
        self.path.push(Segment::Move(point));
        self.pen = Some((point, point));
    }

    // a line to the point, or the start of a subpath at it when the path has none
    fn line_to(&mut self, point: (f32, f32)) {
        let placed = self.place(point);
        match self.pen {
            None => self.move_to(point),
            Some((_, start)) => {
                self.path.push(Segment::Line(placed));
                self.pen = Some((placed, start));
            }
        }
    }

    fn cubic_to(&mut self, first: (f32, f32), second: (f32, f32), end: (f32, f32)) {
        if self.pen.is_none() {
            self.move_to(first);
        }
        let (first, second, end) = (self.place(first), self.place(second), self.place(end));
        self.path.push(Segment::Cubic(first, second, end));
        self.pen = self.pen.map(|(_, start)| (end, start));
    }

    // a quadratic curve is the cubic whose controls sit two thirds of the way to its own
    fn quadratic_to(&mut self, control: (f32, f32), end: (f32, f32)) {
        if self.pen.is_none() {
            self.move_to(control);
        }
        let (control, end) = (self.place(control), self.place(end));
        let Some((from, start)) = self.pen else {
            return;
        };
        let toward = |point: (f32, f32)| {
            (
                point.0 + (control.0 - point.0) * 2.0 / 3.0,
                point.1 + (control.1 - point.1) * 2.0 / 3.0,
            )
        };
        self.path
            .push(Segment::Cubic(toward(from), toward(end), end));
        self.pen = Some((end, start));
    }

    fn close_path(&mut self) {
        if let Some((_, start)) = self.pen {
            self.path.push(Segment::Close);
            self.pen = Some((start, start));
        }
    }

    fn rect(&mut self, (x, y, width, height): Rect4) {
        self.move_to((x, y));
        self.line_to((x + width, y));
        self.line_to((x + width, y + height));
        self.line_to((x, y + height));
        self.close_path();
    }

    fn arc(
        &mut self,
        center: (f32, f32),
        radii: (f32, f32),
        rotation: f32,
        angles: (f32, f32),
        counterclockwise: bool,
    ) {
        let (start, cubics) = arc_points(center, radii, rotation, angles, counterclockwise);
        self.line_to(start);
        for cubic in cubics {
            if let Segment::Cubic(first, second, end) = cubic {
                self.cubic_to(first, second, end);
            }
        }
    }

    // a line toward the corner at the first point, rounded into the line toward the second
    fn arc_to(&mut self, corner: (f32, f32), toward: (f32, f32), radius: f32) {
        let Some((pen, _)) = self.pen else {
            self.move_to(corner);
            return;
        };
        let Some(back) = inverse(self.state.transform) else {
            return;
        };
        let from = crate::svg::map(back, pen);
        let (first, second) = (
            (from.0 - corner.0, from.1 - corner.1),
            (toward.0 - corner.0, toward.1 - corner.1),
        );
        let cross = first.0 * second.1 - first.1 * second.0;
        let (first_length, second_length) = (first.0.hypot(first.1), second.0.hypot(second.1));
        if radius == 0.0 || first_length == 0.0 || second_length == 0.0 || cross.abs() < 1e-6 {
            self.line_to(corner);
            return;
        }
        let (first, second) = (
            (first.0 / first_length, first.1 / first_length),
            (second.0 / second_length, second.1 / second_length),
        );
        let angle = (first.0 * second.0 + first.1 * second.1)
            .clamp(-1.0, 1.0)
            .acos();
        let reach = radius / (angle / 2.0).tan();
        let bisector = (first.0 + second.0, first.1 + second.1);
        let bisector_length = bisector.0.hypot(bisector.1);
        let middle = radius / (angle / 2.0).sin();
        let center = (
            corner.0 + bisector.0 / bisector_length * middle,
            corner.1 + bisector.1 / bisector_length * middle,
        );
        let start = (corner.0 + first.0 * reach, corner.1 + first.1 * reach);
        let end = (corner.0 + second.0 * reach, corner.1 + second.1 * reach);
        let angles = (
            (start.1 - center.1).atan2(start.0 - center.0),
            (end.1 - center.1).atan2(end.0 - center.0),
        );
        self.arc(center, (radius, radius), 0.0, angles, cross > 0.0);
    }

    // a rectangle with rounded corners, radii shrunk together where they would overlap
    fn round_rect(
        &mut self,
        (mut x, mut y, mut width, mut height): Rect4,
        mut radii: [(f32, f32); 4],
    ) {
        if width < 0.0 {
            x += width;
            width = -width;
            radii = [radii[1], radii[0], radii[3], radii[2]];
        }
        if height < 0.0 {
            y += height;
            height = -height;
            radii = [radii[3], radii[2], radii[1], radii[0]];
        }
        let [top_left, top_right, bottom_right, bottom_left] = radii;
        let fit = [
            width / (top_left.0 + top_right.0),
            width / (bottom_left.0 + bottom_right.0),
            height / (top_left.1 + bottom_left.1),
            height / (top_right.1 + bottom_right.1),
        ]
        .into_iter()
        .filter(|scale| scale.is_finite())
        .fold(1.0_f32, f32::min);
        let [top_left, top_right, bottom_right, bottom_left] =
            [top_left, top_right, bottom_right, bottom_left].map(|(rx, ry)| (rx * fit, ry * fit));
        let quarter = std::f32::consts::FRAC_PI_2;
        let corner = |context: &mut Self,
                      center: (f32, f32),
                      radii: (f32, f32),
                      from: f32,
                      point: (f32, f32)| {
            if radii.0 > 0.0 && radii.1 > 0.0 {
                context.arc(center, radii, 0.0, (from, from + quarter), false);
            } else {
                context.line_to(point);
            }
        };
        self.move_to((x + top_left.0, y));
        self.line_to((x + width - top_right.0, y));
        corner(
            self,
            (x + width - top_right.0, y + top_right.1),
            top_right,
            -quarter,
            (x + width, y),
        );
        self.line_to((x + width, y + height - bottom_right.1));
        corner(
            self,
            (x + width - bottom_right.0, y + height - bottom_right.1),
            bottom_right,
            0.0,
            (x + width, y + height),
        );
        self.line_to((x + bottom_left.0, y + height));
        corner(
            self,
            (x + bottom_left.0, y + height - bottom_left.1),
            bottom_left,
            quarter,
            (x, y + height),
        );
        self.line_to((x, y + top_left.1));
        corner(
            self,
            (x + top_left.0, y + top_left.1),
            top_left,
            2.0 * quarter,
            (x, y),
        );
        self.close_path();
        self.move_to((x, y));
    }

    fn replay(&mut self, ops: &[super::path2d::PathOp]) {
        use super::path2d::PathOp;
        for op in ops {
            match op {
                PathOp::Move(point) => self.move_to(*point),
                PathOp::Line(point) => self.line_to(*point),
                PathOp::Cubic(first, second, end) => self.cubic_to(*first, *second, *end),
                PathOp::Quadratic(control, end) => self.quadratic_to(*control, *end),
                PathOp::Close => self.close_path(),
                PathOp::Rect(rect) => self.rect(*rect),
                PathOp::Arc(center, radii, rotation, angles, counterclockwise) => {
                    self.arc(*center, *radii, *rotation, *angles, *counterclockwise)
                }
                PathOp::ArcTo(corner, toward, radius) => self.arc_to(*corner, *toward, *radius),
                PathOp::RoundRect(rect, radii) => self.round_rect(*rect, *radii),
                PathOp::Transformed(matrix, ops) => {
                    let saved = self.state.transform;
                    self.state.transform = crate::svg::multiply(saved, *matrix);
                    self.replay(ops);
                    self.state.transform = saved;
                }
            }
        }
    }

    // a Path2D as a path in the bitmap's pixels under the transform in force, the current
    // path untouched
    fn path_from(&mut self, ops: &[super::path2d::PathOp]) -> Vec<Segment> {
        let (path, pen) = (std::mem::take(&mut self.path), self.pen.take());
        self.replay(ops);
        let made = std::mem::replace(&mut self.path, path);
        self.pen = pen;
        made
    }

    // whether a point of the bitmap lies inside the path, or under its stroke
    fn hit(&self, path: &[Segment], point: (f32, f32), even_odd: bool, stroke: bool) -> bool {
        let (width, height) = self.size();
        if !(point.0 >= 0.0 && point.1 >= 0.0 && point.0 < width as f32 && point.1 < height as f32)
        {
            return false;
        }
        let coverage = if stroke {
            let Some(back) = inverse(self.state.transform) else {
                return false;
            };
            let user = path
                .iter()
                .map(|&segment| map_segment(back, segment))
                .collect::<Vec<_>>();
            let pen = Pen {
                width: self.state.line_width,
                cap: self.state.cap,
                join: self.state.join,
                miter_limit: self.state.miter_limit,
                dash: &self.state.dash,
                dash_offset: self.state.dash_offset,
            };
            crate::svg::path_coverage(&user, self.state.transform, Some(pen), false, self.size())
        } else {
            crate::svg::path_coverage(path, IDENTITY, None, even_odd, self.size())
        };
        let Some(coverage) = coverage else {
            return false;
        };
        let (x, y) = (
            point.0 as i64 - i64::from(coverage.left),
            point.1 as i64 - i64::from(coverage.top),
        );
        if x < 0 || y < 0 || x as usize >= coverage.width {
            return false;
        }
        coverage
            .values
            .get(y as usize * coverage.width + x as usize)
            .is_some_and(|&value| value >= 128)
    }

    // a shape and the shadow it casts beneath it
    fn paint(&mut self, coverage: Option<Coverage>, paint: &Paint) {
        if let Some(coverage) = &coverage {
            self.cast_shadow(coverage, paint);
        }
        self.lay(coverage, paint);
    }

    // with a filter in force, drawing goes to a clear layer of its own in the plain state,
    // which the filter runs over before it composites with the state's alpha, mode, clip and
    // shadow; the layer reaches past the canvas as far as the filter reads, so what is drawn
    // beyond the edge still blurs in, and the transform moves to match. A drawing works out
    // its coverage after this. None without a filter
    fn begin_filter(&mut self) -> Option<(Bitmap, DrawState)> {
        if self.state.filter.1.is_empty() {
            return None;
        }
        let reach = crate::filter::reach(&self.state.filter.1).ceil() as u32;
        let (width, height) = self.size();
        let (width, height) = (width + 2 * reach, height + 2 * reach);
        let saved = self.state.clone();
        let state = &mut self.state;
        state.transform[4] += reach as f32;
        state.transform[5] += reach as f32;
        state.alpha = 1.0;
        state.composite = Composite::SourceOver;
        state.clip = None;
        state.shadow_color = Color::transparent();
        state.filter.1 = Rc::from(Vec::new());
        let bitmap = std::mem::replace(&mut self.bitmap, Bitmap::new(width, height));
        Some((bitmap, saved))
    }

    fn end_filter(&mut self, filtered: Option<(Bitmap, DrawState)>) {
        let Some((bitmap, state)) = filtered else {
            return;
        };
        let mut layer = std::mem::replace(&mut self.bitmap, bitmap);
        let filters = state.filter.1.clone();
        self.state = state;
        let size = (layer.width as usize, layer.height as usize);
        let pixels = Rc::make_mut(&mut layer.pixels).as_flattened_mut();
        let surface = crate::filter::Surface {
            pixels,
            size,
            scale: 1.0,
            mirrored: false,
            corner: (0, 0),
            coarse: false,
        };
        crate::filter::apply(&filters, surface);
        let reach = -(crate::filter::reach(&filters).ceil());
        self.draw_layer(layer, reach, reach);
    }

    fn draw_layer(&mut self, layer: Bitmap, x: f32, y: f32) {
        let whole = (0.0, 0.0, layer.width as f32, layer.height as f32);
        let placed = (x, y, whole.2, whole.3);
        let transform = std::mem::replace(&mut self.state.transform, IDENTITY);
        if let Some(picture) = Picture::new(layer, whole, placed, Sampling::Nearest) {
            self.draw_unfiltered_picture(&picture);
        }
        self.state.transform = transform;
        self.snapshots = Default::default();
    }

    fn draw_color_line(
        &mut self,
        glyphs: &[Coverage],
        colors: Vec<(usize, Vec<Color>)>,
        paint: &Paint,
    ) {
        let Some(back) = inverse(self.state.transform) else {
            return;
        };
        let Some((left, top, width, height)) = line_bounds(glyphs) else {
            return;
        };
        let mut layer = Bitmap::new(width as u32, height as u32);
        if layer.pixels.is_empty() {
            return;
        }
        let pixels = Rc::make_mut(&mut layer.pixels);
        let gamma = text_gamma(paint);
        let mut colors = colors.into_iter().peekable();
        for (i, glyph) in glyphs.iter().enumerate() {
            let color = colors.next_if(|(at, _)| *at == i).map(|(_, pixels)| pixels);
            each_covered(glyph, |x, y, value| {
                let point = crate::svg::map(back, (x as f32 + 0.5, y as f32 + 0.5));
                let Some(fill) = paint.pixel_at(point, self.smoothing_enabled) else {
                    return;
                };
                let source = if let Some(colors) = color.as_ref() {
                    let at = (y - glyph.top as usize) * glyph.width + x - glyph.left as usize;
                    let c = colors[at];
                    scale(
                        premultiply([c.red, c.green, c.blue, c.alpha]),
                        u32::from(fill[3]),
                    )
                } else {
                    scale(fill, u32::from(gamma[value as usize]))
                };
                source_over(
                    &mut pixels[(y - top as usize) * width + x - left as usize],
                    source,
                );
            });
        }
        self.draw_layer(layer, left as f32, top as f32);
    }

    fn casts_shadow(&self) -> bool {
        let state = &self.state;
        state.shadow_color.alpha > 0
            && (state.shadow_blur > 0.0 || state.shadow_offset != (0.0, 0.0))
    }

    // the shape's own coverage moved by the offset and blurred, a gaussian whose deviation is
    // half the blur, laid in the shadow colour as any paint is
    fn cast_shadow(&mut self, coverage: &Coverage, paint: &Paint) {
        if !self.casts_shadow() || coverage.width == 0 {
            return;
        }
        let state = &self.state;
        let sigma = (state.shadow_blur / 2.0).min(crate::filter::MAX_SHADOW_SIGMA);
        let color = state.shadow_color;
        // a paint that is itself see-through casts a fainter shadow
        let strength = match paint {
            Paint::Color(color) => f32::from(color.alpha) / 255.0,
            Paint::Gradient(..) | Paint::Pattern(..) => 1.0,
        };
        let reach = (sigma * 3.0).ceil() as i64;
        let (wide, tall) = (
            coverage.width as i64,
            (coverage.values.len() / coverage.width) as i64,
        );
        let left = i64::from(coverage.left) + state.shadow_offset.0.round() as i64;
        let top = i64::from(coverage.top) + state.shadow_offset.1.round() as i64;
        // the part of the shadow's box that lands on the bitmap, the only part worked out
        let columns = left.saturating_sub(reach).max(0)
            ..left
                .saturating_add(wide + reach)
                .min(i64::from(self.bitmap.width));
        let rows = top.saturating_sub(reach).max(0)
            ..top
                .saturating_add(tall + reach)
                .min(i64::from(self.bitmap.height));
        if columns.is_empty() || rows.is_empty() {
            return;
        }
        let (across, down) = (
            (columns.end - columns.start) as usize,
            (rows.end - rows.start) as usize,
        );
        let mut kernel: Vec<f32> = match reach {
            0 => vec![1.0],
            _ => (-reach..=reach)
                .map(|step| (-(step * step) as f32 / (2.0 * sigma * sigma)).exp())
                .collect(),
        };
        let total: f32 = kernel.iter().sum();
        for weight in &mut kernel {
            *weight /= total;
        }
        let add = |to: &mut [f32], from: &[f32], weight: f32| {
            for (to, from) in to.iter_mut().zip(from) {
                *to += weight * from;
            }
        };
        let source: Vec<f32> = coverage
            .values
            .iter()
            .map(|&value| f32::from(value) * strength)
            .collect();
        let mut spread = vec![0.0_f32; across * tall as usize];
        for (to, from) in spread
            .chunks_exact_mut(across)
            .zip(source.chunks_exact(coverage.width))
        {
            for (&weight, step) in kernel.iter().zip(-reach..) {
                let shift = columns.start + step - left;
                let first = (-shift).clamp(0, across as i64) as usize;
                let last = (wide - shift).clamp(first as i64, across as i64) as usize;
                if first < last {
                    let start = (first as i64 + shift) as usize;
                    add(&mut to[first..last], &from[start..], weight);
                }
            }
        }
        let mut values = Vec::with_capacity(across * down);
        let mut line = vec![0.0_f32; across];
        for row in rows.clone() {
            line.fill(0.0);
            for (&weight, step) in kernel.iter().zip(-reach..) {
                let from = row + step - top;
                if (0..tall).contains(&from) {
                    add(
                        &mut line,
                        &spread[from as usize * across..][..across],
                        weight,
                    );
                }
            }
            values.extend(
                line.iter()
                    .map(|value| value.round().clamp(0.0, 255.0) as u8),
            );
        }
        let shadow = Coverage {
            left: columns.start as i32,
            top: rows.start as i32,
            width: across,
            values,
        };
        self.lay(Some(shadow), &Paint::Color(color));
    }

    // a paint through a coverage onto the bitmap: thinned by the global alpha and the clip,
    // then composited as the state says
    fn lay(&mut self, coverage: Option<Coverage>, paint: &Paint) {
        let smooth = self.smoothing_enabled;
        let pixel_at = |point| paint.pixel_at(point, smooth);
        if self.state.composite.reaches_everywhere() {
            return self.lay_everywhere(coverage, pixel_at);
        }
        let Some(coverage) = coverage.and_then(|coverage| self.within_clip(coverage)) else {
            return;
        };
        if coverage.width == 0 || coverage.values.is_empty() {
            return;
        }
        let (alpha, composite) = (self.state.alpha, self.state.composite);
        let stride = self.bitmap.width as usize;
        if let Paint::Color(color) = paint {
            let premultiplied = premultiply([color.red, color.green, color.blue, color.alpha]);
            let clip = self.state.clip.clone();
            let pixels = Rc::make_mut(&mut self.bitmap.pixels);
            if clip.is_none() && composite == Composite::SourceOver {
                // what is inside a shape is covered alike for long
                for_runs(&coverage, |x, y, count, value| {
                    let source = scale(premultiplied, thinned(value, alpha, None, (x, y)));
                    lay_color(&mut pixels[y * stride + x..][..count], source);
                });
                self.snapshots = Default::default();
                return;
            }
            each_covered(&coverage, |x, y, value| {
                let amount = thinned(value, alpha, clip.as_deref(), (x, y));
                if amount == 0 {
                    return;
                }
                let source = scale(premultiplied, amount);
                let pixel = &mut pixels[y * stride + x];
                if composite == Composite::SourceOver {
                    source_over(pixel, source);
                } else {
                    composite.blend(source, pixel);
                }
            });
            self.snapshots = Default::default();
            return;
        }
        self.lay_pixels(&coverage, pixel_at);
    }

    // composites over every pixel the clip lets drawing reach, clear where the shape is not
    fn lay_everywhere(
        &mut self,
        coverage: Option<Coverage>,
        pixel_at: impl Fn((f32, f32)) -> Option<[u8; 4]>,
    ) {
        let Some(back) = inverse(self.state.transform) else {
            return;
        };
        let (alpha, composite) = (self.state.alpha, self.state.composite);
        let clip = self.state.clip.clone();
        let stride = (self.bitmap.width as usize).max(1);
        let pixels = Rc::make_mut(&mut self.bitmap.pixels);
        let height = pixels.len() / stride;
        let (columns, rows) = if let Some(clip) = &clip {
            (clip.columns.clone(), clip.rows.clone())
        } else {
            // each of these operators clears the destination outside the source
            let Some(source) = coverage.as_ref().filter(|c| c.width > 0) else {
                pixels.fill([0; 4]);
                self.snapshots = Default::default();
                return;
            };
            let left = (source.left as usize).min(stride);
            let top = (source.top as usize).min(height);
            let right = (left + source.width).min(stride);
            let bottom = (top + source.values.len() / source.width).min(height);
            pixels[..top * stride].fill([0; 4]);
            pixels[bottom * stride..].fill([0; 4]);
            (left..right, top..bottom)
        };
        for y in rows {
            let row = &mut pixels[y * stride..(y + 1) * stride];
            if clip.is_none() {
                row[..columns.start].fill([0; 4]);
                row[columns.end..].fill([0; 4]);
            }
            for (column, pixel) in row[columns.clone()].iter_mut().enumerate() {
                let x = column + columns.start;
                let reach = clip.as_ref().map_or(255, |clip| clip.at(x, y));
                if reach == 0 {
                    continue;
                }
                let value = coverage.as_ref().map_or(0, |coverage| {
                    x.checked_sub(coverage.left as usize)
                        .filter(|&column| column < coverage.width)
                        .zip(y.checked_sub(coverage.top as usize))
                        .and_then(|(column, row)| {
                            coverage.values.get(row * coverage.width + column)
                        })
                        .map_or(0, |&value| value)
                });
                let amount = (f32::from(value) * alpha).round() as u32;
                let source = (amount > 0)
                    .then(|| pixel_at(crate::svg::map(back, (x as f32 + 0.5, y as f32 + 0.5))))
                    .flatten()
                    .map_or([0; 4], |color| scale(color, amount));
                if reach == 255 {
                    composite.blend(source, pixel);
                    continue;
                }
                let mut blended = *pixel;
                composite.blend(source, &mut blended);
                *pixel = std::array::from_fn(|channel| {
                    let (new, old) = (u32::from(blended[channel]), u32::from(pixel[channel]));
                    ((new * u32::from(reach) + old * (255 - u32::from(reach)) + 127) / 255) as u8
                });
            }
        }
        self.snapshots = Default::default();
    }

    // composites the colour each covered pixel has in the user space of the moment it paints
    fn lay_pixels(
        &mut self,
        coverage: &Coverage,
        pixel_at: impl Fn((f32, f32)) -> Option<[u8; 4]>,
    ) {
        let (alpha, composite) = (self.state.alpha, self.state.composite);
        let stride = self.bitmap.width as usize;
        let Some(back) = inverse(self.state.transform) else {
            return;
        };
        let clip = self.state.clip.clone();
        let pixels = Rc::make_mut(&mut self.bitmap.pixels);
        each_covered(coverage, |x, y, value| {
            let amount = thinned(value, alpha, clip.as_deref(), (x, y));
            if amount == 0 {
                return;
            }
            let point = crate::svg::map(back, (x as f32 + 0.5, y as f32 + 0.5));
            if let Some(premultiplied) = pixel_at(point) {
                composite.blend(scale(premultiplied, amount), &mut pixels[y * stride + x]);
            }
        });
        self.snapshots = Default::default();
    }

    fn draw_picture(&mut self, picture: &Picture) {
        let filtered = self.begin_filter();
        self.draw_unfiltered_picture(picture);
        self.end_filter(filtered);
    }

    fn draw_unfiltered_picture(&mut self, picture: &Picture) {
        let state = &self.state;
        let [a, b, c, d, _, _] = state.transform;
        let (x, y, width, height) = picture.to;
        let direct = b == 0.0
            && c == 0.0
            && a > 0.0
            && d > 0.0
            && state.alpha == 1.0
            && state.clip.is_none()
            && state.composite == Composite::SourceOver
            && !self.casts_shadow();
        self.snapshots = Default::default();
        if direct {
            let (left, top) = self.place((x, y));
            self.bitmap
                .draw_image(picture, (left, top, width * a, height * d));
            return;
        }
        let Some(back) = inverse(state.transform) else {
            return;
        };
        let path = self.rect_path(picture.to);
        // a shadow can fall inside the clip from a picture that is outside it
        let (left, top, size) = match &self.state.clip {
            Some(clip) if !self.casts_shadow() => (
                clip.columns.start,
                clip.rows.start,
                (clip.columns.len() as u32, clip.rows.len() as u32),
            ),
            _ => (0, 0, self.size()),
        };
        let shift = [1.0, 0.0, 0.0, 1.0, -(left as f32), -(top as f32)];
        let coverage =
            crate::svg::path_coverage(&path, shift, None, false, size).map(|coverage| Coverage {
                left: coverage.left + left as i32,
                top: coverage.top + top as i32,
                ..coverage
            });
        // the shadow is a pass of its own, in the same blend mode as the picture
        if let Some(coverage) = coverage.as_ref().filter(|_| self.casts_shadow())
            && coverage.width > 0
        {
            // the shadow takes the picture's own shape, so its clear pixels cast none
            let values = coverage
                .values
                .iter()
                .enumerate()
                .map(|(index, &value)| {
                    let x = coverage.left as f32 + (index % coverage.width) as f32 + 0.5;
                    let y = coverage.top as f32 + (index / coverage.width) as f32 + 0.5;
                    let [_, _, _, alpha] = picture.pixel_at(crate::svg::map(back, (x, y)));
                    mul255(value.into(), alpha.into()) as u8
                })
                .collect();
            let shape = Coverage {
                values,
                left: coverage.left,
                top: coverage.top,
                width: coverage.width,
            };
            self.cast_shadow(&shape, &Paint::Color(Color::BLACK));
        }
        if self.state.composite.reaches_everywhere() {
            return self.lay_everywhere(coverage, |point| Some(picture.pixel_at(point)));
        }
        if let Some(coverage) = coverage.and_then(|coverage| self.within_clip(coverage)) {
            self.lay_pixels(&coverage, |point| Some(picture.pixel_at(point)));
        }
    }

    // the clip shrinks to where it and the path's inside both reach
    fn clip_to(&mut self, path: &[Segment], even_odd: bool) {
        let mut next = Clip {
            values: Vec::new(),
            columns: 0..0,
            rows: 0..0,
        };
        let coverage = crate::svg::path_coverage(path, IDENTITY, None, even_odd, self.size())
            .and_then(|coverage| self.within_clip(coverage));
        if let Some(coverage) = coverage {
            let (left, top) = (coverage.left as usize, coverage.top as usize);
            next.columns = left..left + coverage.width;
            next.rows = top..top + coverage.values.len() / coverage.width;
            next.values = coverage.values;
            if let Some(clip) = &self.state.clip {
                for (y, row) in (top..).zip(next.values.chunks_exact_mut(coverage.width)) {
                    for (x, value) in (left..).zip(row) {
                        *value = mul255(u32::from(*value), clip.at(x, y).into()) as u8;
                    }
                }
            }
        }
        self.state.clip = Some(Rc::new(next));
    }

    // the part of a shape inside the box of the clip in force, None when nothing is
    fn within_clip(&self, coverage: Coverage) -> Option<Coverage> {
        let Some(clip) = &self.state.clip else {
            return Some(coverage);
        };
        if coverage.width == 0 {
            return None;
        }
        let (left, top) = (coverage.left as usize, coverage.top as usize);
        let height = coverage.values.len() / coverage.width;
        let columns = left.max(clip.columns.start)..(left + coverage.width).min(clip.columns.end);
        let rows = top.max(clip.rows.start)..(top + height).min(clip.rows.end);
        if columns.is_empty() || rows.is_empty() {
            return None;
        }
        if columns.len() == coverage.width && rows.len() == height {
            return Some(coverage);
        }
        let mut values = Vec::with_capacity(columns.len() * rows.len());
        for row in rows.clone() {
            let start = (row - top) * coverage.width;
            values.extend_from_slice(
                &coverage.values[start + columns.start - left..start + columns.end - left],
            );
        }
        Some(Coverage {
            left: columns.start as i32,
            top: rows.start as i32,
            width: columns.len(),
            values,
        })
    }

    fn size(&self) -> (u32, u32) {
        (self.bitmap.width, self.bitmap.height)
    }

    // the path is in the bitmap's pixels already, so only the filter layer's offset moves it
    fn fill_path(&mut self, path: &[Segment], even_odd: bool) {
        let before = self.state.transform;
        let filtered = self.begin_filter();
        let [_, _, _, _, e, f] = self.state.transform;
        let offset = [1.0, 0.0, 0.0, 1.0, e - before[4], f - before[5]];
        let size = self.size();
        let coverage = crate::shapes::coverage(path, offset, None, even_odd, size, || {
            crate::svg::path_coverage(path, offset, None, even_odd, size)
        });
        let paint = self.state.fill_style.clone();
        self.paint(coverage, &paint);
        self.end_filter(filtered);
    }

    // the pen is as wide as the transform in force now makes it, so the path goes back to
    // user space to be outlined there
    fn stroke_path(&mut self, path: &[Segment]) {
        let Some(back) = inverse(self.state.transform) else {
            return;
        };
        let filtered = self.begin_filter();
        let pen = Pen {
            width: self.state.line_width,
            cap: self.state.cap,
            join: self.state.join,
            miter_limit: self.state.miter_limit,
            dash: &self.state.dash,
            dash_offset: self.state.dash_offset,
        };
        let (transform, size) = (self.state.transform, self.size());
        let make = || {
            if pen.dash.is_empty()
                && path.len() >= 16
                && path
                    .iter()
                    .all(|segment| !matches!(segment, Segment::Cubic(..)))
            {
                return stroke_polyline_coverage(path, back, transform, pen, size);
            }
            let user = path
                .iter()
                .map(|&segment| map_segment(back, segment))
                .collect::<Vec<_>>();
            crate::svg::path_coverage(&user, transform, Some(pen), false, size)
        };
        // a filter moves the transform but not `back`, which the kept shapes don't know of
        let coverage = if filtered.is_some() {
            make()
        } else {
            crate::shapes::coverage(path, transform, Some(pen), false, size, make)
        };
        let paint = self.state.stroke_style.clone();
        self.paint(coverage, &paint);
        self.end_filter(filtered);
    }

    // a rectangle of user space as a path in the bitmap's pixels, the current path untouched
    fn rect_path(&self, (x, y, width, height): Rect4) -> Vec<Segment> {
        let corner = |x, y| self.place((x, y));
        vec![
            Segment::Move(corner(x, y)),
            Segment::Line(corner(x + width, y)),
            Segment::Line(corner(x + width, y + height)),
            Segment::Line(corner(x, y + height)),
            Segment::Close,
        ]
    }

    // whether rectangles can take the area-coverage path, which draws what skia draws for
    // an axis-aligned rectangle
    fn plain(&self) -> Option<Color> {
        let state = &self.state;
        match state.fill_style {
            Paint::Color(color)
                if state.transform == IDENTITY
                    && state.alpha == 1.0
                    && state.clip.is_none()
                    && state.composite == Composite::SourceOver
                    && state.filter.1.is_empty()
                    && !self.casts_shadow() =>
            {
                Some(color)
            }
            _ => None,
        }
    }

    // an attribute of the drawing state; a value outside what the attribute takes is ignored
    fn set_drawing_property(&mut self, property: &str, text: &str, number: f32) {
        let state = &mut self.state;
        match property {
            "fillStyle" => {
                if let Some(color) = Color::parse(text) {
                    state.fill_style = Paint::Color(color);
                }
            }
            "strokeStyle" => {
                if let Some(color) = Color::parse(text) {
                    state.stroke_style = Paint::Color(color);
                }
            }
            "lineDashOffset" if number.is_finite() => state.dash_offset = number,
            "shadowColor" => {
                if let Some(color) = Color::parse(text) {
                    state.shadow_color = color;
                }
            }
            "shadowBlur" if number.is_finite() && number >= 0.0 => state.shadow_blur = number,
            "shadowOffsetX" if number.is_finite() => state.shadow_offset.0 = number,
            "shadowOffsetY" if number.is_finite() => state.shadow_offset.1 = number,
            "font" => {
                if let Some((size, stack, style)) = crate::css::canvas_font(text) {
                    state.font = (text.trim().into(), size, stack, style);
                }
            }
            "textAlign" => {
                let known = ["start", "end", "left", "right", "center"];
                state.text_align = keyword(text, &known).unwrap_or(state.text_align);
            }
            "textBaseline" => {
                let known = [
                    "top",
                    "hanging",
                    "middle",
                    "alphabetic",
                    "ideographic",
                    "bottom",
                ];
                state.text_baseline = keyword(text, &known).unwrap_or(state.text_baseline);
            }
            "direction" => {
                let known = ["ltr", "rtl", "inherit"];
                state.direction = keyword(text, &known).unwrap_or(state.direction);
            }
            "letterSpacing" | "wordSpacing" => {
                let pixels = crate::css::parse_length(text)
                    .and_then(|length| length.resolve(f32::NAN, state.font.1))
                    .filter(|pixels| pixels.is_finite());
                if let Some(pixels) = pixels {
                    let spacing = (text.trim().into(), pixels);
                    match property {
                        "letterSpacing" => state.letter_spacing = spacing,
                        _ => state.word_spacing = spacing,
                    }
                }
            }
            "fontKerning" => {
                let known = ["auto", "normal", "none"];
                state.font_kerning = keyword(text, &known).unwrap_or(state.font_kerning);
            }
            "fontStretch" => {
                let known = [
                    "ultra-condensed",
                    "extra-condensed",
                    "condensed",
                    "semi-condensed",
                    "normal",
                    "semi-expanded",
                    "expanded",
                    "extra-expanded",
                    "ultra-expanded",
                ];
                state.font_stretch = keyword(text, &known).unwrap_or(state.font_stretch);
            }
            "fontVariantCaps" => {
                let known = [
                    "normal",
                    "small-caps",
                    "all-small-caps",
                    "petite-caps",
                    "all-petite-caps",
                    "unicase",
                    "titling-caps",
                ];
                state.font_variant_caps = keyword(text, &known).unwrap_or(state.font_variant_caps);
            }
            "textRendering" => {
                let known = [
                    "auto",
                    "optimizeSpeed",
                    "optimizeLegibility",
                    "geometricPrecision",
                ];
                state.text_rendering = keyword(text, &known).unwrap_or(state.text_rendering);
            }
            "lang" => state.lang = text.into(),
            "filter" => {
                if let Some(list) = crate::css::parse_filter_list(text) {
                    let font_size = state.font.1;
                    let length =
                        |length: crate::css::Length| length.resolve(0.0, font_size).unwrap_or(0.0);
                    let filters = list.map_or_else(Vec::new, |list| {
                        list.filters()
                            .iter()
                            .map(|filter| match *filter {
                                crate::filter::Filter::Blur(sigma) => {
                                    crate::filter::Filter::Blur(length(sigma).max(0.0))
                                }
                                crate::filter::Filter::DropShadow {
                                    offset,
                                    blur,
                                    color,
                                } => crate::filter::Filter::DropShadow {
                                    offset: (length(offset.0), length(offset.1)),
                                    blur: length(blur).max(0.0),
                                    color,
                                },
                                crate::filter::Filter::Matrix(matrix) => {
                                    crate::filter::Filter::Matrix(matrix)
                                }
                            })
                            .collect()
                    });
                    state.filter = (text.trim().into(), Rc::from(filters));
                }
            }
            "globalCompositeOperation" => {
                if let Some(&(_, composite)) =
                    Composite::NAMES.iter().find(|(name, _)| *name == text)
                {
                    state.composite = composite;
                }
            }
            "lineWidth" if number.is_finite() && number > 0.0 => state.line_width = number,
            "miterLimit" if number.is_finite() && number > 0.0 => state.miter_limit = number,
            "globalAlpha" if (0.0..=1.0).contains(&number) => state.alpha = number,
            "lineCap" => {
                state.cap = match text {
                    "butt" => LineCap::Butt,
                    "round" => LineCap::Round,
                    "square" => LineCap::Square,
                    _ => state.cap,
                }
            }
            "lineJoin" => {
                state.join = match text {
                    "miter" => LineJoin::Miter,
                    "round" => LineJoin::Round,
                    "bevel" => LineJoin::Bevel,
                    _ => state.join,
                }
            }
            _ => {}
        }
    }

    // chromium's choice: no smoothing is nearest, low the legacy bilinear, and medium or high a
    // linear mipmap blend unless the draw grows both ways, where high turns cubic
    fn sampling(&self, from: Rect4, to: Rect4) -> Sampling {
        if !self.smoothing_enabled {
            return Sampling::Nearest;
        }
        let upscale = to.2 > from.2 && to.3 > from.3;
        match (self.smoothing_quality, upscale) {
            (Smoothing::Low, _) => Sampling::FixedBilinear,
            (Smoothing::Medium, true) => Sampling::Bilinear,
            (Smoothing::High, true) => Sampling::Mitchell,
            (_, false) => {
                // the geometric mean of the two shrinks picks the level, half a level finer
                let shrink = (from.2 / to.2) * (from.3 / to.3);
                let level = 0.5 * shrink.log2() - 0.5;
                if level > 0.0 {
                    Sampling::Mipmapped(level)
                } else {
                    Sampling::Bilinear
                }
            }
        }
    }
}

// what one drawImage call places: the part of the source that lies inside it, where that goes
// in user space, and how it is filtered
struct Picture {
    // the source and, for a mipmapped draw, each half size the draw blends
    levels: Vec<Bitmap>,
    // the two levels blended and how far toward the second
    blend: (usize, usize, f32),
    sampling: Sampling,
    from: Rect4,
    to: Rect4,
}

impl Picture {
    fn new(source: Bitmap, from: Rect4, to: Rect4, sampling: Sampling) -> Option<Self> {
        let (sx, sy, sw, sh) = normalized(from);
        let (dx, dy, dw, dh) = normalized(to);
        if sw == 0.0 || sh == 0.0 || source.pixels.is_empty() {
            return None;
        }
        // a source rectangle reaching past the picture shrinks, and the destination with it
        let (ratio_x, ratio_y) = (dw / sw, dh / sh);
        let (left, right) = (sx.max(0.0), (sx + sw).min(source.width as f32));
        let (top, bottom) = (sy.max(0.0), (sy + sh).min(source.height as f32));
        if right <= left || bottom <= top {
            return None;
        }
        let to = (
            dx + (left - sx) * ratio_x,
            dy + (top - sy) * ratio_y,
            (right - left) * ratio_x,
            (bottom - top) * ratio_y,
        );
        let mut levels = vec![source];
        let mut blend = (0, 0, 0.0);
        if let Sampling::Mipmapped(level) = sampling {
            let lower = level.floor() as usize;
            while levels.len() <= lower + 1
                && let Some(last) = levels.last()
                && (last.width > 1 || last.height > 1)
            {
                let next = last.halved();
                levels.push(next);
            }
            let upper = levels.len().min(lower + 2) - 1;
            blend = (lower.min(upper), upper, level - level.floor());
        }
        Some(Self {
            levels,
            blend,
            sampling,
            from: (left, top, right - left, bottom - top),
            to,
        })
    }

    // the filtered colour at a point of the source
    fn texel(&self, u: f32, v: f32) -> [u8; 4] {
        let source = &self.levels[0];
        match self.sampling {
            Sampling::Nearest => source.nearest(u, v),
            Sampling::FixedBilinear => source.fixed_bilinear(u, v),
            Sampling::Mitchell => source.mitchell(u, v),
            Sampling::Bilinear => source.sample(u, v),
            Sampling::Mipmapped(_) => {
                let at = |level: usize| {
                    let level = &self.levels[level];
                    let (ratio_x, ratio_y) = (
                        level.width as f32 / source.width as f32,
                        level.height as f32 / source.height as f32,
                    );
                    level.sample(u * ratio_x, v * ratio_y)
                };
                let (lower, upper, blend) = self.blend;
                let (near, far) = (at(lower), at(upper));
                std::array::from_fn(|channel| {
                    let (near, far) = (f32::from(near[channel]), f32::from(far[channel]));
                    (near + (far - near) * blend).round() as u8
                })
            }
        }
    }

    // the colour the picture puts at a point of user space
    fn pixel_at(&self, (x, y): (f32, f32)) -> [u8; 4] {
        let ((sx, sy, sw, sh), (dx, dy, dw, dh)) = (self.from, self.to);
        self.texel(sx + (x - dx) * sw / dw, sy + (y - dy) * sh / dh)
    }
}

impl Bitmap {
    pub(super) fn new(width: u32, height: u32) -> Self {
        // a canvas too large to allocate draws nothing, as when a browser cannot back one
        if width > 0 && height > 0 && crate::image::check_dimensions(width, height).is_err() {
            return Self::default();
        }
        Self {
            width,
            height,
            pixels: Rc::new(vec![[0; 4]; width as usize * height as usize]),
        }
    }

    fn make_opaque(&mut self) {
        for pixel in Rc::make_mut(&mut self.pixels) {
            pixel[3] = 255;
        }
    }

    pub(super) fn from_image(image: &Image) -> Self {
        let pixels = image
            .pixels
            .iter()
            .map(|color| premultiply([color.red, color.green, color.blue, color.alpha]))
            .collect();
        Self::from_raw(image.width, image.height, pixels)
    }

    fn to_image(&self, premultiplied: bool) -> Image {
        let color = |[red, green, blue, alpha]: [u8; 4]| Color {
            red,
            green,
            blue,
            alpha,
        };
        let pixels = self.pixels.iter();
        Image {
            levels: Default::default(),
            vector: None,
            width: self.width,
            height: self.height,
            premultiplied,
            pixels: if premultiplied {
                pixels.map(|pixel| color(*pixel)).collect()
            } else {
                pixels.map(|pixel| color(unpremultiply(*pixel))).collect()
            },
        }
    }

    // calls paint with every run of pixels the rectangle reaches alike, how much of each, out of
    // 255, and the column and the row of its first
    fn cover(&mut self, rect: Rect4, mut paint: impl FnMut(&mut [[u8; 4]], u32, i64, i64)) {
        let (left, top, width, height) = normalized(rect);
        let (right, bottom) = (left + width, top + height);
        let columns = left.floor().max(0.0) as i64..right.ceil().min(self.width as f32) as i64;
        let rows = top.floor().max(0.0) as i64..bottom.ceil().min(self.height as f32) as i64;
        let pixels = Rc::make_mut(&mut self.pixels);
        for row in rows {
            let vertical = overlap(top, bottom, row);
            // every pixel between the first and the last is covered from side to side
            let within = crate::font::nearest(vertical * 255.0);
            let edge =
                |column: i64| crate::font::nearest(overlap(left, right, column) * vertical * 255.0);
            let start = row as usize * self.width as usize;
            let (first, last) = (columns.start, columns.end - 1);
            let mut run = |columns: std::ops::Range<i64>, coverage: u32| {
                if coverage > 0 && !columns.is_empty() {
                    let run = start + columns.start as usize..start + columns.end as usize;
                    paint(&mut pixels[run], coverage, columns.start, row);
                }
            };
            run(first..(first + 1).min(columns.end), edge(first));
            run(first + 1..last, within);
            run(last.max(first + 1)..columns.end, edge(last));
        }
    }

    fn fill_rect(&mut self, rect: Rect4, color: Color) {
        let source = premultiply([color.red, color.green, color.blue, color.alpha]);
        self.cover(rect, |run, coverage, _, _| {
            lay_color(run, scale(source, coverage))
        });
    }

    fn clear_rect(&mut self, rect: Rect4) {
        self.cover(rect, |run, coverage, _, _| match coverage {
            255 => run.fill([0; 4]),
            _ => run
                .iter_mut()
                .for_each(|pixel| *pixel = scale(*pixel, 255 - coverage)),
        });
    }

    // the premultiplied colour at a point, mixed from the four nearest pixels with the
    // picture's edges extended outward
    fn sample(&self, x: f32, y: f32) -> [u8; 4] {
        let (x, y) = (x - 0.5, y - 0.5);
        let (fx, fy) = (x - x.floor(), y - y.floor());
        let clamp = |value: f32, limit: u32| (value.max(0.0) as u32).min(limit - 1) as usize;
        let (left, right) = (
            clamp(x.floor(), self.width),
            clamp(x.floor() + 1.0, self.width),
        );
        let (top, bottom) = (
            clamp(y.floor(), self.height),
            clamp(y.floor() + 1.0, self.height),
        );
        let at = |column: usize, row: usize| self.pixels[row * self.width as usize + column];
        let corners = [
            at(left, top),
            at(right, top),
            at(left, bottom),
            at(right, bottom),
        ];
        std::array::from_fn(|channel| {
            let [a, b, c, d] = corners.map(|pixel| f32::from(pixel[channel]));
            let upper = a + (b - a) * fx;
            let lower = c + (d - c) * fx;
            (upper + (lower - upper) * fy).round() as u8
        })
    }

    // the source position in 16.16 fixed point, from coordinates mapped in f32 as skia maps them
    fn fixed(position: f32) -> i64 {
        (position * 65536.0).floor() as i64
    }

    fn nearest(&self, u: f32, v: f32) -> [u8; 4] {
        // a position on a pixel's left edge belongs to the pixel before it
        let column = ((Self::fixed(u) - 1) >> 16).clamp(0, i64::from(self.width) - 1);
        let row = ((Self::fixed(v) - 1) >> 16).clamp(0, i64::from(self.height) - 1);
        self.pixels[row as usize * self.width as usize + column as usize]
    }

    fn fixed_bilinear(&self, u: f32, v: f32) -> [u8; 4] {
        let x = Self::fixed(u) - (1 << 15);
        let y = Self::fixed(v) - (1 << 15);
        let (left, top) = (x >> 16, y >> 16);
        let (sub_x, sub_y) = (((x >> 12) & 15) as u32, ((y >> 12) & 15) as u32);
        let at = |column: i64, row: i64| {
            let column = column.clamp(0, i64::from(self.width) - 1) as usize;
            let row = row.clamp(0, i64::from(self.height) - 1) as usize;
            self.pixels[row * self.width as usize + column]
        };
        let corners = [
            (at(left, top), (16 - sub_x) * (16 - sub_y)),
            (at(left + 1, top), sub_x * (16 - sub_y)),
            (at(left, top + 1), (16 - sub_x) * sub_y),
            (at(left + 1, top + 1), sub_x * sub_y),
        ];
        std::array::from_fn(|channel| {
            let total: u32 = corners
                .iter()
                .map(|(pixel, weight)| u32::from(pixel[channel]) * weight)
                .sum();
            (total >> 8) as u8
        })
    }

    // mitchell-netravali with b = c = 1/3 over the 4x4 pixels around a point
    fn mitchell(&self, u: f32, v: f32) -> [u8; 4] {
        fn weight(distance: f32) -> f32 {
            let t = distance.abs();
            let (b, c) = (1.0 / 3.0, 1.0 / 3.0);
            if t < 1.0 {
                ((12.0 - 9.0 * b - 6.0 * c) * t * t * t
                    + (-18.0 + 12.0 * b + 6.0 * c) * t * t
                    + (6.0 - 2.0 * b))
                    / 6.0
            } else if t < 2.0 {
                ((-b - 6.0 * c) * t * t * t
                    + (6.0 * b + 30.0 * c) * t * t
                    + (-12.0 * b - 48.0 * c) * t
                    + (8.0 * b + 24.0 * c))
                    / 6.0
            } else {
                0.0
            }
        }
        let (x, y) = (u - 0.5, v - 0.5);
        let (left, top) = (x.floor(), y.floor());
        let mut sum = [0.0f32; 4];
        for row in -1..3 {
            let wy = weight(y - (top + row as f32));
            let source_row = (top as i64 + row).clamp(0, i64::from(self.height) - 1) as usize;
            for column in -1..3 {
                let w = weight(x - (left + column as f32)) * wy;
                let source_column =
                    (left as i64 + column).clamp(0, i64::from(self.width) - 1) as usize;
                let pixel = self.pixels[source_row * self.width as usize + source_column];
                for (total, channel) in sum.iter_mut().zip(pixel) {
                    *total += w * f32::from(channel);
                }
            }
        }
        // a cubic overshoots, and premultiplied colour may never pass its alpha
        let alpha = sum[3].round().clamp(0.0, 255.0);
        std::array::from_fn(|channel| match channel {
            3 => alpha as u8,
            _ => sum[channel].round().clamp(0.0, alpha) as u8,
        })
    }

    // the next mip level: each pixel the rounded mean of the 2x2 block above it, the odd last
    // row or column repeating its neighbour
    fn halved(&self) -> Self {
        let (width, height) = ((self.width / 2).max(1), (self.height / 2).max(1));
        let at = |column: u32, row: u32| {
            let (column, row) = (column.min(self.width - 1), row.min(self.height - 1));
            self.pixels[(row * self.width + column) as usize]
        };
        let pixels = (0..height)
            .flat_map(|row| (0..width).map(move |column| (column, row)))
            .map(|(column, row)| {
                let block = [
                    at(column * 2, row * 2),
                    at(column * 2 + 1, row * 2),
                    at(column * 2, row * 2 + 1),
                    at(column * 2 + 1, row * 2 + 1),
                ];
                std::array::from_fn(|channel| {
                    let total: u32 = block.iter().map(|pixel| u32::from(pixel[channel])).sum();
                    ((total + 2) / 4) as u8
                })
            })
            .collect();
        Self::from_raw(width, height, pixels)
    }

    fn draw_image(&mut self, picture: &Picture, to: Rect4) {
        let (dx, dy, dw, dh) = to;
        let (sx, sy, sw, sh) = picture.from;
        let (scale_x, scale_y) = (sw / dw, sh / dh);
        self.cover(to, |run, coverage, first, row| {
            let v = sy + (row as f32 + 0.5 - dy) * scale_y;
            for (column, pixel) in (first..).zip(run) {
                let u = sx + (column as f32 + 0.5 - dx) * scale_x;
                let texel = picture.texel(u, v);
                match coverage {
                    255 => source_over(pixel, texel),
                    _ => source_over(pixel, scale(texel, coverage)),
                }
            }
        });
    }

    // a PNG, a lossless WebP for "image/webp", or for "image/jpeg" a JPEG blended onto black,
    // which premultiplied colour already is
    fn encode(&self, mime: &str, quality: u8) -> Option<Vec<u8>> {
        if self.pixels.is_empty() {
            return None;
        }
        if mime == "image/webp" {
            let rgba = self.image_data(0, 0, self.width, self.height);
            return crate::webp::encode_webp(self.width, self.height, &rgba);
        }
        if mime == "image/jpeg" {
            let rgb = self
                .pixels
                .iter()
                .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]]);
            return crate::jpeg::encode_jpeg(
                self.width,
                self.height,
                &rgb.collect::<Vec<_>>(),
                quality,
            );
        }
        let rgba = self.image_data(0, 0, self.width, self.height);
        Some(crate::png::encode_png(self.width, self.height, 4, &rgba))
    }

    // straight RGBA for a region, transparent black wherever it leaves the bitmap
    fn image_data(&self, x: i64, y: i64, width: u32, height: u32) -> Vec<u8> {
        let mut data = vec![0; width as usize * height as usize * 4];
        for row in 0..i64::from(height) {
            let source_row = y + row;
            if !(0..i64::from(self.height)).contains(&source_row) {
                continue;
            }
            for column in 0..i64::from(width) {
                let source_column = x + column;
                if !(0..i64::from(self.width)).contains(&source_column) {
                    continue;
                }
                let pixel =
                    self.pixels[source_row as usize * self.width as usize + source_column as usize];
                let at = (row as usize * width as usize + column as usize) * 4;
                data[at..at + 4].copy_from_slice(&unpremultiply(pixel));
            }
        }
        data
    }

    // writes straight RGBA from an image data's dirty rectangle, replacing what was there
    fn put_image_data(&mut self, data: &[u8], size: (u32, u32), at: (i64, i64), dirty: Rect4) {
        let (x, y, width, height) = normalized(dirty);
        let (left, top) = (x.max(0.0) as i64, y.max(0.0) as i64);
        let right = ((x + width) as i64).min(i64::from(size.0));
        let bottom = ((y + height) as i64).min(i64::from(size.1));
        let pixels = Rc::make_mut(&mut self.pixels);
        for row in top..bottom {
            let target_row = at.1 + row;
            if !(0..i64::from(self.height)).contains(&target_row) {
                continue;
            }
            for column in left..right {
                let target_column = at.0 + column;
                if !(0..i64::from(self.width)).contains(&target_column) {
                    continue;
                }
                let from = (row as usize * size.0 as usize + column as usize) * 4;
                let pixel = [data[from], data[from + 1], data[from + 2], data[from + 3]];
                pixels[target_row as usize * self.width as usize + target_column as usize] =
                    premultiply(pixel);
            }
        }
    }
}

// the bitmap size a canvas element's width and height attributes ask for
pub(crate) fn canvas_size(document: &Document, node: NodeId) -> (u32, u32) {
    let side = |name: &str, default: u32| {
        document
            .attribute(node, name)
            .and_then(non_negative_integer)
            .unwrap_or(default)
    };
    (side("width", 300), side("height", 150))
}

// the HTML rules for parsing a non-negative integer, within the range a reflected
// unsigned long keeps
fn non_negative_integer(value: &str) -> Option<u32> {
    let digits = value.trim_start_matches(|character: char| character.is_ascii_whitespace());
    let digits = digits.strip_prefix('+').unwrap_or(digits);
    let end = digits
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end]
        .parse::<u32>()
        .ok()
        .filter(|&value| value <= i32::MAX as u32)
}

pub(crate) fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let word = chunk
            .iter()
            .zip([16, 8, 0])
            .fold(0_u32, |word, (&byte, shift)| {
                word | u32::from(byte) << shift
            });
        for index in 0..4 {
            text.push(if index <= chunk.len() {
                char::from(ALPHABET[(word >> (18 - 6 * index) & 63) as usize])
            } else {
                '='
            });
        }
    }
    text
}

pub(super) fn is_html(document: &Document, node: NodeId, name: &str) -> bool {
    document
        .element(node)
        .is_some_and(|element| element.name == name && element.namespace == Namespace::Html)
}

impl ScriptRuntime {
    pub(super) fn canvas_context(&mut self, node: NodeId) -> CanvasContextHandle {
        let (width, height) = canvas_size(&self.document.borrow(), node);
        self.canvas_contexts
            .entry(node)
            .or_insert_with(|| Rc::new(RefCell::new(CanvasContextData::new(node, width, height))))
            .clone()
    }

    // getContext("2d"): the same object for as long as script can tell
    pub(super) fn canvas_context_object(
        &mut self,
        canvas: Value,
        node: NodeId,
        options: &Value,
    ) -> Result<Value, ScriptError> {
        let created = !self.canvas_contexts.contains_key(&node);
        let data = self.canvas_context(node);
        if created && matches!(options, Value::Object(_)) {
            let flag = |runtime: &mut Self, name: &str, default: bool| {
                Ok::<_, ScriptError>(match runtime.get_property(options, name)? {
                    Value::Undefined => default,
                    value => value.truthy(),
                })
            };
            let alpha = flag(self, "alpha", true)?;
            let desynchronized = flag(self, "desynchronized", false)?;
            let will_read_frequently = flag(self, "willReadFrequently", false)?;
            let color_space = match self.get_property(options, "colorSpace")? {
                Value::Undefined => "srgb",
                value => match self.coerce_string(value)?.as_str() {
                    "srgb" => "srgb",
                    "display-p3" => "display-p3",
                    other => {
                        return Err(self.type_error(format!(
                            "Failed to execute 'getContext' on 'HTMLCanvasElement': The provided value '{other}' is not a valid enum value of type PredefinedColorSpace."
                        )));
                    }
                },
            };
            data.borrow_mut().settings = Settings {
                alpha,
                color_space,
                desynchronized,
                will_read_frequently,
            };
        }
        let known = data.borrow().object.as_ref().and_then(ObjectWeak::upgrade);
        if let Some(object) = known {
            return Ok(Value::Object(object));
        }
        let interface = match canvas {
            Value::Element(_) => "CanvasRenderingContext2D",
            _ => "OffscreenCanvasRenderingContext2D",
        };
        let object = new_object(JsObject::with_prototype(
            Some(self.intrinsics.hosts[interface].clone()),
            ObjectClass::Canvas2d(Rc::new(Context2d {
                canvas,
                data: data.clone(),
            })),
        ));
        data.borrow_mut().object = Some(object.downgrade());
        Ok(Value::Object(object))
    }

    // a context keeps its canvas, so it is a root only while something else holds that canvas:
    // otherwise neither of a detached pair could ever be freed
    pub(super) fn trace_canvas_contexts(
        &self,
        tracer: &mut heap::Tracer,
        trees: &mut HashMap<NodeId, bool>,
    ) {
        for (node, context) in &self.canvas_contexts {
            let context = context.borrow();
            context.trace(tracer);
            if let Some(object) = context.object.as_ref().and_then(ObjectWeak::upgrade)
                && !tracer.defers_node(*node)
                && self.tree_held(*node, trees)
            {
                tracer.mark_object(object);
            }
        }
        for (node, renderer) in &self.bitmap_renderers {
            if let Some(object) = renderer.object.upgrade()
                && !tracer.defers_node(*node)
                && self.tree_held(*node, trees)
            {
                tracer.mark_object(object);
            }
        }
    }

    // the objects of the 2d and bitmaprenderer contexts of the canvases among the nodes
    pub(super) fn contexts_of(&self, nodes: &[NodeId]) -> Vec<ObjectHandle> {
        if self.canvas_contexts.is_empty() && self.bitmap_renderers.is_empty() {
            return Vec::new();
        }
        let object = |node: &NodeId| {
            let drawing = self.canvas_contexts.get(node);
            let shown = self.bitmap_renderers.get(node);
            (drawing.and_then(|context| context.borrow().object.as_ref()?.upgrade()))
                .or_else(|| shown?.object.upgrade())
        };
        nodes.iter().filter_map(object).collect()
    }

    // whether anything but its contexts reaches a canvas: it is in the document, or something
    // besides its handle and a context holds a node of its detached tree, which keeps the
    // whole tree; `trees` keeps the answer for each tree's root through one collection
    pub(super) fn tree_held(&self, node: NodeId, trees: &mut HashMap<NodeId, bool>) -> bool {
        let document = self.document.borrow();
        if document.is_connected(node) {
            return true;
        }
        let root = document.shadow_including_root(node);
        if let Some(&held) = trees.get(&root) {
            return held;
        }
        let handles = self.node_handles.borrow();
        let held = document.subtree(root).into_iter().any(|member| {
            handles.get(&member).is_some_and(|handle| {
                Rc::strong_count(handle)
                    > 1 + usize::from(self.context_holds_canvas(member))
                        + usize::from(
                            self.adopted_sheets
                                .get(&member)
                                .is_some_and(|list| list.proxy().is_some()),
                        )
            })
        });
        trees.insert(root, held);
        held
    }

    // whether a context of the canvas holds a reference to its handle, through the element
    // or the OffscreenCanvas standing in front of it
    fn context_holds_canvas(&self, node: NodeId) -> bool {
        let two_d = self.canvas_contexts.get(&node).is_some_and(|context| {
            context
                .borrow()
                .object
                .as_ref()
                .and_then(ObjectWeak::upgrade)
                .is_some()
        });
        let renderer = self
            .bitmap_renderers
            .get(&node)
            .is_some_and(|renderer| renderer.object.is_alive());
        two_d
            || renderer
            || self.webgl_contexts.contains_key(&node)
            || self.has_webgpu_context(node)
    }

    pub(super) fn call_canvas(
        &mut self,
        member: CanvasMember,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let context = match this {
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::Canvas2d(context) => Some(context.clone()),
                _ => None,
            },
            _ => None,
        };
        let Some(context) = context else {
            return Err(self.type_error("Illegal invocation"));
        };
        match member {
            CanvasMember::Call(name) => self.call_canvas_method(&context.data, name, arguments),
            CanvasMember::Get("canvas") => Ok(context.canvas.clone()),
            CanvasMember::Get(name) => Ok(canvas_attribute(&context.data, name)),
            CanvasMember::Set(name) => {
                let value = arguments.first().cloned().unwrap_or(Value::Undefined);
                self.set_canvas_attribute(&context.data, name, value)?;
                Ok(Value::Undefined)
            }
        }
    }

    // setting width or height, even to the value it had, clears the bitmap and the context
    pub(super) fn reset_canvas(&mut self, node: NodeId) {
        self.resize_webgl(node);
        self.resize_webgpu(node);
        let Some(context) = self.canvas_contexts.get(&node) else {
            return;
        };
        let (width, height) = canvas_size(&self.document.borrow(), node);
        let mut context = context.borrow_mut();
        let smoothing = (context.smoothing_enabled, context.smoothing_quality);
        let (object, settings) = (context.object.take(), context.settings.clone());
        *context = CanvasContextData::new(node, width, height);
        (context.smoothing_enabled, context.smoothing_quality) = smoothing;
        (context.object, context.settings) = (object, settings);
    }

    // a layer for each connected canvas with a bitmap, for paint to place like an img
    pub(crate) fn canvas_layers(&self) -> Vec<ImageLayer> {
        let mut layers = self.webgl_layers();
        layers.extend(self.webgpu_layers());
        let document = self.document.borrow();
        let drawn = self
            .canvas_contexts
            .values()
            .filter_map(|context| {
                let mut context = context.borrow_mut();
                let node = context.node;
                if !document.is_connected(node) {
                    return None;
                }
                Some((node, context.present(true)?))
            })
            .chain(
                self.canvas_links
                    .pictures()
                    .chain(
                        self.bitmap_renderers
                            .iter()
                            .filter_map(|(&node, renderer)| Some((node, renderer.shown.clone()?))),
                    )
                    .filter(|(node, _)| document.is_connected(*node)),
            )
            .map(|(node, image)| ImageLayer {
                node,
                image,
                background: None,
                captions: None,
            });
        layers.extend(drawn);
        layers
    }

    // what paint would show for a canvas a context draws
    pub(super) fn present_canvas(&self, node: NodeId) -> Option<Arc<Image>> {
        match self.canvas_contexts.get(&node) {
            Some(context) => context.borrow_mut().present(false),
            None => self
                .present_webgl(node)
                .or_else(|| self.present_webgpu(node))
                .or_else(|| self.bitmap_renderers.get(&node)?.shown.clone()),
        }
    }

    pub(super) fn canvas_has_context(&self, node: NodeId) -> bool {
        self.canvas_contexts.contains_key(&node) || self.canvas_has_other_context(node)
    }

    // whether the canvas has a context of a kind other than "2d"
    pub(super) fn canvas_has_other_context(&self, node: NodeId) -> bool {
        self.has_webgl_context(node)
            || self.has_webgpu_context(node)
            || self.bitmap_renderers.contains_key(&node)
    }

    pub(super) fn canvas_is_tainted(&self, node: NodeId) -> bool {
        self.canvas_contexts
            .get(&node)
            .is_some_and(|context| context.borrow().tainted)
            || self.canvas_links.is_tainted(node)
            || self.renderer_is_tainted(node)
    }

    fn renderer_is_tainted(&self, node: NodeId) -> bool {
        self.bitmap_renderers
            .get(&node)
            .is_some_and(|renderer| renderer.tainted)
    }

    // getContext("bitmaprenderer")
    pub(super) fn bitmap_renderer(
        &mut self,
        canvas: Value,
        node: NodeId,
        options: &Value,
    ) -> Result<Value, ScriptError> {
        if let Some(object) = self
            .bitmap_renderers
            .get(&node)
            .and_then(|renderer| renderer.object.upgrade())
        {
            return Ok(Value::Object(object));
        }
        if !self.bitmap_renderers.contains_key(&node) && self.canvas_has_context(node) {
            return Ok(Value::Null);
        }
        let alpha = is_primitive(options)
            || match self.get_property(options, "alpha")? {
                Value::Undefined => true,
                alpha => alpha.truthy(),
            };
        let object = new_object(JsObject::with_prototype(
            Some(self.intrinsics.hosts["ImageBitmapRenderingContext"].clone()),
            ObjectClass::Ordinary,
        ));
        object
            .borrow_mut()
            .define(renderer_canvas_key(), Property::hidden(canvas));
        self.bitmap_renderers
            .entry(node)
            .or_insert_with(|| BitmapRenderer {
                object: object.downgrade(),
                alpha,
                shown: None,
                tainted: false,
            })
            .object = object.downgrade();
        Ok(Value::Object(object))
    }

    // the canvas a "bitmaprenderer" context draws, as script sees it and as an element
    pub(super) fn renderer_canvas(&mut self, this: &Value) -> Result<(Value, NodeId), ScriptError> {
        let canvas = match this {
            Value::Object(object) => object.borrow().get(&renderer_canvas_key()).cloned(),
            _ => None,
        };
        let node = match &canvas {
            Some(Value::Element(handle)) => Some(handle.id),
            Some(canvas) => Self::offscreen_element(canvas).map(|handle| handle.id),
            None => None,
        };
        match (canvas, node) {
            (Some(canvas), Some(node)) => Ok((canvas, node)),
            _ => Err(self.type_error("Illegal invocation")),
        }
    }

    // transferFromImageBitmap: the canvas shows the bitmap, which is left closed
    pub(super) fn show_image_bitmap(
        &mut self,
        this: &Value,
        bitmap: Option<&Value>,
    ) -> Result<Value, ScriptError> {
        const PREFIX: &str =
            "Failed to execute 'transferFromImageBitmap' on 'ImageBitmapRenderingContext'";
        let (_, node) = self.renderer_canvas(this)?;
        let held = match bitmap {
            None => {
                return Err(self.type_error(format!(
                    "{PREFIX}: 1 argument required, but only 0 present."
                )));
            }
            Some(Value::Null | Value::Undefined) => None,
            Some(Value::Object(object)) => match &object.borrow().class {
                ObjectClass::ImageBitmap(held) => Some(held.clone()),
                _ => None,
            },
            Some(_) => None,
        };
        if held.is_none() && !matches!(bitmap, Some(Value::Null | Value::Undefined)) {
            return Err(self.type_error(format!(
                "{PREFIX}: parameter 1 is not of type 'ImageBitmap'."
            )));
        }
        let mut shown = None;
        let tainted = held.as_ref().is_some_and(|held| held.tainted);
        if let Some(held) = held {
            let Some(bitmap) = held.pixels.borrow_mut().take() else {
                return Err(self.throw_value(dom_exception(
                    "InvalidStateError",
                    &format!("{PREFIX}: The input ImageBitmap has been detached"),
                )));
            };
            shown = Some(bitmap);
        }
        if let Some(renderer) = self.bitmap_renderers.get_mut(&node) {
            if let Some(bitmap) = shown.as_mut().filter(|_| !renderer.alpha) {
                bitmap.make_opaque();
            }
            renderer.shown = shown.map(|bitmap| Arc::new(bitmap.to_image(false)));
            renderer.tainted = tainted;
        }
        Ok(Value::Undefined)
    }

    // leaves the size of what a "bitmaprenderer" canvas showed, as transferToImageBitmap does
    pub(super) fn blank_renderer(&mut self, node: NodeId) {
        if let Some(renderer) = self.bitmap_renderers.get_mut(&node)
            && let Some(shown) = &renderer.shown
        {
            let blank = Bitmap::new(shown.width, shown.height);
            renderer.shown = Some(Arc::new(blank.to_image(false)));
            renderer.tainted = false;
        }
    }

    pub(super) fn canvas_element_member(
        &mut self,
        handle: &ElementHandle,
        name: &str,
        value: Option<Value>,
    ) -> Result<Value, ScriptError> {
        let node = handle.id;
        if value.is_some() && self.canvas_links.is_placeholder(node) {
            return Err(self.throw_value(dom_exception(
                "InvalidStateError",
                &format!(
                    "Failed to set the '{name}' property on 'HTMLCanvasElement': Cannot resize canvas after call to transferControlToOffscreen()."
                ),
            )));
        }
        let (width, height) = canvas_size(&self.document.borrow(), node);
        Ok(match (name, value) {
            ("width", None) => Value::Number(f64::from(width)),
            ("height", None) => Value::Number(f64::from(height)),
            (_, Some(value)) => {
                let size = self.coerce_uint32(value)?;
                let default = if name == "width" { 300 } else { 150 };
                let size = if size > i32::MAX as u32 {
                    default
                } else {
                    size
                };
                self.set_element_attribute(handle, name, size.to_string());
                Value::Undefined
            }
            _ => Value::Undefined,
        })
    }

    // the encoder an export type picks: JPEG and WebP as named, PNG for anything else
    fn export_mime(&mut self, value: Option<&Value>) -> Result<&'static str, ScriptError> {
        Ok(match value {
            None | Some(Value::Undefined) => "image/png",
            Some(value) => match self
                .coerce_string(value.clone())?
                .to_ascii_lowercase()
                .as_str()
            {
                "image/jpeg" => "image/jpeg",
                "image/webp" => "image/webp",
                _ => "image/png",
            },
        })
    }

    // toDataURL(type, quality) and toBlob(callback, type, quality); types other than PNG,
    // JPEG and WebP fall back to PNG, and quality outside 0 to 1 means Chromium's default of 92
    pub(super) fn export_canvas(
        &mut self,
        node: NodeId,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let callback = arguments.first().cloned().unwrap_or(Value::Undefined);
        if name == "toBlob" && !is_callable(&callback) {
            return Err(self.type_error(
                "Failed to execute 'toBlob' on 'HTMLCanvasElement': parameter 1 is not of type 'BlobCallback'.",
            ));
        }
        let options = arguments
            .get(usize::from(name == "toBlob")..)
            .unwrap_or_default();
        let mime = self.export_mime(options.first())?;
        let quality = match options.get(1) {
            Some(&Value::Number(quality)) if (0.0..=1.0).contains(&quality) => {
                (quality * 100.0 + 0.5) as u8
            }
            _ => 92,
        };
        if self.canvas_is_tainted(node) {
            return Err(self.throw_value(dom_exception(
                "SecurityError",
                &format!(
                    "Failed to execute '{name}' on 'HTMLCanvasElement': Tainted canvases may not be exported."
                ),
            )));
        }
        let encoded = match self.canvas_bitmap(node) {
            Some(bitmap) => bitmap.encode(mime, quality),
            None => {
                let (width, height) = canvas_size(&self.document.borrow(), node);
                Bitmap::new(width, height).encode(mime, quality)
            }
        };
        if name == "toDataURL" {
            return Ok(Value::String(
                encoded
                    .map_or_else(
                        || "data:,".to_string(),
                        |bytes| format!("data:{mime};base64,{}", base64(&bytes)),
                    )
                    .into(),
            ));
        }
        let blob = encoded.map_or(Value::Null, |bytes| {
            Value::Blob(Rc::new(BlobData {
                bytes,
                mime_type: mime.to_string(),
            }))
        });
        self.schedule_callback(callback, vec![blob]);
        Ok(Value::Undefined)
    }

    // the fonts the page lays out with, or the built-in face where there is no page
    pub(super) fn canvas_fonts(&self) -> Rc<crate::font::FontSet> {
        self.layout_inputs
            .as_ref()
            .map_or_else(crate::font::active_fonts, |inputs| {
                inputs.borrow().fonts.clone()
            })
    }

    // a line of text in the context's font: how wide it sets, and how far its face reaches
    // above and below the baseline
    fn canvas_line(
        &mut self,
        context: &CanvasContextHandle,
        text: &str,
        fonts: &crate::font::FontSet,
    ) -> CanvasLine {
        let (node, direction) = {
            let ctx = context.borrow();
            (ctx.node, ctx.state.direction)
        };
        let rtl = match direction {
            "rtl" => true,
            "inherit" => {
                self.refresh_stylesheet();
                let bidi = self.document.borrow().has_bidi_content()
                    || self
                        .layout_inputs
                        .as_ref()
                        .is_some_and(|inputs| inputs.borrow().stylesheet.has_bidi_properties());
                bidi && self
                    .with_computed_styles(Some(node), |sheet, document, state| {
                        sheet
                            .computed_style(document, node, state)
                            .map(|(style, _)| style.rtl)
                    })
                    .unwrap_or(false)
            }
            _ => false,
        };
        let ctx = context.borrow();
        let state = &ctx.state;
        let (_, size, stack, mut style) = state.font;
        style.features.no_kerning = state.font_kerning == "none";
        let options = crate::font::LineOptions {
            rtl,
            letter_spacing: state.letter_spacing.1,
            word_spacing: state.word_spacing.1,
            split_words: true,
        };
        let spaces = ['\t', '\n', '\r', '\u{c}'];
        let normalized;
        let text = if text.contains(spaces) {
            normalized = text.replace(spaces, " ");
            &normalized
        } else {
            text
        };
        let run = fonts.shape_line(text, stack, size, style, options);
        let metrics = fonts.metrics(stack, size, style);
        let ascent = metrics.ascent();
        let descent = metrics.content_height() - ascent;
        let (em_ascent, em_descent) = metrics.em_box();
        let align = match (state.text_align, rtl) {
            ("center", _) => run.width / 2.0,
            ("right", _) | ("start", true) | ("end", false) => run.width,
            _ => 0.0,
        };
        let baseline = match state.text_baseline {
            "top" => em_ascent,
            "hanging" => ascent * 0.8,
            "middle" => (em_ascent - em_descent) * 0.5,
            "bottom" => -em_descent,
            "ideographic" => -descent,
            _ => 0.0,
        };
        CanvasLine {
            run,
            size,
            align,
            baseline,
            ascent,
            descent,
            em_ascent,
            em_descent,
        }
    }

    fn draw_canvas_text(
        &mut self,
        context: &CanvasContextHandle,
        text: &str,
        (x, y): (f32, f32),
        max_width: Option<f32>,
        stroke: bool,
    ) {
        let fonts = self.canvas_fonts();
        let _active = crate::font::use_fonts(fonts.clone(), 1.0);
        let line = self.canvas_line(context, text, &fonts);
        let mut context = context.borrow_mut();
        let state = context.state.clone();
        let shaped = &line.run;
        let size = line.size;
        let squeeze = max_width
            .filter(|&w| w < shaped.width)
            .map_or(1.0, |w| w / shaped.width);
        let x = x - line.align * squeeze;
        let y = y + line.baseline;
        let [a, b, c, d, _, _] = state.transform;
        let upright = b == 0.0 && c == 0.0 && a == d && a > 0.0 && !stroke;
        if upright && squeeze == 1.0 && !fonts.is_builtin() {
            let device_size = size * a;
            let filtered = context.begin_filter();
            let origin = context.place((x, y));
            let (canvas_width, canvas_height) = context.size();
            // the line casts one shadow, so the glyphs gather before any of them is laid
            let mut glyphs = Vec::new();
            let mut colors = Vec::new();
            let foreground = match state.fill_style {
                Paint::Color(c) => Color { alpha: 255, ..c },
                _ => Color::BLACK,
            };
            for (index, glyph) in shaped.glyphs.iter().enumerate() {
                let Some(face) = &glyph.face else {
                    continue;
                };
                let (ox, oy) = shaped.offset(index, glyph.rtl);
                let pen = ((origin.0 + (glyph.x + ox) * a) * 4.0).round() / 4.0;
                let colored = fonts.color_glyph(face, glyph.glyph, device_size, pen, foreground);
                let (width, height, bearing, ascent, mono) = if let Some(bitmap) = &colored {
                    (bitmap.width, bitmap.height, bitmap.left, bitmap.top, None)
                } else if let Some(bitmap) =
                    fonts.text_glyph(face, glyph.glyph, device_size, pen, 0.0)
                {
                    (
                        bitmap.width,
                        bitmap.height,
                        bitmap.left,
                        bitmap.top,
                        Some(bitmap),
                    )
                } else {
                    continue;
                };
                let (left, top) = (
                    (pen.floor() as i32).saturating_add(bearing),
                    ((origin.1 - oy * a).round() as i32).saturating_add(ascent),
                );
                let columns =
                    left.max(0)..left.saturating_add(width as i32).min(canvas_width as i32);
                let rows = top.max(0)..top.saturating_add(height as i32).min(canvas_height as i32);
                if columns.is_empty() || rows.is_empty() {
                    continue;
                }
                let mut values = Vec::with_capacity(columns.len() * rows.len());
                if let Some(bitmap) = mono {
                    let channels = if bitmap.subpixels { 3 } else { 1 };
                    for row in rows.clone() {
                        for column in columns.clone() {
                            let at = ((row - top) as usize * width + (column - left) as usize)
                                * channels;
                            let sum: u32 = bitmap.coverage[at..at + channels]
                                .iter()
                                .map(|&value| u32::from(value))
                                .sum();
                            values.push((sum / channels as u32) as u8);
                        }
                    }
                } else if let Some(bitmap) = colored {
                    let mut pixels = Vec::with_capacity(columns.len() * rows.len());
                    for row in rows.clone() {
                        let start = (row - top) as usize * width + (columns.start - left) as usize;
                        let part = &bitmap.pixels[start..start + columns.len()];
                        pixels.extend_from_slice(part);
                        values.extend(part.iter().map(|c| c.alpha));
                    }
                    colors.push((glyphs.len(), pixels));
                }
                glyphs.push(Coverage {
                    left: columns.start,
                    top: rows.start,
                    width: columns.len(),
                    values,
                });
            }
            if !colors.is_empty() {
                context.draw_color_line(&glyphs, colors, &state.fill_style);
                context.end_filter(filtered);
                return;
            }
            if context.casts_shadow()
                && let Some(shadow) =
                    line_coverage(&glyphs, text_gamma(&Paint::Color(state.shadow_color)))
            {
                context.cast_shadow(&shadow, &state.fill_style);
            }
            let gamma = text_gamma(&state.fill_style);
            if context.state.composite.reaches_everywhere() {
                context.lay(line_coverage(&glyphs, gamma), &state.fill_style);
            } else {
                for mut glyph in glyphs {
                    for value in &mut glyph.values {
                        *value = gamma[*value as usize];
                    }
                    context.lay(Some(glyph), &state.fill_style);
                }
            }
            context.end_filter(filtered);
            return;
        }
        // the outlines as a path in user space, each glyph where the line sets it
        let mut path = Vec::new();
        for (index, glyph) in shaped.glyphs.iter().enumerate() {
            let Some(face) = &glyph.face else {
                continue;
            };
            let (ox, oy) = shaped.offset(index, glyph.rtl);
            let mut last = None;
            for (from, to) in crate::font::glyph_edges(&face.face, glyph.glyph, size) {
                let at =
                    |point: (f32, f32)| (x + (glyph.x + ox + point.0) * squeeze, y - oy + point.1);
                if last != Some(from) {
                    path.push(Segment::Move(at(from)));
                }
                path.push(Segment::Line(at(to)));
                last = Some(to);
            }
        }
        let pen = stroke.then(|| Pen {
            width: state.line_width,
            cap: state.cap,
            join: state.join,
            miter_limit: state.miter_limit,
            dash: &state.dash,
            dash_offset: state.dash_offset,
        });
        let filtered = context.begin_filter();
        let size = context.size();
        let transform = context.state.transform;
        let coverage = crate::svg::path_coverage(&path, transform, pen, false, size);
        let paint = if stroke {
            &state.stroke_style
        } else {
            &state.fill_style
        };
        context.paint(coverage, paint);
        context.end_filter(filtered);
    }

    fn set_canvas_attribute(
        &mut self,
        context: &CanvasContextHandle,
        name: &str,
        value: Value,
    ) -> Result<(), ScriptError> {
        match name {
            "imageSmoothingEnabled" => context.borrow_mut().smoothing_enabled = value.truthy(),
            "lineWidth" | "miterLimit" | "lineDashOffset" | "globalAlpha" | "shadowBlur"
            | "shadowOffsetX" | "shadowOffsetY" => {
                let number = self.coerce_number(value)? as f32;
                context.borrow_mut().set_drawing_property(name, "", number);
            }
            _ if self.set_canvas_gradient(context, name, &value) => {}
            _ => {
                let text = self.coerce_string(value)?;
                if name == "imageSmoothingQuality" {
                    Self::set_canvas_smoothing_quality(context, &text);
                } else {
                    context
                        .borrow_mut()
                        .set_drawing_property(name, &text, f32::NAN);
                }
            }
        }
        Ok(())
    }

    // a fill or stroke style given as a gradient the context made; anything else is a colour
    fn set_canvas_gradient(
        &mut self,
        context: &CanvasContextHandle,
        property: &str,
        value: &Value,
    ) -> bool {
        if !matches!(property, "fillStyle" | "strokeStyle") || !matches!(value, Value::Object(_)) {
            return false;
        }
        let paint = match (
            self.get_property(value, "addColorStop"),
            self.get_property(value, "setTransform"),
        ) {
            (Ok(Value::Builtin(b)), _)
                if matches!(b.as_ref(), Builtin::CanvasGradientAddColorStop(_)) =>
            {
                let Builtin::CanvasGradientAddColorStop(gradient) = b.as_ref() else {
                    unreachable!()
                };
                Paint::Gradient(gradient.clone(), value.clone())
            }
            (_, Ok(Value::Builtin(b)))
                if matches!(b.as_ref(), Builtin::CanvasPatternSetTransform(_)) =>
            {
                let Builtin::CanvasPatternSetTransform(pattern) = b.as_ref() else {
                    unreachable!()
                };
                Paint::Pattern(pattern.clone(), value.clone())
            }
            _ => return false,
        };
        let mut context = context.borrow_mut();
        context.tainted |= matches!(&paint, Paint::Pattern(pattern, _) if pattern.tainted);
        match property {
            "fillStyle" => context.state.fill_style = paint,
            _ => context.state.stroke_style = paint,
        }
        true
    }

    // createPattern(image, repetition): null while the image has nothing to show
    fn create_pattern(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        if arguments.len() < 2 {
            return Err(self.type_error(format!(
                "Failed to execute 'createPattern' on 'CanvasRenderingContext2D': 2 arguments required, but only {} present.",
                arguments.len()
            )));
        }
        let repetition = match &arguments[1] {
            Value::Null => String::new(),
            value => self.coerce_string(value.clone())?,
        };
        let repeat = match repetition.as_str() {
            "" | "repeat" => (true, true),
            "repeat-x" => (true, false),
            "repeat-y" => (false, true),
            "no-repeat" => (false, false),
            _ => {
                return Err(self.throw_value(dom_exception(
                    "SyntaxError",
                    &format!("Failed to execute 'createPattern' on 'CanvasRenderingContext2D': The provided type ('{repetition}') is not one of 'repeat', 'no-repeat', 'repeat-x', or 'repeat-y'."),
                )));
            }
        };
        let Some((bitmap, _)) = self.canvas_source(&arguments[0])? else {
            return Ok(Value::Null);
        };
        let pattern = Rc::new(Pattern {
            bitmap,
            repeat,
            transform: Cell::new(IDENTITY),
            tainted: self.source_is_tainted(&arguments[0]),
        });
        Ok(self.host_object(pattern_object(pattern), "CanvasPattern"))
    }

    // CanvasPattern.setTransform(matrix): a DOMMatrix2DInit, the identity when left out
    pub(super) fn set_pattern_transform(
        &mut self,
        pattern: &PatternHandle,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let mut matrix = IDENTITY;
        if let Some(init @ Value::Object(_)) = arguments.first() {
            for (index, (short, long)) in [
                ("a", "m11"),
                ("b", "m12"),
                ("c", "m21"),
                ("d", "m22"),
                ("e", "m41"),
                ("f", "m42"),
            ]
            .into_iter()
            .enumerate()
            {
                let value = match self.get_property(init, short)? {
                    Value::Undefined => self.get_property(init, long)?,
                    value => value,
                };
                if !matches!(value, Value::Undefined) {
                    matrix[index] = self.coerce_number(value)? as f32;
                }
            }
        }
        if matrix.iter().all(|value| value.is_finite()) {
            pattern.transform.set(matrix);
        }
        Ok(Value::Undefined)
    }

    // addColorStop(offset, colour): stops stay in offset order, a later one after its equals
    pub(super) fn add_color_stop(
        &mut self,
        gradient: &GradientHandle,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let offset = arguments.first().cloned().unwrap_or(Value::Undefined);
        let offset = self.coerce_number(offset)? as f32;
        if !(0.0..=1.0).contains(&offset) {
            return Err(self.throw_value(dom_exception(
                "IndexSizeError",
                "Failed to execute 'addColorStop' on 'CanvasGradient': The provided value is outside the range (0.0, 1.0).",
            )));
        }
        let text = arguments
            .get(1)
            .map(Value::string_value)
            .unwrap_or_default();
        let Some(color) = Color::parse(&text) else {
            return Err(self.throw_value(dom_exception(
                "SyntaxError",
                &format!(
                    "Failed to execute 'addColorStop' on 'CanvasGradient': The value provided ('{text}') could not be parsed as a color."
                ),
            )));
        };
        let mut gradient = gradient.borrow_mut();
        let at = gradient.stops.partition_point(|stop| stop.0 <= offset);
        gradient.stops.insert(at, (offset, color));
        Ok(Value::Undefined)
    }

    // an enum attribute ignores a value outside its set, as webidl has it
    fn set_canvas_smoothing_quality(context: &CanvasContextHandle, value: &str) {
        let quality = match value {
            "low" => Smoothing::Low,
            "medium" => Smoothing::Medium,
            "high" => Smoothing::High,
            _ => return,
        };
        context.borrow_mut().smoothing_quality = quality;
    }

    fn call_canvas_method(
        &mut self,
        context: &CanvasContextHandle,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        // how many numbers each of the path and transform calls takes
        let takes = match name {
            "scale" | "translate" | "moveTo" | "lineTo" => 2,
            "rotate" => 1,
            "transform" | "bezierCurveTo" => 6,
            "quadraticCurveTo" | "rect" | "strokeRect" | "fillRect" | "clearRect" => 4,
            "arc" | "arcTo" => 5,
            "ellipse" => 7,
            _ => 0,
        };
        if takes > 0 {
            let Some(numbers) = self.canvas_numbers(name, arguments, takes)? else {
                return Ok(Value::Undefined);
            };
            let n = |index: usize| numbers[index];
            let counterclockwise = arguments.get(takes).is_some_and(Value::truthy);
            let mut context = context.borrow_mut();
            let apply = |context: &mut CanvasContextData, matrix: Affine| {
                context.state.transform = crate::svg::multiply(context.state.transform, matrix);
            };
            match name {
                "scale" => apply(&mut context, [n(0), 0.0, 0.0, n(1), 0.0, 0.0]),
                "translate" => apply(&mut context, [1.0, 0.0, 0.0, 1.0, n(0), n(1)]),
                "rotate" => {
                    let (sin, cos) = n(0).sin_cos();
                    apply(&mut context, [cos, sin, -sin, cos, 0.0, 0.0]);
                }
                "transform" => apply(&mut context, [n(0), n(1), n(2), n(3), n(4), n(5)]),
                "moveTo" => context.move_to((n(0), n(1))),
                "lineTo" => context.line_to((n(0), n(1))),
                "bezierCurveTo" => context.cubic_to((n(0), n(1)), (n(2), n(3)), (n(4), n(5))),
                "quadraticCurveTo" => context.quadratic_to((n(0), n(1)), (n(2), n(3))),
                "rect" => context.rect((n(0), n(1), n(2), n(3))),
                "arcTo" => {
                    if n(4) < 0.0 {
                        drop(context);
                        return Err(self.throw_value(dom_exception(
                            "IndexSizeError",
                            "Failed to execute 'arcTo' on 'CanvasRenderingContext2D': The radius provided is negative.",
                        )));
                    }
                    context.arc_to((n(0), n(1)), (n(2), n(3)), n(4));
                }
                "arc" | "ellipse" => {
                    let (radii, rotation, angles) = match name {
                        "arc" => ((n(2), n(2)), 0.0, (n(3), n(4))),
                        _ => ((n(2), n(3)), n(4), (n(5), n(6))),
                    };
                    if radii.0 < 0.0 || radii.1 < 0.0 {
                        drop(context);
                        return Err(self.throw_value(dom_exception(
                            "IndexSizeError",
                            &format!(
                                "Failed to execute '{name}' on 'CanvasRenderingContext2D': The radius provided is negative."
                            ),
                        )));
                    }
                    context.arc((n(0), n(1)), radii, rotation, angles, counterclockwise);
                }
                "strokeRect" => {
                    let path = context.rect_path((n(0), n(1), n(2), n(3)));
                    context.stroke_path(&path);
                }
                "fillRect" if context.plain().is_some() => {
                    let fill = context.plain().unwrap_or(Color::BLACK);
                    context.bitmap.fill_rect((n(0), n(1), n(2), n(3)), fill);
                    context.snapshots = Default::default();
                }
                "fillRect" => {
                    let path = context.rect_path((n(0), n(1), n(2), n(3)));
                    context.fill_path(&path, false);
                }
                "clearRect"
                    if context.state.transform == IDENTITY && context.state.clip.is_none() =>
                {
                    context.bitmap.clear_rect((n(0), n(1), n(2), n(3)));
                    context.snapshots = Default::default();
                }
                _ => {
                    let path = context.rect_path((n(0), n(1), n(2), n(3)));
                    let size = context.size();
                    if let Some(coverage) =
                        crate::svg::path_coverage(&path, IDENTITY, None, false, size)
                    {
                        let stride = size.0 as usize;
                        let clip = context.state.clip.clone();
                        let pixels = Rc::make_mut(&mut context.bitmap.pixels);
                        each_covered(&coverage, |x, y, value| {
                            let reach = clip.as_ref().map_or(255, |clip| clip.at(x, y));
                            let pixel = &mut pixels[y * stride + x];
                            *pixel = scale(*pixel, 255 - mul255(value.into(), reach.into()));
                        });
                        context.snapshots = Default::default();
                    }
                }
            }
            return Ok(Value::Undefined);
        }
        match name {
            // back to a cleared bitmap and the default state, keeping what getContext asked for
            "reset" => {
                let mut context = context.borrow_mut();
                let (width, height) = context.size();
                let fresh = CanvasContextData::new(context.node, width, height);
                let (object, settings, tainted) = (
                    context.object.take(),
                    context.settings.clone(),
                    context.tainted,
                );
                *context = fresh;
                (context.object, context.settings, context.tainted) = (object, settings, tainted);
                Ok(Value::Undefined)
            }
            "isContextLost" => Ok(Value::Bool(false)),
            "getContextAttributes" => {
                let settings = context.borrow().settings.clone();
                let tone_mapping =
                    plain_object([("mode".to_string(), Value::String("standard".into()))]);
                Ok(plain_object([
                    ("alpha".to_string(), Value::Bool(settings.alpha)),
                    (
                        "colorSpace".to_string(),
                        Value::String(settings.color_space.into()),
                    ),
                    ("colorType".to_string(), Value::String("unorm8".into())),
                    (
                        "desynchronized".to_string(),
                        Value::Bool(settings.desynchronized),
                    ),
                    ("toneMapping".to_string(), tone_mapping),
                    (
                        "willReadFrequently".to_string(),
                        Value::Bool(settings.will_read_frequently),
                    ),
                ]))
            }
            "save" => {
                let mut context = context.borrow_mut();
                let state = context.state.clone();
                context.saved.push(state);
                Ok(Value::Undefined)
            }
            "restore" => {
                let mut context = context.borrow_mut();
                if let Some(state) = context.saved.pop() {
                    context.state = state;
                }
                Ok(Value::Undefined)
            }
            "resetTransform" => {
                context.borrow_mut().state.transform = IDENTITY;
                Ok(Value::Undefined)
            }
            // six numbers, a matrix that names them a to f, or nothing for the identity
            "setTransform" => {
                let mut matrix = IDENTITY;
                let first = arguments.first().cloned().unwrap_or(Value::Undefined);
                let named = matches!(first, Value::Object(_));
                if named || arguments.len() >= 6 {
                    for (index, key) in ["a", "b", "c", "d", "e", "f"].into_iter().enumerate() {
                        let value = match named {
                            true => self.get_property(&first, key)?,
                            false => arguments[index].clone(),
                        };
                        matrix[index] = self.coerce_number(value)? as f32;
                    }
                }
                if matrix.iter().all(|value| value.is_finite()) {
                    context.borrow_mut().state.transform = matrix;
                }
                Ok(Value::Undefined)
            }
            "getTransform" => {
                let matrix = context.borrow().state.transform;
                Ok(self.matrix_2d(matrix.map(f64::from)))
            }
            "beginPath" => {
                let mut context = context.borrow_mut();
                context.path.clear();
                context.pen = None;
                Ok(Value::Undefined)
            }
            "closePath" => {
                context.borrow_mut().close_path();
                Ok(Value::Undefined)
            }
            "fill" => {
                let even_odd = arguments
                    .iter()
                    .any(|argument| argument.string_value() == "evenodd");
                let given = arguments.first().and_then(Self::path_of);
                let mut context = context.borrow_mut();
                match given {
                    Some(ops) => {
                        let path = context.path_from(&ops.borrow());
                        context.fill_path(&path, even_odd);
                    }
                    None => {
                        let path = std::mem::take(&mut context.path);
                        context.fill_path(&path, even_odd);
                        context.path = path;
                    }
                }
                Ok(Value::Undefined)
            }
            "stroke" => {
                let given = arguments.first().and_then(Self::path_of);
                let mut context = context.borrow_mut();
                match given {
                    Some(ops) => {
                        let path = context.path_from(&ops.borrow());
                        context.stroke_path(&path);
                    }
                    None => {
                        let path = std::mem::take(&mut context.path);
                        context.stroke_path(&path);
                        context.path = path;
                    }
                }
                Ok(Value::Undefined)
            }
            "roundRect" => {
                let Some(numbers) = self.canvas_numbers(name, arguments, 4)? else {
                    return Ok(Value::Undefined);
                };
                let Some(radii) = self.round_rect_radii("roundRect", arguments.get(4))? else {
                    return Ok(Value::Undefined);
                };
                context
                    .borrow_mut()
                    .round_rect((numbers[0], numbers[1], numbers[2], numbers[3]), radii);
                Ok(Value::Undefined)
            }
            "isPointInPath" | "isPointInStroke" => {
                let given = arguments.first().and_then(Self::path_of);
                let rest = if given.is_some() {
                    arguments.get(1..).unwrap_or_default()
                } else {
                    arguments
                };
                let Some(point) = self.canvas_numbers(name, rest, 2)? else {
                    return Ok(Value::Bool(false));
                };
                let even_odd = rest
                    .get(2)
                    .is_some_and(|rule| rule.string_value() == "evenodd");
                let mut context = context.borrow_mut();
                let inside = match given {
                    Some(ops) => {
                        let path = context.path_from(&ops.borrow());
                        context.hit(
                            &path,
                            (point[0], point[1]),
                            even_odd,
                            name == "isPointInStroke",
                        )
                    }
                    None => {
                        let path = std::mem::take(&mut context.path);
                        let hit = context.hit(
                            &path,
                            (point[0], point[1]),
                            even_odd,
                            name == "isPointInStroke",
                        );
                        context.path = path;
                        hit
                    }
                };
                Ok(Value::Bool(inside))
            }
            "fillText" | "strokeText" => {
                let text = arguments
                    .first()
                    .map(Value::string_value)
                    .unwrap_or_default();
                let rest = arguments.get(1..).unwrap_or_default();
                let count = if rest.len() > 2 { 3 } else { 2 };
                if let Some(args) = self.canvas_numbers(name, rest, count)? {
                    let width = args.get(2).copied();
                    if width.is_none_or(|w| w > 0.0) {
                        self.draw_canvas_text(
                            context,
                            &text,
                            (args[0], args[1]),
                            width,
                            name == "strokeText",
                        );
                    }
                }
                Ok(Value::Undefined)
            }
            "measureText" => {
                let text = arguments
                    .first()
                    .map(Value::string_value)
                    .unwrap_or_default();
                let fonts = self.canvas_fonts();
                let _active = crate::font::use_fonts(fonts.clone(), 1.0);
                let line = self.canvas_line(context, &text, &fonts);
                let [left, top, right, bottom] = line.ink(&fonts);
                let base = line.baseline;
                Ok(self.host_record(
                    "TextMetrics",
                    [
                        ("width", line.run.width),
                        ("actualBoundingBoxLeft", line.align - left),
                        ("actualBoundingBoxRight", right - line.align),
                        ("actualBoundingBoxAscent", -top - base),
                        ("actualBoundingBoxDescent", bottom + base),
                        ("fontBoundingBoxAscent", line.ascent - base),
                        ("fontBoundingBoxDescent", line.descent + base),
                        ("emHeightAscent", line.em_ascent - base),
                        ("emHeightDescent", line.em_descent + base),
                        ("hangingBaseline", line.ascent * 0.8 - base),
                        ("alphabeticBaseline", -base),
                        ("ideographicBaseline", -line.descent - base),
                    ]
                    .map(|(key, value)| (key, Value::Number(value.into()))),
                ))
            }
            "clip" => {
                let even_odd = arguments
                    .iter()
                    .any(|argument| argument.string_value() == "evenodd");
                let given = arguments.first().and_then(Self::path_of);
                let mut context = context.borrow_mut();
                match given {
                    Some(ops) => {
                        let path = context.path_from(&ops.borrow());
                        context.clip_to(&path, even_odd);
                    }
                    None => {
                        let path = std::mem::take(&mut context.path);
                        context.clip_to(&path, even_odd);
                        context.path = path;
                    }
                }
                Ok(Value::Undefined)
            }
            // an odd count repeats to make a whole pattern, and a negative or unreal length
            // leaves the pattern as it was
            "setLineDash" => {
                let list = arguments.first().cloned().unwrap_or(Value::Undefined);
                let mut dash = Vec::new();
                for length in self.iterate_to_vec(list)? {
                    dash.push(self.coerce_number(length)? as f32);
                }
                if dash
                    .iter()
                    .all(|length| length.is_finite() && *length >= 0.0)
                {
                    if dash.len() % 2 == 1 {
                        dash.extend_from_within(..);
                    }
                    context.borrow_mut().state.dash = dash;
                }
                Ok(Value::Undefined)
            }
            "getLineDash" => Ok(Self::new_array(
                context
                    .borrow()
                    .state
                    .dash
                    .iter()
                    .map(|&length| Value::Number(length.into()))
                    .collect(),
            )),
            "createLinearGradient" | "createRadialGradient" => {
                let radial = name == "createRadialGradient";
                let count = if radial { 6 } else { 4 };
                let Some(numbers) = self.canvas_numbers(name, arguments, count)? else {
                    return Err(self.type_error(format!(
                        "Failed to execute '{name}' on 'CanvasRenderingContext2D': The provided double value is non-finite."
                    )));
                };
                let (from, to) = match radial {
                    true => (
                        (numbers[0], numbers[1], numbers[2]),
                        (numbers[3], numbers[4], numbers[5]),
                    ),
                    false => ((numbers[0], numbers[1], 0.0), (numbers[2], numbers[3], 0.0)),
                };
                Ok(self.host_object(
                    gradient_object(Rc::new(RefCell::new(Gradient {
                        from,
                        to,
                        shape: if radial { Shape::Radial } else { Shape::Linear },
                        stops: Vec::new(),
                    }))),
                    "CanvasGradient",
                ))
            }
            "createConicGradient" => {
                let Some(numbers) = self.canvas_numbers(name, arguments, 3)? else {
                    return Err(self.type_error(format!(
                        "Failed to execute '{name}' on 'CanvasRenderingContext2D': The provided double value is non-finite."
                    )));
                };
                Ok(self.host_object(
                    gradient_object(Rc::new(RefCell::new(Gradient {
                        from: (numbers[1], numbers[2], numbers[0]),
                        to: (numbers[1], numbers[2], 0.0),
                        shape: Shape::Conic,
                        stops: Vec::new(),
                    }))),
                    "CanvasGradient",
                ))
            }
            "createPattern" => self.create_pattern(arguments),
            "drawImage" => {
                self.draw_canvas_image(context, arguments)?;
                Ok(Value::Undefined)
            }
            "getImageData" => self.get_image_data(context, arguments),
            "createImageData" => self.create_image_data(arguments),
            _ => {
                self.put_image_data(context, arguments)?;
                Ok(Value::Undefined)
            }
        }
    }

    // the arguments as numbers, None when one is not finite, which makes the call do nothing
    fn canvas_numbers(
        &mut self,
        method: &str,
        arguments: &[Value],
        count: usize,
    ) -> Result<Option<Vec<f32>>, ScriptError> {
        if arguments.len() < count {
            return Err(self.type_error(format!(
                "Failed to execute '{method}' on 'CanvasRenderingContext2D': {count} arguments required, but only {} present.",
                arguments.len()
            )));
        }
        let mut numbers = Vec::with_capacity(count);
        for value in &arguments[..count] {
            numbers.push(self.coerce_number(value.clone())?);
        }
        Ok(numbers
            .iter()
            .all(|number| number.is_finite())
            .then(|| numbers.iter().map(|&number| number as f32).collect()))
    }

    // the picture a drawImage source shows now and the size script measures it in, which for a
    // video with anamorphic pixels differs from the picture's; None while it has nothing
    // a picture of an ImageData, a canvas, an image, a video or an encoded image blob, kept
    // apart from what it was taken of
    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn create_image_bitmap(
        &mut self,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let Some(raw_source) = arguments.first() else {
            return Ok(Value::Promise(self.rejected_promise_value(self.make_error(
                "TypeError",
                "Failed to execute 'createImageBitmap': 1 argument required, but only 0 present.",
            ))));
        };
        let source = raw_source.clone().resolve();
        // overloads: (image[, options]) or (image, sx, sy, sw, sh[, options])
        let (crop, options_val) = if arguments.len() >= 5 {
            let sx = self.coerce_number(arguments[1].clone())?;
            let sy = self.coerce_number(arguments[2].clone())?;
            let sw = self.coerce_number(arguments[3].clone())?;
            let sh = self.coerce_number(arguments[4].clone())?;
            if !sx.is_finite() || !sy.is_finite() || !sw.is_finite() || !sh.is_finite() {
                return Ok(Value::Promise(self.rejected_promise_value(
                    self.make_error(
                        "RangeError",
                        "createImageBitmap crop coordinates must be finite",
                    ),
                )));
            }
            let (sx, sy, sw, sh) = (
                sx.trunc() as i64,
                sy.trunc() as i64,
                sw.trunc() as i64,
                sh.trunc() as i64,
            );
            if sw == 0 || sh == 0 {
                return Ok(Value::Promise(self.rejected_promise_value(
                    self.make_error(
                        "RangeError",
                        "createImageBitmap crop width and height must be non-zero",
                    ),
                )));
            }
            (
                Some((sx, sy, sw, sh)),
                arguments.get(5).cloned().unwrap_or(Value::Undefined),
            )
        } else {
            (None, arguments.get(1).cloned().unwrap_or(Value::Undefined))
        };
        let mut flip_y = false;
        let mut resize_w: Option<u32> = None;
        let mut resize_h: Option<u32> = None;
        let mut pixelated = false;
        if !matches!(options_val, Value::Undefined | Value::Null) {
            if super::operations::is_primitive(&options_val) {
                return Ok(Value::Promise(self.rejected_promise_value(
                    self.make_error("TypeError", "createImageBitmap options must be an object"),
                )));
            }
            if let Value::String(orient) = self.get_property(&options_val, "imageOrientation")? {
                match orient.as_str() {
                    "from-image" | "none" => {}
                    "flipY" => flip_y = true,
                    other => {
                        return Ok(Value::Promise(self.rejected_promise_value(
                            self.make_error(
                                "TypeError",
                                &format!("Invalid imageOrientation '{other}'"),
                            ),
                        )));
                    }
                }
            }
            if let Value::String(premul) = self.get_property(&options_val, "premultiplyAlpha")?
                && !matches!(premul.as_str(), "default" | "premultiply" | "none")
            {
                return Ok(Value::Promise(self.rejected_promise_value(
                    self.make_error("TypeError", &format!("Invalid premultiplyAlpha '{premul}'")),
                )));
            }
            if let Value::String(qual) = self.get_property(&options_val, "resizeQuality")? {
                match qual.as_str() {
                    "pixelated" => pixelated = true,
                    "low" | "medium" | "high" => {}
                    other => {
                        return Ok(Value::Promise(self.rejected_promise_value(
                            self.make_error(
                                "TypeError",
                                &format!("Invalid resizeQuality '{other}'"),
                            ),
                        )));
                    }
                }
            }
            let rw_val = self.get_property(&options_val, "resizeWidth")?;
            if !matches!(rw_val, Value::Undefined) {
                let rw = self.coerce_uint32(rw_val)?;
                if rw == 0 {
                    return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                        "InvalidStateError",
                        "resizeWidth must be greater than 0",
                    ))));
                }
                resize_w = Some(rw);
            }
            let rh_val = self.get_property(&options_val, "resizeHeight")?;
            if !matches!(rh_val, Value::Undefined) {
                let rh = self.coerce_uint32(rh_val)?;
                if rh == 0 {
                    return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                        "InvalidStateError",
                        "resizeHeight must be greater than 0",
                    ))));
                }
                resize_h = Some(rh);
            }
        }
        let decoded = |bytes: &[u8], mime_type: &str| {
            crate::image::decode_image(bytes, mime_type)
                .ok()
                .map(|image| Bitmap::from_image(&image))
        };
        let tainted = self.source_is_tainted(&source);
        let mut bitmap = match &source {
            Value::Element(_) => self.canvas_source(&source).ok().flatten().map(|(b, _)| b),
            offscreen if Self::offscreen_element(offscreen).is_some() => {
                self.canvas_source(&source).ok().flatten().map(|(b, _)| b)
            }
            Value::Object(obj)
                if matches!(
                    obj.borrow().class,
                    super::object::ObjectClass::ImageBitmap(_)
                ) =>
            {
                let held = match &obj.borrow().class {
                    super::object::ObjectClass::ImageBitmap(h) => h.clone(),
                    _ => unreachable!(),
                };
                held.pixels.borrow().clone()
            }
            Value::Blob(blob) => decoded(&blob.bytes, &blob.mime_type),
            Value::File(file) => decoded(&file.bytes, &file.mime_type),
            other => match self.video_frame_rgba(other) {
                Ok(Some(frame)) => Some(Bitmap::from_straight_rgba(
                    frame.width,
                    frame.height,
                    &frame.rgba,
                )),
                Err(()) => None,
                Ok(None) => {
                    let width = self.get_property(other, "width")?;
                    let width = self.coerce_uint32(width)?;
                    let height = self.get_property(other, "height")?;
                    let height = self.coerce_uint32(height)?;
                    let bytes = match self.get_property(other, "data")? {
                        Value::TypedArray(array) => {
                            let array = array.borrow();
                            array
                                .buffer
                                .borrow()
                                .slice(super::typed::byte_range(&array))
                                .map(Cow::into_owned)
                        }
                        _ => None,
                    };
                    bytes
                        .filter(|bytes| {
                            width > 0
                                && height > 0
                                && (width as usize)
                                    .checked_mul(height as usize)
                                    .and_then(|n| n.checked_mul(4))
                                    == Some(bytes.len())
                        })
                        .map(|bytes| Bitmap::from_straight_rgba(width, height, &bytes))
                }
            },
        };
        if let Some(mut bmp) = bitmap.take() {
            if let Some((sx, sy, sw, sh)) = crop {
                let Some(cropped) = bmp.crop_rect(sx, sy, sw, sh) else {
                    return Ok(Value::Promise(self.rejected_promise_value(
                        self.make_error(
                            "RangeError",
                            "createImageBitmap crop dimensions exceed maximum size",
                        ),
                    )));
                };
                bmp = cropped;
            }
            if flip_y {
                bmp.flip_y();
            }
            if resize_w.is_some() || resize_h.is_some() {
                let tw = resize_w.unwrap_or_else(|| {
                    let rh = resize_h.unwrap();
                    ((f64::from(bmp.width) * f64::from(rh) / f64::from(bmp.height.max(1)))
                        .round()
                        .clamp(1.0, f64::from(u32::MAX))) as u32
                });
                let th = resize_h.unwrap_or_else(|| {
                    let rw = resize_w.unwrap();
                    ((f64::from(bmp.height) * f64::from(rw) / f64::from(bmp.width.max(1)))
                        .round()
                        .clamp(1.0, f64::from(u32::MAX))) as u32
                });
                let Some(resized) = bmp.resize_bitmap(tw, th, pixelated) else {
                    return Ok(Value::Promise(self.rejected_promise_value(
                        self.make_error(
                            "RangeError",
                            "createImageBitmap resize dimensions exceed maximum size",
                        ),
                    )));
                };
                bmp = resized;
            }
            if bmp.width > 0 && bmp.height > 0 {
                bitmap = Some(bmp);
            }
        }
        Ok(Value::Promise(match bitmap {
            Some(bitmap) => self.fulfilled_promise(self.image_bitmap_object(bitmap, tainted)),
            None => self.rejected_promise_value(dom_exception(
                "InvalidStateError",
                "The source image could not be decoded.",
            )),
        }))
    }

    // the pixels a canvas holds, when anything has drawn on it: its 2D bitmap or what its
    // webgl or webgpu context draws
    pub(super) fn canvas_bitmap(&self, node: NodeId) -> Option<Bitmap> {
        self.canvas_contexts
            .get(&node)
            .map(|context| context.borrow().shown().into_owned())
            .or_else(|| {
                self.webgl_image(node)
                    .or_else(|| self.webgpu_image(node))
                    .map(|image| Bitmap::from_image(&image))
            })
            .or_else(|| {
                let image = self
                    .canvas_links
                    .picture(node)
                    .or_else(|| self.bitmap_renderers.get(&node)?.shown.clone())?;
                Some(Bitmap::from_image(&image))
            })
    }

    // the pixels a WebGL upload takes from an image source: rows from the top, alpha not
    // multiplied in; None while the source has nothing to show
    pub(super) fn texture_source(
        &mut self,
        source: &Value,
    ) -> Result<Option<TexturePixels>, ScriptError> {
        let straight = |bitmap: Bitmap| {
            let pixels = bitmap
                .pixels
                .iter()
                .map(|&pixel| unpremultiply(pixel))
                .collect();
            (bitmap.width, bitmap.height, pixels)
        };
        let from_image = |image: std::sync::Arc<crate::image::Image>| {
            let pixels = image
                .pixels
                .iter()
                .map(|color| [color.red, color.green, color.blue, color.alpha])
                .collect();
            (image.width, image.height, pixels)
        };
        if let Value::Object(_) = source
            && Self::offscreen_element(source).is_none()
            && let Ok(Value::TypedArray(array)) = self.get_property(source, "data")
            && array.borrow().kind == ElementKind::Uint8Clamped
        {
            let width = self.get_property(source, "width")?;
            let width = self.coerce_uint32(width)?;
            let height = self.get_property(source, "height")?;
            let height = self.coerce_uint32(height)?;
            let array = array.borrow();
            let bytes = array.buffer.borrow();
            let bytes = bytes
                .slice(super::typed::byte_range(&array))
                .unwrap_or_default();
            let pixels = bytes.as_chunks::<4>().0.to_vec();
            return Ok(Some((width, height, pixels)));
        }
        if let Value::Element(handle) = source {
            let node = handle.id;
            let document = self.document.borrow();
            let (image, video) = (
                is_html(&document, node, "img") || super::images::is_drawn_image(&document, node),
                is_html(&document, node, "video"),
            );
            drop(document);
            if image {
                return Ok(self.image_content(node).ok().flatten().map(from_image));
            }
            if video {
                return Ok(self.video_content(node).map(from_image));
            }
        }
        Ok(self
            .canvas_source(source)?
            .map(|(bitmap, _)| straight(bitmap)))
    }

    // an ImageBitmap holding pixels until it is closed or transferred
    pub(super) fn image_bitmap_object(&self, bitmap: Bitmap, tainted: bool) -> Value {
        let held = Rc::new(HeldBitmap {
            pixels: RefCell::new(Some(bitmap)),
            tainted,
        });
        let obj = new_object(JsObject::with_class(
            super::object::ObjectClass::ImageBitmap(held),
        ));
        self.tag_object_realm(&obj);
        Value::Object(obj)
    }

    pub(super) fn call_image_bitmap(
        &mut self,
        member: &super::realm::Native,
        this: Value,
    ) -> Result<Value, ScriptError> {
        let held = match &this {
            Value::Object(obj) => match &obj.borrow().class {
                super::object::ObjectClass::ImageBitmap(h) => Some(h.clone()),
                _ => None,
            },
            _ => None,
        };
        let Some(held) = held else {
            return Err(self.type_error("Illegal invocation"));
        };
        match member {
            super::realm::Native::ImageBitmapWidth => Ok(Value::Number(f64::from(
                held.pixels.borrow().as_ref().map_or(0, |b| b.width),
            ))),
            super::realm::Native::ImageBitmapHeight => Ok(Value::Number(f64::from(
                held.pixels.borrow().as_ref().map_or(0, |b| b.height),
            ))),
            super::realm::Native::ImageBitmapClose => {
                held.pixels.borrow_mut().take();
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }

    // a canvas's pixels as a PNG or JPEG blob, for OffscreenCanvas.convertToBlob
    pub(super) fn canvas_blob(
        &mut self,
        node: NodeId,
        kind: Value,
        quality: Value,
    ) -> Result<Value, ScriptError> {
        let mime = self.export_mime(Some(&kind))?;
        let quality = match quality {
            Value::Number(quality) if (0.0..=1.0).contains(&quality) => {
                (quality * 100.0 + 0.5) as u8
            }
            _ => 92,
        };
        if self.canvas_is_tainted(node) {
            return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                "SecurityError",
                "Failed to execute 'convertToBlob' on 'OffscreenCanvas': Tainted OffscreenCanvas may not be exported.",
            ))));
        }
        let encoded = match self.canvas_bitmap(node) {
            Some(bitmap) => bitmap.encode(mime, quality),
            None => {
                let (width, height) = canvas_size(&self.document.borrow(), node);
                Bitmap::new(width, height).encode(mime, quality)
            }
        };
        Ok(Value::Promise(match encoded {
            Some(bytes) => self.fulfilled_promise(Value::Blob(Rc::new(BlobData {
                bytes,
                mime_type: mime.to_string(),
            }))),
            None => self.rejected_promise_value(dom_exception(
                "EncodingError",
                "Failed to execute 'convertToBlob' on 'OffscreenCanvas': Encoding of the canvas failed.",
            )),
        }))
    }

    // an img's pixels premultiplied, kept for its next draw
    fn canvas_picture(&mut self, node: NodeId, image: &Arc<Image>) -> Bitmap {
        if let Some((known, bitmap)) = self.canvas_pictures.get(&node)
            && Arc::ptr_eq(known, image)
        {
            return bitmap.clone();
        }
        let bitmap = Bitmap::from_image(image);
        self.canvas_pictures
            .insert(node, (image.clone(), bitmap.clone()));
        bitmap
    }

    fn canvas_source(&mut self, source: &Value) -> Result<Option<Measured>, ScriptError> {
        // an OffscreenCanvas draws as the canvas element behind it
        let behind = Self::offscreen_element(source);
        if behind
            .as_ref()
            .is_some_and(|handle| self.canvas_links.is_detached(handle.id))
        {
            return Err(self.throw_value(dom_exception(
                "InvalidStateError",
                "Failed to execute 'drawImage' on 'CanvasRenderingContext2D': The image source is detached.",
            )));
        }
        let behind = behind.map(Value::Element);
        let source = behind.as_ref().unwrap_or(source);
        // an ImageBitmap carries its pixels in ObjectClass::ImageBitmap until closed
        if let Value::Object(obj) = source {
            let held = match &obj.borrow().class {
                super::object::ObjectClass::ImageBitmap(h) => Some(h.clone()),
                _ => None,
            };
            if let Some(held) = held {
                let Some(bitmap) = held.pixels.borrow().clone() else {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "Failed to execute 'drawImage' on 'CanvasRenderingContext2D': The image source is detached.",
                    )));
                };
                let size = (bitmap.width as f32, bitmap.height as f32);
                return Ok(Some((bitmap, size)));
            }
        }
        match self.video_frame_rgba(source) {
            Ok(Some(frame)) => {
                let bitmap = Bitmap::from_straight_rgba(frame.width, frame.height, &frame.rgba);
                let shown = (frame.display.0 as f32, frame.display.1 as f32);
                return Ok(Some((bitmap, shown)));
            }
            Err(()) => {
                return Err(self.throw_value(dom_exception(
                    "InvalidStateError",
                    "Failed to execute 'drawImage' on 'CanvasRenderingContext2D': The VideoFrame is closed.",
                )));
            }
            Ok(None) => {}
        }
        let node = match source {
            Value::Element(handle) => Some(handle.id),
            _ => None,
        };
        let document = self.document.borrow();
        let kind = node.and_then(|node| {
            ["img", "canvas", "video"]
                .into_iter()
                .find(|&name| is_html(&document, node, name))
                .or_else(|| super::images::is_drawn_image(&document, node).then_some("image"))
        });
        drop(document);
        let (Some(node), Some(kind)) = (node, kind) else {
            return Err(self.type_error(
                "Failed to execute 'drawImage' on 'CanvasRenderingContext2D': The provided value is not of type '(CSSImageValue or HTMLCanvasElement or HTMLImageElement or HTMLVideoElement or ImageBitmap or OffscreenCanvas or SVGImageElement or VideoFrame)'.",
            ));
        };
        let bitmap = match kind {
            "img" => match self.image_content(node) {
                Ok(image) => Ok(image.map(|image| self.canvas_picture(node, &image))),
                Err(()) => Err(self.throw_value(dom_exception(
                    "InvalidStateError",
                    "Failed to execute 'drawImage' on 'CanvasRenderingContext2D': The HTMLImageElement provided is in the 'broken' state.",
                ))),
            },
            "image" => match self.image_content(node) {
                Ok(Some(image)) => Ok(Some(self.canvas_picture(node, &image))),
                _ => Err(self.throw_value(dom_exception(
                    "InvalidStateError",
                    "Failed to execute 'drawImage' on 'CanvasRenderingContext2D': The SVGImageElement provided is in the 'broken' state.",
                ))),
            },
            "canvas" => {
                let (width, height) = canvas_size(&self.document.borrow(), node);
                if width == 0 || height == 0 {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "Failed to execute 'drawImage' on 'CanvasRenderingContext2D': The image argument is a canvas element with a width or height of 0.",
                    )));
                }
                Ok(self.canvas_bitmap(node))
            }
            // a video with no frame decoded yet has nothing to draw
            _ => {
                let natural = self.video_size(node);
                return Ok(self.video_content(node).map(|image| {
                    let natural = (natural.0 as f32, natural.1 as f32);
                    (Bitmap::from_image(&image), natural)
                }));
            }
        }?;
        Ok(bitmap.map(|bitmap| {
            let size = (bitmap.width as f32, bitmap.height as f32);
            (bitmap, size)
        }))
    }

    fn draw_canvas_image(
        &mut self,
        context: &CanvasContextHandle,
        arguments: &[Value],
    ) -> Result<(), ScriptError> {
        let count = arguments.len().min(9);
        if !matches!(count, 3 | 5 | 9) {
            return Err(self.type_error(format!(
                "Failed to execute 'drawImage' on 'CanvasRenderingContext2D': Valid arities are: [3, 5, 9], but {} arguments provided.",
                arguments.len()
            )));
        }
        let source = self.canvas_source(&arguments[0])?;
        let taints = self.source_is_tainted(&arguments[0]);
        let Some(numbers) = self.canvas_numbers("drawImage", &arguments[1..], count - 1)? else {
            return Ok(());
        };
        let Some((source, natural)) = source else {
            return Ok(());
        };
        let whole = (0.0, 0.0, natural.0, natural.1);
        let (from, to) = match numbers[..] {
            [x, y] => (whole, (x, y, whole.2, whole.3)),
            [x, y, width, height] => (whole, (x, y, width, height)),
            [sx, sy, sw, sh, dx, dy, dw, dh] => ((sx, sy, sw, sh), (dx, dy, dw, dh)),
            _ => return Ok(()),
        };
        let (x, y) = (
            source.width as f32 / natural.0,
            source.height as f32 / natural.1,
        );
        let from = (from.0 * x, from.1 * y, from.2 * x, from.3 * y);
        let mut context = context.borrow_mut();
        let [a, b, c, d, _, _] = context.state.transform;
        let (_, _, width, height) = normalized(to);
        let drawn = (0.0, 0.0, width * a.hypot(b), height * c.hypot(d));
        let sampling = context.sampling(normalized(from), drawn);
        if let Some(picture) = Picture::new(source, from, to, sampling) {
            context.draw_picture(&picture);
        }
        context.tainted |= taints;
        Ok(())
    }

    #[cfg(feature = "webcodecs")]
    pub(super) fn canvas_is_opaque(&self, node: NodeId) -> bool {
        self.canvas_contexts
            .get(&node)
            .is_some_and(|context| !context.borrow().settings.alpha)
    }

    // the size of a canvas, none for other elements
    #[cfg(feature = "webcodecs")]
    pub(super) fn canvas_extent(&self, node: NodeId) -> Option<(u32, u32)> {
        let document = self.document.borrow();
        is_html(&document, node, "canvas").then(|| canvas_size(&document, node))
    }

    // what a canvas shows, nothing while it holds pixels the page must not read
    pub(super) fn recordable_picture(&self, node: NodeId) -> Option<Bitmap> {
        (!self.taints_canvas(node))
            .then(|| self.canvas_bitmap(node))
            .flatten()
    }

    // whether a picture source holds pixels the page must not read
    pub(super) fn source_is_tainted(&self, source: &Value) -> bool {
        if let Value::Object(object) = source
            && let super::object::ObjectClass::ImageBitmap(held) = &object.borrow().class
        {
            return held.tainted;
        }
        match source {
            Value::Element(handle) => self.taints_canvas(handle.id),
            other => {
                Self::offscreen_element(other).is_some_and(|handle| self.taints_canvas(handle.id))
            }
        }
    }

    // whether drawing the element leaves a canvas unreadable: a tainted canvas does, and so does
    // an image or a video that came by way of another origin without cors. in an app the address
    // tells, as only its own files answer with cors
    pub(super) fn taints_canvas(&self, node: NodeId) -> bool {
        if let Some(context) = self.canvas_contexts.get(&node) {
            return context.borrow().tainted;
        }
        if self.canvas_links.is_tainted(node) || self.renderer_is_tainted(node) {
            return true;
        }
        // its pictures are black while the canvas behind them is unreadable
        if self.plays_stream(node) {
            return false;
        }
        if self.web_mode {
            return self.image_unreadable(node) || self.media_unreadable(node);
        }
        let document = self.document.borrow();
        let chosen = self
            .chosen_image_source(node)
            .map(|(reference, _)| reference);
        let source = chosen
            .or_else(|| document.attribute(node, "src"))
            .or_else(|| {
                document
                    .element_children(node)
                    .find(|&child| is_html(&document, child, "source"))
                    .and_then(|child| document.attribute(child, "src"))
            });
        let Some(source) = source.map(str::trim) else {
            return false;
        };
        let scheme = |name: &str| {
            source
                .get(..name.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(name))
        };
        if scheme("data:") || scheme("blob:") || self.loaded_package_image(node) {
            return false;
        }
        let location = self.location.borrow();
        // against the base the element loaded it from, which <base href> can move elsewhere
        let base = self.node_base(node).unwrap_or_else(|| location.clone());
        let base = crate::weburl::Url::parse(&base.to_string(), None);
        let Some(url) = crate::weburl::Url::parse(source, base.as_ref()) else {
            return false;
        };
        let origin = url.origin();
        origin != location.origin()
            && !(document.attribute(node, "crossorigin").is_some()
                && origin == crate::navigation::FILES_ORIGIN)
    }

    // the WebIDL long conversion getImageData and putImageData take their coordinates through
    fn canvas_longs(
        &mut self,
        method: &str,
        arguments: &[Value],
        count: usize,
    ) -> Result<Vec<i64>, ScriptError> {
        if arguments.len() < count {
            return Err(self.type_error(format!(
                "Failed to execute '{method}' on 'CanvasRenderingContext2D': {count} arguments required, but only {} present.",
                arguments.len()
            )));
        }
        let mut numbers = Vec::with_capacity(count);
        for value in &arguments[..count] {
            numbers.push(i64::from(self.coerce_int32(value.clone())?));
        }
        Ok(numbers)
    }

    fn get_image_data(
        &mut self,
        context: &CanvasContextHandle,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        if context.borrow().tainted {
            return Err(self.throw_value(dom_exception(
                "SecurityError",
                "Failed to execute 'getImageData' on 'CanvasRenderingContext2D': The canvas has been tainted by cross-origin data.",
            )));
        }
        let values = self.canvas_longs("getImageData", arguments, 4)?;
        let (mut x, mut y, mut width, mut height) = (values[0], values[1], values[2], values[3]);
        for (extent, name) in [(width, "width"), (height, "height")] {
            if extent == 0 {
                return Err(self.throw_value(dom_exception(
                    "IndexSizeError",
                    &format!("Failed to execute 'getImageData' on 'CanvasRenderingContext2D': The source {name} is 0."),
                )));
            }
        }
        if width < 0 {
            (x, width) = (x + width, -width);
        }
        if height < 0 {
            (y, height) = (y + height, -height);
        }
        let (width, height) = (width as u32, height as u32);
        if crate::image::check_dimensions(width, height).is_err() {
            return Err(self.range_error("Out of memory at ImageData creation"));
        }
        let data = context.borrow().shown().image_data(x, y, width, height);
        Ok(self.image_data_object(width, height, data))
    }

    // new ImageData(width, height), or new ImageData(data, width[, height]) over pixels a
    // typed array already holds
    pub(super) fn construct_image_data(
        &mut self,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let Some(Value::TypedArray(array)) = arguments.first() else {
            return self.create_image_data(arguments.get(..2).unwrap_or(arguments));
        };
        let length = {
            let array = array.borrow();
            super::typed::byte_range(&array).len()
        };
        let width = arguments.get(1).cloned().unwrap_or(Value::Undefined);
        let width = self.coerce_uint32(width)? as usize;
        let fits = width != 0 && length != 0 && length % (width * 4) == 0;
        let height = if fits { length / (width * 4) } else { 0 };
        let asked = match arguments.get(2) {
            Some(height) => self.coerce_uint32(height.clone())? as usize,
            None => height,
        };
        if !fits || asked != height {
            return Err(self.throw_value(dom_exception(
                "IndexSizeError",
                "Failed to construct 'ImageData': The input data length is not a multiple of (4 * width), or does not match the height.",
            )));
        }
        Ok(self.image_data_value(
            width as u32,
            height as u32,
            Value::TypedArray(array.clone()),
        ))
    }

    // transparent black pixels of the size given, or of the size of another ImageData
    fn create_image_data(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let (width, height) = match arguments {
            [other] => {
                let width = self.get_property(other, "width")?;
                let height = self.get_property(other, "height")?;
                (self.coerce_uint32(width)?, self.coerce_uint32(height)?)
            }
            _ => {
                let values = self.canvas_longs("createImageData", arguments, 2)?;
                (
                    values[0].unsigned_abs().min(u64::from(u32::MAX)) as u32,
                    values[1].unsigned_abs().min(u64::from(u32::MAX)) as u32,
                )
            }
        };
        for (extent, name) in [(width, "width"), (height, "height")] {
            if extent == 0 {
                return Err(self.throw_value(dom_exception(
                    "IndexSizeError",
                    &format!("Failed to execute 'createImageData' on 'CanvasRenderingContext2D': The source {name} is 0."),
                )));
            }
        }
        if crate::image::check_dimensions(width, height).is_err() {
            return Err(self.range_error("Out of memory at ImageData creation"));
        }
        let data = vec![0; width as usize * height as usize * 4];
        Ok(self.image_data_object(width, height, data))
    }

    fn image_data_object(&self, width: u32, height: u32, data: Vec<u8>) -> Value {
        let length = data.len();
        let data = new_typed(
            ElementKind::Uint8Clamped,
            Rc::new(RefCell::new(data.into())),
            0,
            length,
        );
        self.image_data_value(width, height, data)
    }

    fn image_data_value(&self, width: u32, height: u32, data: Value) -> Value {
        let mut object = JsObject::with_prototype(
            Some(self.intrinsics.dom.prototype("ImageData")),
            ObjectClass::ImageData,
        );
        for (name, value) in [
            ("width", Value::Number(f64::from(width))),
            ("height", Value::Number(f64::from(height))),
            ("data", data),
            ("colorSpace", Value::String("srgb".into())),
        ] {
            object.define(name.to_string(), Property::data(value));
        }
        Value::Object(new_object(object))
    }

    fn is_image_data(value: &Value) -> bool {
        matches!(value, Value::Object(object) if matches!(object.borrow().class, ObjectClass::ImageData))
    }

    fn put_image_data(
        &mut self,
        context: &CanvasContextHandle,
        arguments: &[Value],
    ) -> Result<(), ScriptError> {
        let count = if arguments.len() >= 7 { 7 } else { 3 };
        let image_data = arguments.first().cloned().unwrap_or(Value::Undefined);
        let coordinates =
            self.canvas_longs("putImageData", arguments.get(1..).unwrap_or(&[]), count - 1)?;
        if !Self::is_image_data(&image_data) {
            return Err(self.type_error(
                "Failed to execute 'putImageData' on 'CanvasRenderingContext2D': parameter 1 is not of type 'ImageData'.",
            ));
        }
        let width = self.get_property(&image_data, "width")?;
        let width = self.coerce_uint32(width)?;
        let height = self.get_property(&image_data, "height")?;
        let height = self.coerce_uint32(height)?;
        let bytes = match self.get_property(&image_data, "data")? {
            Value::TypedArray(array) => {
                let array = array.borrow();
                array
                    .buffer
                    .borrow()
                    .slice(super::typed::byte_range(&array))
                    .map(Cow::into_owned)
            }
            _ => None,
        };
        let Some(bytes) = bytes.filter(|bytes| bytes.len() == width as usize * height as usize * 4)
        else {
            return Err(self.type_error(
                "Failed to execute 'putImageData' on 'CanvasRenderingContext2D': parameter 1 is not of type 'ImageData'.",
            ));
        };
        let dirty = match coordinates[..] {
            [_, _, x, y, dirty_width, dirty_height] => {
                (x as f32, y as f32, dirty_width as f32, dirty_height as f32)
            }
            _ => (0.0, 0.0, width as f32, height as f32),
        };
        let mut context = context.borrow_mut();
        context.bitmap.put_image_data(
            &bytes,
            (width, height),
            (coordinates[0], coordinates[1]),
            dirty,
        );
        context.snapshots = Default::default();
        Ok(())
    }
}

// a CanvasPattern as script holds it: its one method, which carries the pattern
fn pattern_object(pattern: PatternHandle) -> Value {
    plain_object([(
        "setTransform".to_string(),
        Value::builtin(Builtin::CanvasPatternSetTransform(pattern)),
    )])
}

// a CanvasGradient as script holds it: its one method, which carries the gradient
fn gradient_object(gradient: GradientHandle) -> Value {
    plain_object([(
        "addColorStop".to_string(),
        Value::builtin(Builtin::CanvasGradientAddColorStop(gradient)),
    )])
}

// the letter and word spacing the characters before one add, each character carrying its own
fn text_gamma(paint: &Paint) -> &'static [u8; 256] {
    let color = match paint {
        Paint::Color(color) => *color,
        Paint::Pattern(..) => Color::BLACK,
        Paint::Gradient(g, _) => {
            let gradient = g.borrow();
            let average = |get: fn(&Color) -> u8| {
                let sum = gradient
                    .stops
                    .iter()
                    .map(|(_, c)| u64::from(get(c)))
                    .sum::<u64>();
                (sum / gradient.stops.len().max(1) as u64) as u8
            };
            Color::opaque(
                average(|c| c.red),
                average(|c| c.green),
                average(|c| c.blue),
            )
        }
    };
    let channel = |value: u8| {
        let level = value >> 5;
        (level << 5) | (level << 2) | (level >> 1)
    };
    crate::paint::text_gamma_table(Color::opaque(
        channel(color.red),
        channel(color.green),
        channel(color.blue),
    ))
}

fn line_bounds(glyphs: &[Coverage]) -> Option<(i32, i32, usize, usize)> {
    let left = glyphs.iter().map(|g| g.left).min()?;
    let top = glyphs.iter().map(|g| g.top).min()?;
    let width = glyphs
        .iter()
        .map(|g| (g.left - left) as usize + g.width)
        .max()?;
    let height = glyphs
        .iter()
        .map(|g| (g.top - top) as usize + g.values.len() / g.width)
        .max()?;
    Some((left, top, width, height))
}

fn line_coverage(glyphs: &[Coverage], gamma: &[u8; 256]) -> Option<Coverage> {
    let (left, top, width, height) = line_bounds(glyphs)?;
    let mut values = vec![0u8; width * height];
    for glyph in glyphs {
        let start = (glyph.top - top) as usize * width + (glyph.left - left) as usize;
        for (row, src) in glyph.values.chunks_exact(glyph.width).enumerate() {
            let at = start + row * width;
            for (dst, &v) in values[at..at + glyph.width].iter_mut().zip(src) {
                let a = u32::from(gamma[v as usize]);
                *dst = (a + mul255(u32::from(*dst), 255 - a)) as u8;
            }
        }
    }
    Some(Coverage {
        left,
        top,
        width,
        values,
    })
}

struct CanvasLine {
    run: Rc<crate::font::ShapedRun>,
    size: f32,
    align: f32,
    baseline: f32,
    ascent: f32,
    descent: f32,
    em_ascent: f32,
    em_descent: f32,
}

impl CanvasLine {
    fn ink(&self, fonts: &crate::font::FontSet) -> [f32; 4] {
        let mut bounds = None;
        let size = crate::font::pixel_size(self.size);
        for (i, glyph) in self.run.glyphs.iter().enumerate() {
            let Some(chosen) = &glyph.face else { continue };
            let Some([l, t, r, b]) = fonts.glyph_ink(chosen, glyph.glyph, size) else {
                continue;
            };
            let (ox, oy) = self.run.offset(i, glyph.rtl);
            let x = glyph.x + ox;
            let [left, top, right, bottom] = bounds.get_or_insert([x + l, t - oy, x + r, b - oy]);
            *left = left.min(x + l);
            *top = top.min(t - oy);
            *right = right.max(x + r);
            *bottom = bottom.max(b - oy);
        }
        bounds.unwrap_or_default()
    }
}

fn canvas_attribute(context: &CanvasContextHandle, name: &str) -> Value {
    match name {
        "fillStyle" | "strokeStyle" => {
            let context = context.borrow();
            let paint = match name {
                "fillStyle" => &context.state.fill_style,
                _ => &context.state.stroke_style,
            };
            match paint {
                Paint::Color(color) => Value::String(color_css(*color).into()),
                Paint::Gradient(_, object) | Paint::Pattern(_, object) => object.clone(),
            }
        }
        "lineDashOffset" => Value::Number(context.borrow().state.dash_offset.into()),
        "shadowColor" => Value::String(color_css(context.borrow().state.shadow_color).into()),
        "shadowBlur" => Value::Number(context.borrow().state.shadow_blur.into()),
        "shadowOffsetX" => Value::Number(context.borrow().state.shadow_offset.0.into()),
        "shadowOffsetY" => Value::Number(context.borrow().state.shadow_offset.1.into()),
        "font" => Value::String(context.borrow().state.font.0.to_string().into()),
        "textAlign" => Value::String(context.borrow().state.text_align.into()),
        "textBaseline" => Value::String(context.borrow().state.text_baseline.into()),
        "direction" => Value::String(context.borrow().state.direction.into()),
        "globalCompositeOperation" => {
            let composite = context.borrow().state.composite;
            let known = Composite::NAMES
                .iter()
                .find(|(_, other)| *other == composite);
            Value::String(known.map_or("source-over", |(name, _)| name).into())
        }
        "lineWidth" => Value::Number(context.borrow().state.line_width.into()),
        "miterLimit" => Value::Number(context.borrow().state.miter_limit.into()),
        "globalAlpha" => Value::Number(context.borrow().state.alpha.into()),
        "lineCap" => Value::String(
            match context.borrow().state.cap {
                LineCap::Butt => "butt",
                LineCap::Round => "round",
                LineCap::Square => "square",
            }
            .into(),
        ),
        "lineJoin" => Value::String(
            match context.borrow().state.join {
                LineJoin::Miter => "miter",
                LineJoin::Round => "round",
                LineJoin::Bevel => "bevel",
            }
            .into(),
        ),
        "letterSpacing" => {
            Value::String(context.borrow().state.letter_spacing.0.to_string().into())
        }
        "wordSpacing" => Value::String(context.borrow().state.word_spacing.0.to_string().into()),
        "fontKerning" => Value::String(context.borrow().state.font_kerning.into()),
        "fontStretch" => Value::String(context.borrow().state.font_stretch.into()),
        "fontVariantCaps" => Value::String(context.borrow().state.font_variant_caps.into()),
        "textRendering" => Value::String(context.borrow().state.text_rendering.into()),
        "lang" => Value::String(context.borrow().state.lang.to_string().into()),
        "filter" => Value::String(context.borrow().state.filter.0.to_string().into()),
        "imageSmoothingEnabled" => Value::Bool(context.borrow().smoothing_enabled),
        "imageSmoothingQuality" => Value::String(context.borrow().smoothing_quality.name().into()),
        _ => Value::Undefined,
    }
}

// x-banded polyline stroke rasterizer matching svg::path_coverage without global edge sorting
fn stroke_polyline_coverage(
    path: &[Segment],
    back: Affine,
    matrix: Affine,
    pen: Pen<'_>,
    size: (u32, u32),
) -> Option<Coverage> {
    const BAND_WIDTH: usize = 32;

    let user = path
        .iter()
        .map(|&segment| map_segment(back, segment))
        .collect::<Vec<_>>();
    // the polygons' corners one after another, and where each polygon ends
    let mut corners: Vec<(f32, f32)> = Vec::with_capacity(path.len() * 8);
    let mut ends: Vec<usize> = Vec::with_capacity(path.len() * 2);
    let (mut left, mut top, mut right, mut bottom) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    crate::svg::pen_outline(
        &crate::svg::flatten(&user, matrix),
        matrix,
        pen,
        |polygon| {
            for corner in polygon {
                left = left.min(corner.0);
                top = top.min(corner.1);
                right = right.max(corner.0);
                bottom = bottom.max(corner.1);
            }
            corners.extend_from_slice(polygon);
            ends.push(corners.len());
        },
    );
    if !(!ends.is_empty()
        && left.is_finite()
        && top.is_finite()
        && right.is_finite()
        && bottom.is_finite())
    {
        return None;
    }
    let left = left.floor().max(0.0) as i32;
    let top = top.floor().max(0.0) as i32;
    let right = right.ceil().min(size.0 as f32) as i32;
    let bottom = bottom.ceil().min(size.1 as f32) as i32;
    if right <= left || bottom <= top {
        return None;
    }
    let width = (right - left) as usize;
    let height = (bottom - top) as usize;
    let num_bands = width.div_ceil(BAND_WIDTH);
    let mut band_lines: Vec<Vec<crate::svg::Line>> = vec![Vec::new(); num_bands];
    let rows = (top as f32, bottom as f32);
    let mut poly_edges: Vec<crate::font::Segment> = Vec::with_capacity(16);
    let mut poly_lines: Vec<crate::svg::Line> = Vec::with_capacity(16);
    let mut start = 0;
    for end in ends {
        poly_edges.clear();
        crate::font::push_polygon(&mut poly_edges, &corners[start..end]);
        start = end;
        poly_lines.clear();
        let (mut p_min_x, mut p_max_x) = (f32::MAX, f32::MIN);
        poly_lines.extend(
            poly_edges
                .iter()
                .filter_map(|&edge| crate::svg::Line::new(edge, rows)),
        );
        for line in &poly_lines {
            let (from, to) = line.columns();
            p_min_x = p_min_x.min(from);
            p_max_x = p_max_x.max(to);
        }
        if poly_lines.is_empty() || p_max_x < left as f32 || p_min_x >= right as f32 {
            continue;
        }
        let first_band = if p_min_x <= left as f32 {
            0
        } else {
            (((p_min_x - left as f32).floor() as usize) / BAND_WIDTH).min(num_bands - 1)
        };
        let last_band = if p_max_x >= right as f32 {
            num_bands - 1
        } else {
            (((p_max_x - left as f32).floor() as usize) / BAND_WIDTH).min(num_bands - 1)
        };
        for lines in &mut band_lines[first_band..=last_band] {
            lines.extend_from_slice(&poly_lines);
        }
    }

    let mut all_spans: Vec<crate::font::Segment> = Vec::new();
    for (band, lines) in band_lines.iter().enumerate() {
        if lines.is_empty() {
            continue;
        }
        let start = left + (band * BAND_WIDTH) as i32;
        // the first and last bands also take what lies past the edges of the surface
        let from = if band == 0 { f32::MIN } else { start as f32 };
        let to = if band + 1 == num_bands {
            f32::INFINITY
        } else {
            (start + BAND_WIDTH as i32) as f32
        };
        crate::svg::sweep(lines, rows, false, |span| {
            let middle = (span.0.0 + span.1.0) * 0.5;
            if middle >= from && middle < to {
                all_spans.push(span);
            }
        });
    }

    let values =
        crate::font::coverage_grid(&all_spans, (left as f32, top as f32), width, height, false);

    Some(Coverage {
        left,
        top,
        width,
        values,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_takes_a_color_as_each_of_its_pixels_does() {
        let under: Vec<[u8; 4]> = (0..=255_u8)
            .map(|alpha| premultiply([alpha.wrapping_mul(7), 255, alpha / 3, alpha]))
            .collect();
        for alpha in 0..=255 {
            let color = premultiply([255, 90, 13, alpha]);
            for length in [3, 8, 251] {
                let (mut together, mut apart) =
                    (under[..length].to_vec(), under[..length].to_vec());
                lay_color(&mut together, color);
                for pixel in &mut apart {
                    source_over(pixel, color);
                }
                assert_eq!(together, apart, "{color:?}");
            }
        }
    }

    #[test]
    fn paths_fill_and_stroke_under_the_transform_and_state_that_save_keeps() {
        let document = crate::dom::Document::parse(
            r#"<html><body><canvas id="c" width="20" height="20"></canvas><p id="status"></p></body></html>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r##"
                const c = document.getElementById("c").getContext("2d");
                const at = (x, y) => [...c.getImageData(x, y, 1, 1).data].join(",");
                const seen = [];
                c.fillStyle = "#f00";
                c.beginPath();
                c.moveTo(2, 2);
                c.lineTo(10, 2);
                c.lineTo(10, 10);
                c.lineTo(2, 10);
                c.fill();
                seen.push(at(5, 5), at(12, 5));
                c.save();
                c.translate(10, 10);
                c.scale(2, 2);
                c.fillStyle = "#00f";
                c.fillRect(1, 1, 2, 2);
                c.restore();
                seen.push(at(13, 13), at(17, 17), c.fillStyle);
                c.strokeStyle = "#0f0";
                c.lineWidth = 2;
                c.beginPath();
                c.moveTo(0, 15);
                c.lineTo(8, 15);
                c.stroke();
                seen.push(at(4, 14), at(4, 15), at(4, 17));
                c.globalAlpha = 0.5;
                c.fillStyle = "#000";
                c.fillRect(16, 0, 2, 2);
                seen.push(at(16, 0));
                c.globalAlpha = 1;
                c.beginPath();
                c.arc(10, 4, 3, 0, Math.PI * 2);
                c.fillStyle = "#fff";
                c.fill("evenodd");
                seen.push(at(10, 4), at(14, 4));
                c.setTransform(2, 0, 0, 2, 1, 1);
                const matrix = c.getTransform();
                c.resetTransform();
                c.lineWidth = -1;
                c.lineCap = "pointed";
                seen.push(matrix.a, matrix.e, c.getTransform().a, c.unknownThing, c.lineWidth, c.lineCap);
                c.restore();
                document.getElementById("status").textContent = seen.join(" ");
                "##,
            )
            .expect("canvas drawing should run");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.text_content(status),
            "255,0,0,255 0,0,0,0 0,0,255,255 0,0,0,0 #ff0000 0,255,0,255 0,255,0,255 0,0,0,0 0,0,0,128 255,255,255,255 0,0,0,0 2 1 1  2 butt"
        );
    }

    #[test]
    fn a_blob_url_loads_as_an_image_until_it_is_revoked() {
        let document = crate::dom::Document::parse(
            r#"<html><body><canvas id="c" width="6" height="4"></canvas><p id="status"></p></body></html>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.set_location(
            crate::navigation::AppUrl::parse("https://app.ceri.invalid/").expect("url"),
        );
        runtime
            .execute(
                r##"
                const status = document.getElementById("status");
                const seen = [];
                const show = () => (status.textContent = seen.join("|"));
                const text = atob(document.getElementById("c").toDataURL().split(",")[1]);
                const bytes = Uint8Array.from(text, (c) => c.charCodeAt(0));
                const url = URL.createObjectURL(new Blob([bytes], { type: "image/png" }));
                seen.push(url.startsWith("blob:https://app.ceri.invalid/"), url.length);
                const first = new Image();
                first.onload = () => {
                    seen.push(first.naturalWidth + "x" + first.naturalHeight);
                    URL.revokeObjectURL(url);
                    const second = new Image();
                    second.onload = () => (seen.push("loaded again"), show());
                    second.onerror = () => (seen.push("gone"), show());
                    second.src = url + "#again";
                    show();
                };
                first.onerror = () => (seen.push("failed"), show());
                first.src = url;
                try { URL.createObjectURL("text"); } catch (error) { seen.push(error.name); }
                show();
                "##,
            )
            .expect("script should run");
        for _ in 0..4 {
            runtime.advance_time(1).expect("image tasks should run");
        }
        let status = document.borrow().find_element_by_id("status").unwrap();
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("true|66|TypeError|6x4|gone")
        );
    }

    #[test]
    fn an_image_bitmap_draws_until_it_is_closed() {
        let document = crate::dom::Document::parse(
            r#"<html><body><canvas id="c" width="8" height="8"></canvas><p id="status"></p></body></html>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r##"
                const c = document.getElementById("c").getContext("2d");
                const status = document.getElementById("status");
                const data = new ImageData(new Uint8ClampedArray([255, 0, 0, 255, 0, 0, 255, 128]), 2, 1);
                createImageBitmap(data).then((bitmap) => {
                    const seen = [bitmap.width + "x" + bitmap.height];
                    c.drawImage(bitmap, 3, 3);
                    seen.push([...c.getImageData(3, 3, 2, 1).data].join(","));
                    bitmap.close();
                    try { c.drawImage(bitmap, 0, 0); } catch (error) { seen.push(error.name); }
                    return createImageBitmap(document.getElementById("c")).then((copy) => {
                        seen.push(copy.width);
                        return createImageBitmap({}).catch((error) => seen.push(error.name));
                    }).then(() => (status.textContent = seen.join("|")));
                });
                "##,
            )
            .expect("script should run");
        runtime.advance_time(1).expect("promises should settle");
        let status = document.borrow().find_element_by_id("status").unwrap();
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("2x1|255,0,0,255,0,0,255,128|InvalidStateError|8|InvalidStateError")
        );
    }

    #[test]
    fn a_shape_casts_its_shadow_moved_and_blurred() {
        let document = crate::dom::Document::parse(
            r#"<html><body><canvas id="c" width="40" height="40"></canvas><p id="status"></p></body></html>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r##"
                const c = document.getElementById("c").getContext("2d");
                const at = (x, y) => [...c.getImageData(x, y, 1, 1).data].join(",");
                c.fillStyle = "rgba(10, 20, 30, 0.5)";
                const seen = [c.shadowColor, c.fillStyle, c.shadowBlur, c.shadowOffsetX];
                c.shadowColor = "rgba(0, 0, 255, 0.5)";
                c.shadowOffsetX = 10;
                c.shadowOffsetY = 4;
                c.fillStyle = "#f00";
                c.fillRect(4, 4, 8, 8);
                // the shape, its shadow beside it, and the shape over its own shadow
                seen.push(at(5, 5), at(20, 14), at(11, 9), at(30, 30));
                c.clearRect(0, 0, 40, 40);
                c.shadowOffsetX = 0;
                c.shadowOffsetY = 0;
                c.shadowColor = "#000";
                c.shadowBlur = 8;
                c.fillRect(16, 16, 8, 8);
                // the blur spreads past the shape and fades with distance
                const near = c.getImageData(13, 20, 1, 1).data[3];
                const far = c.getImageData(8, 20, 1, 1).data[3];
                seen.push(near > far, far > 0, c.getImageData(1, 20, 1, 1).data[3], c.shadowBlur);
                c.shadowBlur = -1;
                seen.push(c.shadowBlur);
                document.getElementById("status").textContent = seen.join("|");
                "##,
            )
            .expect("script should run");
        let status = document.borrow().find_element_by_id("status").unwrap();
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some(
                "rgba(0, 0, 0, 0)|rgba(10, 20, 30, 0.5)|0|0|255,0,0,255|0,0,255,128|255,0,0,255|0,0,0,0|true|true|0|8|8"
            )
        );
    }

    #[test]
    fn gradients_dashes_clips_and_blend_modes_follow_the_drawing_state() {
        let document = crate::dom::Document::parse(
            r#"<html><body><canvas id="c" width="20" height="20"></canvas><p id="status"></p></body></html>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r##"
                const c = document.getElementById("c").getContext("2d");
                const at = (x, y) => [...c.getImageData(x, y, 1, 1).data].join(",");
                const seen = [];
                const fade = c.createLinearGradient(0, 0, 20, 0);
                fade.addColorStop(1, "#fff");
                fade.addColorStop(0, "#000");
                c.fillStyle = fade;
                c.fillRect(0, 0, 20, 4);
                seen.push(at(0, 1), at(19, 1), typeof c.fillStyle, c.fillStyle === fade);
                c.setLineDash([4]);
                seen.push(c.getLineDash().join("/"));
                c.setLineDash([1, -1]);
                seen.push(c.getLineDash().join("/"));
                c.strokeStyle = "#f00";
                c.lineWidth = 2;
                c.beginPath();
                c.moveTo(0, 7);
                c.lineTo(20, 7);
                c.stroke();
                seen.push(at(1, 7), at(5, 7), at(9, 7));
                c.save();
                c.beginPath();
                c.rect(0, 10, 4, 4);
                c.clip();
                c.fillStyle = "#0f0";
                c.fillRect(0, 10, 20, 4);
                c.restore();
                seen.push(at(2, 11), at(8, 11), c.fillStyle === fade);
                c.fillStyle = "#808080";
                c.fillRect(0, 16, 4, 4);
                c.globalCompositeOperation = "multiply";
                c.fillRect(0, 16, 4, 4);
                c.globalCompositeOperation = "no-such-mode";
                seen.push(at(1, 17), c.globalCompositeOperation);
                const ring = c.createRadialGradient(10, 10, 0, 10, 10, 10);
                ring.addColorStop(0, "#fff");
                ring.addColorStop(1, "#000");
                c.globalCompositeOperation = "source-over";
                c.fillStyle = ring;
                c.fillRect(0, 0, 20, 20);
                seen.push(at(10, 10), at(0, 10));
                try {
                    fade.addColorStop(2, "#000");
                } catch (error) {
                    seen.push(error.name);
                }
                document.getElementById("status").textContent = seen.join(" ");
                "##,
            )
            .expect("canvas drawing should run");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.text_content(status),
            "6,6,6,255 249,249,249,255 object true 4/4 4/4 255,0,0,255 0,0,0,0 255,0,0,255 0,255,0,255 0,0,0,0 true 64,64,64,255 multiply 237,237,237,255 12,12,12,255 IndexSizeError"
        );
    }

    #[test]
    fn patterns_tile_and_conic_gradients_turn_around_their_centre() {
        let document = crate::dom::Document::parse(
            r#"<html><body><canvas id="c" width="40" height="10"></canvas><p id="status"></p></body></html>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r##"
                const c = document.getElementById("c").getContext("2d");
                const at = (x, y) => [...c.getImageData(x, y, 1, 1).data].join(",");
                const seen = [];
                const tile = document.createElement("canvas");
                tile.width = 2;
                tile.height = 1;
                const t = tile.getContext("2d");
                t.fillStyle = "#f00";
                t.fillRect(0, 0, 1, 1);
                t.fillStyle = "#00f";
                t.fillRect(1, 0, 1, 1);
                const repeat = c.createPattern(tile, null);
                seen.push(String(repeat), repeat instanceof CanvasPattern);
                c.fillStyle = repeat;
                c.fillRect(0, 0, 4, 2);
                seen.push(at(0, 0), at(1, 1), at(2, 1), c.fillStyle === repeat);
                c.fillStyle = c.createPattern(tile, "no-repeat");
                c.translate(6, 0);
                c.fillRect(0, 0, 4, 2);
                c.setTransform(1, 0, 0, 1, 0, 0);
                seen.push(at(7, 0), at(9, 0));
                const scaled = c.createPattern(tile, "repeat-x");
                scaled.setTransform({ a: 2, d: 1 });
                c.fillStyle = scaled;
                c.imageSmoothingEnabled = false;
                c.fillRect(12, 0, 4, 2);
                seen.push(at(13, 0), at(14, 0), at(13, 1));
                try {
                    c.createPattern(tile, "diagonal");
                } catch (error) {
                    seen.push(error.name);
                }
                const turn = c.createConicGradient(0, 30, 5);
                turn.addColorStop(0, "#f00");
                turn.addColorStop(1, "#00f");
                seen.push(String(turn));
                c.fillStyle = turn;
                c.fillRect(20, 0, 20, 10);
                // right of the centre is the start, left of it half way round
                seen.push(at(38, 5), at(21, 5));
                document.getElementById("status").textContent = seen.join(" ");
                "##,
            )
            .expect("canvas drawing should run");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.text_content(status),
            "[object CanvasPattern] true 255,0,0,255 0,0,255,255 255,0,0,255 true 0,0,255,255 0,0,0,0 255,0,0,255 0,0,255,255 0,0,0,0 SyntaxError [object CanvasGradient] 253,0,2,255 130,0,125,255"
        );
    }

    #[test]
    fn canvas_text_keeps_palette_and_foreground_colors_together() {
        let face = crate::font::FontFace::parse(
            include_bytes!("../../tests/fixtures/fonts/ceri-color.ttf").to_vec(),
        )
        .unwrap();
        let fonts = Rc::new(crate::font::FontSet::new(Rc::new(face), None));
        let _active = crate::font::use_fonts(fonts, 1.0);
        let document = Rc::new(RefCell::new(
            crate::dom::Document::parse("<canvas width=96 height=40></canvas>").unwrap(),
        ));
        let mut rt = ScriptRuntime::new(document);
        let result = rt
            .evaluate_script(
                r##"
            const c=document.querySelector('canvas').getContext('2d');
            c.font='20px sans-serif';
            c.fillStyle='#00f';
            c.globalCompositeOperation='copy';
            c.translate(4,4);
            c.fillText('\u263a\u25cf',0,20);
            const sample=(x,y)=>[...c.getImageData(x,y,1,1).data].join();
            const bitmapX=Math.round(4+c.measureText('\u263a').width+4);
            const seen=[sample(6,6),sample(14,14),sample(bitmapX,20)];
            c.globalAlpha=0.5;
            c.beginPath();c.rect(0,0,8,24);c.clip();
            c.fillText('\u263a',0,20);
            seen.push(sample(6,6),sample(14,14),sample(bitmapX,20));
            seen.join('|')
        "##,
            )
            .unwrap();
        assert_eq!(
            result,
            "255,0,0,255|0,0,255,255|0,255,0,255|255,0,0,128|0,0,255,255|0,255,0,255"
        );
    }

    #[test]
    fn text_composites_once_per_line_even_with_a_clip_or_no_visible_ink() {
        let face = crate::font::FontFace::parse(
            include_bytes!("../../tests/fixtures/fonts/ceri-test.ttf").to_vec(),
        )
        .unwrap();
        let fonts = Rc::new(crate::font::FontSet::new(Rc::new(face), None));
        let _active = crate::font::use_fonts(fonts, 1.0);
        let document = Rc::new(RefCell::new(
            crate::dom::Document::parse("<canvas width=144 height=40></canvas>").unwrap(),
        ));
        let mut rt = ScriptRuntime::new(document);
        let result = rt
            .evaluate_script(
                r#"
            const c=document.querySelector('canvas').getContext('2d');
            c.font='20px sans-serif';
            function columns(){
                const data=c.getImageData(0,0,144,40).data;
                let left=144,right=-1;
                for(let i=3;i<data.length;i+=4) if (data[i]){
                    const x=(i>>2)%144;
                    left=Math.min(x,left);right=Math.max(x,right);
                }
                return [left,right];
            }
            const word='A  A';
            c.fillText(word,6,24);
            const [a,b]=columns(),checks=[b-a>c.measureText('A').width];
            for(const mode of ['copy','source-in','destination-in']){
                c.globalCompositeOperation='source-over';c.fillRect(0,0,144,40);
                c.globalCompositeOperation=mode;c.fillText(word,6,24);
                const [l,r]=columns();
                checks.push(l===a && r===b);
                c.fillText(' ',6,24);
                checks.push(columns()[1]===-1);
            }
            c.globalCompositeOperation='copy';
            c.fillText(word,6,24,16);
            const [l,r]=columns();
            checks.push(l<=r && r-l<18);
            c.fillText(word,6,24,0);
            checks.push(columns()[1]===r);
            c.fillRect(0,0,144,40);
            c.beginPath();c.rect(30,0,30,40);c.clip();c.fillText(word,-1000,24);
            const row=c.getImageData(0,12,144,1).data;
            checks.push(row[3]===255,row[4*45+3]===0,row[4*62+3]===255);
            checks.join()
        "#,
            )
            .unwrap();
        assert_eq!(result, ["true"; 12].join(","));
    }

    #[test]
    fn text_metrics_share_the_drawn_baseline_and_alignment() {
        let document = Rc::new(RefCell::new(
            crate::dom::Document::parse("<canvas></canvas>").unwrap(),
        ));
        let mut rt = ScriptRuntime::new(document);
        let got=rt.evaluate_script(r#"
        const ctx=document.querySelector('canvas').getContext('2d');
        ctx.font='20px Arial';
        const first=ctx.measureText('Test');
        const result=[ctx.measureText('').actualBoundingBoxAscent===0,ctx.measureText('').actualBoundingBoxDescent===0];
        let high,bottom;
        for(const baseline of ['top','middle','alphabetic','bottom','hanging','ideographic']){
            ctx.textBaseline=baseline;
            const m=ctx.measureText('Test');
            if(baseline==='top')high=m.alphabeticBaseline;
            if(baseline==='bottom')bottom=m.alphabeticBaseline;
            result.push(Math.abs(m.fontBoundingBoxAscent-first.fontBoundingBoxAscent-m.alphabeticBaseline)<.01);
            result.push(Math.abs(m.actualBoundingBoxDescent-first.actualBoundingBoxDescent+m.alphabeticBaseline)<.01);
        }
        ctx.direction='rtl';
        ctx.textAlign='start';
        const rtl=ctx.measureText('Test');
        result.push(Math.abs(bottom-high-20)<.01,Math.abs(rtl.actualBoundingBoxLeft-first.actualBoundingBoxLeft-first.width)<.01);
        result.every(Boolean)"#).unwrap();
        assert_eq!(got, "true");
    }

    #[test]
    fn text_settings_keep_what_they_understand_and_measure_in_the_font() {
        let document = crate::dom::Document::parse(
            r#"<html><body><canvas id="c" width="20" height="20"></canvas><p id="status"></p></body></html>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r##"
                const c = document.getElementById("c").getContext("2d");
                const seen = [c.font, c.textAlign, c.textBaseline, c.direction];
                const narrow = c.measureText("abcd").width;
                c.font = "bold 20px Arial";
                c.font = "nonsense";
                c.textAlign = "middle";
                c.textBaseline = "middle";
                seen.push(c.font, c.textAlign, c.textBaseline);
                const wide = c.measureText("abcd");
                seen.push(wide.width === narrow * 2, wide.width > 0, c.measureText("").width);
                seen.push(typeof wide.actualBoundingBoxAscent, wide.fontBoundingBoxAscent > 0);
                c.save();
                c.font = "8px serif";
                c.restore();
                seen.push(c.font);
                c.fillText("abcd", 2, 10);
                c.strokeText("abcd", 2, 10);
                c.fillText("abcd", NaN, 10);
                document.getElementById("status").textContent = seen.join("|");
                "##,
            )
            .expect("canvas text should run");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(
            document.text_content(status),
            "10px sans-serif|start|alphabetic|inherit|bold 20px Arial|start|middle|true|true|0|number|true|bold 20px Arial"
        );
    }

    #[test]
    fn a_context_resets_reports_its_attributes_and_keeps_valid_text_settings() {
        let document = crate::dom::Document::parse("<html><body></body></html>").unwrap();
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const canvas = document.createElement("canvas");
                const context = canvas.getContext("2d", { alpha: false, willReadFrequently: true });
                const plain = context.measureText("abc").width;
                context.letterSpacing = "3px";
                context.letterSpacing = "wide";
                context.fontKerning = "none";
                context.fontKerning = "Bad";
                context.filter = "blur(2px)";
                context.filter = "junk(";
                const spaced = context.measureText("abc").width - plain;
                const kept = [context.letterSpacing, context.fontKerning, context.filter];
                context.fillStyle = "red";
                context.translate(3, 3);
                context.reset();
                const { alpha, willReadFrequently, colorSpace } = context.getContextAttributes();
                document.body.title = [spaced, ...kept, context.fillStyle, context.getTransform().e,
                    context.letterSpacing, alpha, willReadFrequently, colorSpace,
                    context.isContextLost()].join(" ");
                const data = context.createImageData(1, 1);
                let refused = "accepted";
                try {
                    context.putImageData({ width: 1, height: 1, data: data.data }, 0, 0);
                } catch (error) {
                    refused = error.name;
                }
                const copy = structuredClone(data);
                context.putImageData(copy, 0, 0);
                document.body.title += ` ${data instanceof ImageData} ${String(data)} ${refused}`;
                document.body.title += ` ${copy instanceof ImageData}`;
                const edge = document.createElement("canvas");
                edge.width = 4;
                edge.height = 1;
                const blurred = edge.getContext("2d");
                blurred.filter = "blur(2px)";
                blurred.fillRect(-20, -20, 44, 41);
                document.body.title += ` ${blurred.getImageData(0, 0, 1, 1).data[3]}`;
                const small = document.createElement("canvas");
                small.width = small.height = 2;
                const gray = small.getContext("2d");
                gray.filter = "grayscale(1)";
                gray.fillStyle = "red";
                gray.fillRect(0, 0, 2, 2);
                document.body.title += ` ${gray.getImageData(1, 1, 1, 1).data.join()}`;
                context.fillStyle = "rgba(255, 0, 0, 0.5)";
                context.fillRect(0, 0, 1, 1);
                document.body.title += ` ${context.getImageData(0, 0, 1, 1).data.join()}`;
                "#,
            )
            .unwrap();
        let body = document.borrow().body().unwrap();
        assert_eq!(
            document.borrow().attribute(body, "title").unwrap(),
            "9 3px none blur(2px) #000000 0 0px false true srgb false true [object ImageData] TypeError true 255 54,54,54,255 128,0,0,255"
        );
    }

    #[test]
    fn a_2d_context_is_an_object_that_keeps_its_canvas_and_frees_with_it() {
        let document = crate::dom::Document::parse("<html><body></body></html>").unwrap();
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document);
        runtime
            .execute(
                r##"
                const P = CanvasRenderingContext2D.prototype;
                const calls = [];
                const { save } = P;
                P.save = function () { calls.push("save"); return save.call(this); };
                const fill = Object.getOwnPropertyDescriptor(P, "fillStyle");
                Object.defineProperty(P, "fillStyle", {
                    ...fill,
                    set(value) { calls.push(value); fill.set.call(this, value); },
                });
                globalThis.held = (() => {
                    const canvas = document.createElement("canvas");
                    canvas.id = "mine";
                    const context = canvas.getContext("2d");
                    context.save();
                    context.fillStyle = "red";
                    context.fillStyle = context.createLinearGradient(0, 0, 1, 0);
                    context.mark = 7;
                    return context;
                })();
                const thrown = [];
                for (const bad of [() => P.restore.call({}), () => P.lineWidth]) {
                    try { bad(); } catch (error) { thrown.push(error.name); }
                }
                globalThis.seen = [held.constructor.name, calls.slice(0, 2), thrown, Object.keys(held),
                    new OffscreenCanvas(1, 1).getContext("2d").constructor.name].join(" ");
                document.createElement("canvas").getContext("2d").canvas.foo = 1;
                "##,
            )
            .unwrap();
        for _ in 0..2 {
            runtime.collect_garbage();
            runtime.collect_detached_nodes();
        }
        assert_eq!(runtime.canvas_contexts.len(), 1);
        runtime
            .execute(
                r#"
                const { canvas } = held;
                canvas.width = 3;
                document.body.title = [seen, canvas.id, canvas.getContext("2d") === held, held.mark, held.fillStyle].join("|");
                "#,
            )
            .unwrap();
        let body = runtime.document.borrow().body().unwrap();
        assert_eq!(
            runtime.document.borrow().attribute(body, "title").unwrap(),
            "CanvasRenderingContext2D save,red TypeError,TypeError mark OffscreenCanvasRenderingContext2D|mine|true|7|#000000"
        );
    }

    #[test]
    fn copies_of_a_tainted_canvas_stay_unreadable() {
        let document = crate::dom::Document::parse(
            r#"<html><body><canvas id="from" width="2" height="2"></canvas></body></html>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const from = document.getElementById("from");
                const offscreen = new OffscreenCanvas(2, 2);
                from.getContext("2d"); offscreen.getContext("2d");
                const log = [];
                const attempt = (name, act) => {
                    try { act(); log.push(name + ":ok") } catch (error) { log.push(name + ":" + error.name) }
                };
                const drawn = (name, draw) => {
                    const context = new OffscreenCanvas(2, 2).getContext("2d");
                    attempt(name, () => { draw(context); context.getImageData(0, 0, 1, 1) });
                };
                const run = async () => {
                    const bitmap = await createImageBitmap(from);
                    const again = await createImageBitmap(bitmap);
                    drawn("bitmap", c => c.drawImage(bitmap, 0, 0));
                    drawn("again", c => c.drawImage(again, 0, 0));
                    drawn("pattern", c => { c.fillStyle = c.createPattern(from, "repeat") });
                    attempt("clone", () => structuredClone(bitmap));
                    attempt("move", () => structuredClone(bitmap, {transfer: [bitmap]}));
                    offscreen.getContext("2d").drawImage(from, 0, 0);
                    drawn("offscreen", c => c.drawImage(offscreen, 0, 0));
                    const moved = offscreen.transferToImageBitmap();
                    drawn("moved", c => c.drawImage(moved, 0, 0));
                    drawn("emptied", c => c.drawImage(offscreen, 0, 0));
                    console.log(log.join(" "));
                };
                run();
                "#,
            )
            .expect("clean script should run");
        runtime.advance_time(1).expect("bitmaps should settle");
        let node = document.borrow().find_element_by_id("from").expect("from");
        runtime.canvas_context(node).borrow_mut().tainted = true;
        runtime
            .execute("log.length = 0; run()")
            .expect("tainted script should run");
        runtime.advance_time(1).expect("bitmaps should settle");
        assert_eq!(
            runtime.logs(),
            [
                "bitmap:ok again:ok pattern:ok clone:ok move:ok offscreen:ok moved:ok emptied:ok",
                "bitmap:SecurityError again:SecurityError pattern:SecurityError clone:DataCloneError move:DataCloneError offscreen:SecurityError moved:SecurityError emptied:ok",
            ]
        );
        #[cfg(feature = "media")]
        assert!(runtime.execute("from.captureStream()").is_err());
        #[cfg(feature = "webcodecs")]
        assert!(
            runtime
                .execute("new VideoFrame(from, {timestamp: 0})")
                .is_err()
        );
        assert!(
            runtime
                .execute(
                    r#"
                    const gl = new OffscreenCanvas(2, 2).getContext("webgl");
                    gl.bindTexture(gl.TEXTURE_2D, gl.createTexture());
                    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, from);"#,
                )
                .is_err()
        );
    }

    #[test]
    fn media_of_another_origin_taints_a_canvas_unless_asked_for_with_cors() {
        let document = crate::dom::Document::parse(
            r#"<html><body>
            <img id="own" src="/a.png"><img id="data" src="data:image/png;base64,AAAA">
            <img id="files" src="https://files.ceri.invalid/a.png">
            <img id="cors" crossorigin="anonymous" src="https://files.ceri.invalid/a.png">
            <video id="video"><source src="https://files.ceri.invalid/v.mp4"></video>
            <video id="asked" crossorigin><source src="https://files.ceri.invalid/v.mp4"></video>
            <canvas id="from" width="2" height="2"></canvas><canvas id="to" width="2" height="2"></canvas>
            <p id="status"></p></body></html>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        let node = |id: &str| document.borrow().find_element_by_id(id).expect(id);
        let taints = ["own", "data", "files", "cors", "video", "asked"]
            .map(|id| runtime.taints_canvas(node(id)));
        assert_eq!(taints, [false, false, true, false, true, false]);

        // a tainted canvas taints the canvas it is drawn into, and neither gives pixels back
        runtime.canvas_context(node("from")).borrow_mut().tainted = true;
        runtime
            .execute(
                r#"
                const from = document.getElementById("from");
                const to = document.getElementById("to");
                const log = [];
                const attempt = (name, read) => {
                    try {
                        read();
                        log.push(name + ":read");
                    } catch (error) {
                        log.push(name + ":" + error.name);
                    }
                };
                attempt("before", () => to.getContext("2d").getImageData(0, 0, 1, 1));
                to.getContext("2d").drawImage(from, 0, 0);
                attempt("pixels", () => to.getContext("2d").getImageData(0, 0, 1, 1));
                attempt("url", () => to.toDataURL());
                attempt("blob", () => to.toBlob(() => {}));
                to.width = 2;
                attempt("reset", () => to.getContext("2d").getImageData(0, 0, 1, 1));
                document.getElementById("status").textContent = log.join(" ");
                "#,
            )
            .expect("script should run");
        let document = document.borrow();
        assert_eq!(
            document.text_content(node("status")),
            "before:read pixels:SecurityError url:SecurityError blob:SecurityError reset:read"
        );
    }

    #[test]
    fn a_base_elsewhere_does_not_hide_where_a_picture_came_from() {
        let document = crate::dom::Document::parse(
            r#"<html><head><base href="https://files.ceri.invalid/"></head><body>
            <img id="moved" src="a.png"><img id="own" src="https://app.ceri.invalid/a.png">
            </body></html>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.base_url = Some(AppUrl::parse("https://app.ceri.invalid/").expect("url"));
        let node = |id: &str| document.borrow().find_element_by_id(id).expect(id);
        assert!(runtime.taints_canvas(node("moved")));
        assert!(!runtime.taints_canvas(node("own")));
    }

    #[test]
    fn rectangles_cover_pixels_by_area_and_compose_source_over() {
        let mut bitmap = Bitmap::new(4, 2);
        bitmap.fill_rect((0.5, 0.0, 2.0, 1.0), Color::opaque(255, 0, 0));
        assert_eq!(bitmap.pixels[0], [128, 0, 0, 128]);
        assert_eq!(bitmap.pixels[1], [255, 0, 0, 255]);
        assert_eq!(bitmap.pixels[2], [128, 0, 0, 128]);
        assert_eq!(bitmap.pixels[3], [0; 4]);
        bitmap.fill_rect(
            (0.0, 0.0, -4.0, 1.0),
            Color {
                red: 0,
                green: 0,
                blue: 255,
                alpha: 128,
            },
        );
        assert_eq!(
            bitmap.pixels[0],
            [128, 0, 0, 128],
            "a flipped rect starts at its far edge"
        );
        bitmap.fill_rect(
            (0.0, 0.0, 4.0, 1.0),
            Color {
                red: 0,
                green: 0,
                blue: 255,
                alpha: 128,
            },
        );
        assert_eq!(bitmap.pixels[1], [127, 0, 128, 255]);
        bitmap.clear_rect((1.0, 0.0, 1.0, 0.5));
        assert_eq!(bitmap.pixels[1], [63, 0, 64, 127]);
        assert_eq!(unpremultiply(bitmap.pixels[1]), [126, 0, 129, 127]);
        assert_eq!(bitmap.image_data(-1, 1, 2, 1), vec![0; 8]);
    }

    #[test]
    fn pictures_draw_under_the_transform_clip_alpha_blend_and_shadow_in_force() {
        let mut source = Bitmap::new(2, 1);
        source.pixels = Rc::new(vec![[255, 0, 0, 255], [0, 0, 0, 0]]);
        let document = crate::dom::Document::parse("<html><body></body></html>").unwrap();
        let node = document.root();
        let draw = |change: &dyn Fn(&mut CanvasContextData)| {
            let mut context = CanvasContextData::new(node, 4, 2);
            Rc::make_mut(&mut context.bitmap.pixels).fill([0, 0, 255, 255]);
            change(&mut context);
            let size = (0.0, 0.0, 2.0, 1.0);
            let picture = Picture::new(source.clone(), size, size, Sampling::Nearest).unwrap();
            context.draw_picture(&picture);
            let shown = |pixel: &[u8; 4]| match pixel {
                [255, 0, 0, 255] => 'r',
                [0, 0, 255, 255] => 'b',
                [0, 0, 0, 255] => 'k',
                [0, 0, 0, 0] => '.',
                [128, 0, 127, 255] => 'h',
                _ => '?',
            };
            context.bitmap.pixels.iter().map(shown).collect::<String>()
        };
        assert_eq!(draw(&|_| {}), "rbbbbbbb");
        assert_eq!(
            draw(&|context| context.state.transform = [2.0, 0.0, 0.0, 2.0, 0.0, 0.0]),
            "rrbbrrbb"
        );
        assert_eq!(
            draw(&|context| context.state.transform = [-1.0, 0.0, 0.0, 1.0, 3.0, 1.0]),
            "bbbbbbrb"
        );
        assert_eq!(
            draw(&|context| context.state.transform = [0.0; 6]),
            "bbbbbbbb"
        );
        assert_eq!(draw(&|context| context.state.alpha = 0.5), "hbbbbbbb");
        assert_eq!(
            draw(&|context| context.state.composite = Composite::DestinationOut),
            ".bbbbbbb"
        );
        assert_eq!(
            draw(&|context| context.state.composite = Composite::DestinationIn),
            "b......."
        );
        assert_eq!(
            draw(&|context| context.state.composite = Composite::Copy),
            "r......."
        );
        assert_eq!(
            draw(&|context| {
                context.state.composite = Composite::SourceIn;
                context.state.shadow_color = Color::BLACK;
                context.state.shadow_offset = (2.0, 1.0);
            }),
            "........"
        );
        assert_eq!(
            draw(&|context| {
                let left = context.rect_path((0.0, 0.0, 1.0, 2.0));
                context.clip_to(&left, false);
                context.state.transform = [2.0, 0.0, 0.0, 2.0, 0.0, 0.0];
            }),
            "rbbbrbbb"
        );
        assert_eq!(
            draw(&|context| {
                context.state.shadow_color = Color::BLACK;
                context.state.shadow_offset = (2.0, 1.0);
            }),
            "rbbbbbkb"
        );
    }

    #[test]
    fn images_scale_with_low_quality_bilinear_and_clipped_source_rectangles() {
        let mut source = Bitmap::new(2, 1);
        source.pixels = Rc::new(vec![[0, 0, 0, 255], [255, 255, 255, 255]]);
        let place = |bitmap: &mut Bitmap, from, to| {
            let picture = Picture::new(source.clone(), from, to, Sampling::FixedBilinear).unwrap();
            bitmap.draw_image(&picture, picture.to);
        };
        let mut bitmap = Bitmap::new(4, 1);
        place(&mut bitmap, (0.0, 0.0, 2.0, 1.0), (0.0, 0.0, 4.0, 1.0));
        let reds = bitmap
            .pixels
            .iter()
            .map(|pixel| pixel[0])
            .collect::<Vec<_>>();
        // chromium's low quality bilinear keeps four bits of subpixel position
        assert_eq!(reds, [0, 63, 191, 255]);
        let mut copy = Bitmap::new(4, 1);
        place(&mut copy, (-2.0, 0.0, 4.0, 1.0), (0.0, 0.0, 4.0, 1.0));
        let copied = copy.pixels.iter().map(|pixel| pixel[3]).collect::<Vec<_>>();
        assert_eq!(
            copied,
            [0, 0, 255, 255],
            "the part of the source past the picture draws nothing"
        );
        assert_eq!(copy.pixels[2], [0, 0, 0, 255]);
        let mut exact = Bitmap::new(2, 1);
        place(&mut exact, (0.0, 0.0, 2.0, 1.0), (0.0, 0.0, 2.0, 1.0));
        assert_eq!(exact.pixels, source.pixels);
    }

    #[test]
    fn base64_pads_partial_groups() {
        assert_eq!(
            ["", "f", "fo", "foo", "foob"].map(|text| base64(text.as_bytes())),
            ["", "Zg==", "Zm8=", "Zm9v", "Zm9vYg=="]
        );
    }

    #[test]
    fn image_data_writes_straight_colours_through_a_dirty_rectangle() {
        let mut bitmap = Bitmap::new(3, 1);
        let data = [10, 20, 30, 255, 200, 100, 50, 128, 1, 2, 3, 0];
        bitmap.put_image_data(&data, (3, 1), (0, 0), (1.0, 0.0, 5.0, 1.0));
        assert_eq!(bitmap.pixels[0], [0; 4]);
        assert_eq!(
            bitmap.image_data(0, 0, 3, 1)[4..],
            [199, 100, 50, 128, 0, 0, 0, 0]
        );
        assert_eq!(non_negative_integer("  +42px"), Some(42));
        assert_eq!(non_negative_integer("-3"), None);
        assert_eq!(non_negative_integer("3000000000"), None);
    }

    #[test]
    fn banded_polyline_stroke_matches_svg_path_coverage_bit_exact() {
        for (dpr, join, cap) in [
            (1.0_f32, LineJoin::Miter, LineCap::Butt),
            (1.5_f32, LineJoin::Round, LineCap::Round),
            (2.0_f32, LineJoin::Bevel, LineCap::Square),
        ] {
            let transform = [dpr, 0.0, 0.0, dpr, 0.0, 0.0];
            let back = inverse(transform).unwrap();
            let size = ((240.0 * dpr) as u32, (48.0 * dpr) as u32);
            let mut path = Vec::with_capacity(300);
            for i in 0..300 {
                let x = i as f32 * 0.8 * dpr;
                let y = (24.0 + ((i as f32 * 0.23).sin() * 14.0) + ((i as f32 * 0.71).cos() * 5.0))
                    * dpr;
                if i == 0 {
                    path.push(Segment::Move((x, y)));
                } else {
                    path.push(Segment::Line((x, y)));
                }
            }
            let pen = Pen {
                width: 1.2,
                cap,
                join,
                miter_limit: 10.0,
                dash: &[],
                dash_offset: 0.0,
            };
            let user: Vec<Segment> = path.iter().map(|&s| map_segment(back, s)).collect();
            let expected =
                crate::svg::path_coverage(&user, transform, Some(pen), false, size).unwrap();
            let actual = stroke_polyline_coverage(&path, back, transform, pen, size).unwrap();
            assert_eq!(actual.left, expected.left, "dpr={dpr}");
            assert_eq!(actual.top, expected.top, "dpr={dpr}");
            assert_eq!(actual.width, expected.width, "dpr={dpr}");
            let diffs: Vec<_> = actual
                .values
                .iter()
                .zip(&expected.values)
                .enumerate()
                .filter(|(_, (a, b))| a != b)
                .take(10)
                .map(|(i, (a, b))| {
                    (
                        actual.left + (i % actual.width) as i32,
                        actual.top + (i / actual.width) as i32,
                        *a,
                        *b,
                    )
                })
                .collect();
            assert!(diffs.is_empty(), "dpr={dpr} diffs={diffs:?}");
        }
    }

    #[test]
    fn shadows_of_any_size_cost_only_what_the_bitmap_shows() {
        let document = crate::dom::Document::parse(
            r#"<html><body><canvas id="c" width="40" height="40"></canvas><p id="status"></p></body></html>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r##"
                const c = document.getElementById("c").getContext("2d");
                const at = (x, y) => c.getImageData(x, y, 1, 1).data[3];
                const seen = [];
                c.shadowColor = "#000";
                c.shadowOffsetX = 20;
                c.fillRect(0, 0, 10, 10);
                seen.push(at(25, 5), at(35, 5));
                c.clearRect(0, 0, 40, 40);
                c.shadowBlur = 4;
                c.fillRect(0, 10, 10, 10);
                seen.push(at(25, 15), at(30, 15) > 80 && at(30, 15) < 140, at(38, 15));
                c.shadowBlur = 1e30;
                c.fillRect(0, 0, 40, 40);
                c.shadowOffsetX = c.shadowOffsetY = -1e30;
                c.fillRect(0, 0, 40, 40);
                document.getElementById("status").textContent = seen.join(" ");
                "##,
            )
            .expect("canvas drawing should run");
        let document = document.borrow();
        let status = document.find_element_by_id("status").expect("status");
        assert_eq!(document.text_content(status), "255 0 248 true 0");
    }
}
