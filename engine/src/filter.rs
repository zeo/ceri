// filter and backdrop-filter: the functions as parsed and resolved, and what they do to a
// premultiplied rgba surface, computed as chromium's skia raster backend does so blurs and
// shadows land on the same pixels

use crate::css::{Color, FilterList, Length, Style, parse_color, parse_length, split_words};
use crate::scaled::{Room, Scaled, Texels};
use crate::threads::{share_rows, sharers};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Filter<L = f32> {
    // the standard deviation
    Blur(L),
    // unlike a box-shadow's blur radius, the third length is the standard deviation itself
    DropShadow {
        offset: (L, L),
        blur: L,
        color: Color,
    },
    // row-major 4x5 over unpremultiplied rgba in 0..1, the fifth column added
    Matrix([f32; 20]),
}

// a box's filter and backdrop-filter lists, resolved to css pixels
#[derive(Clone, Debug, Default, PartialEq)]
struct FiltersInner {
    own: Vec<Filter>,
    backdrop: Vec<Filter>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Filters(Option<Box<FiltersInner>>);

impl Filters {
    #[inline]
    pub(crate) fn own(&self) -> &[Filter] {
        self.0.as_deref().map_or(&[], |inner| &inner.own)
    }

    #[inline]
    pub(crate) fn backdrop(&self) -> &[Filter] {
        self.0.as_deref().map_or(&[], |inner| &inner.backdrop)
    }

    #[inline]
    pub(crate) fn of(style: &Style, font_size: f32) -> Self {
        if style.filter.is_none() && style.backdrop_filter.is_none() {
            return Self(None);
        }
        Self::resolve_non_empty(style, font_size)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn resolve_non_empty(style: &Style, font_size: f32) -> Self {
        let resolve = |list: Option<FilterList>| {
            list.map_or_else(Vec::new, |list| {
                let length = |length: Length| {
                    length
                        .resolve(0.0, font_size)
                        .unwrap_or(0.0)
                        .clamp(-2048.0, 2048.0)
                };
                list.filters()
                    .iter()
                    .map(|filter| match *filter {
                        Filter::Blur(sigma) => Filter::Blur(length(sigma).max(0.0)),
                        Filter::DropShadow {
                            offset,
                            blur,
                            color,
                        } => Filter::DropShadow {
                            offset: (length(offset.0), length(offset.1)),
                            blur: length(blur).max(0.0),
                            color,
                        },
                        Filter::Matrix(matrix) => Filter::Matrix(matrix),
                    })
                    .collect()
            })
        };
        let own = resolve(style.filter);
        let backdrop = resolve(style.backdrop_filter);
        if own.is_empty() && backdrop.is_empty() {
            Self(None)
        } else {
            Self(Some(Box::new(FiltersInner { own, backdrop })))
        }
    }
}

// the whole list, or None when any function is unknown or malformed
pub(crate) fn parse(value: &str) -> Option<Vec<Filter<Length>>> {
    let mut filters = Vec::new();
    for (name, arguments) in crate::transform::functions(value)? {
        let [argument] = arguments[..] else {
            return None;
        };
        let name = name.to_ascii_lowercase();
        filters.push(match name.as_str() {
            "blur" if argument.is_empty() => Filter::Blur(Length::px(0.0)),
            "blur" => Filter::Blur(parse_length(argument)?),
            "drop-shadow" => parse_drop_shadow(argument)?,
            "hue-rotate" if argument.is_empty() => Filter::Matrix(hue_rotate(0.0)),
            "hue-rotate" => Filter::Matrix(hue_rotate(crate::transform::parse_angle(argument)?)),
            _ => {
                let amount = if argument.is_empty() {
                    1.0
                } else {
                    parse_amount(argument)?
                };
                Filter::Matrix(color_matrix(&name, amount)?)
            }
        });
    }
    (!filters.is_empty()).then_some(filters)
}

fn parse_amount(value: &str) -> Option<f32> {
    let trimmed = value.trim();
    let amount = match trimmed.strip_suffix('%') {
        Some(percent) => percent.trim().parse::<f32>().ok()? / 100.0,
        None => trimmed
            .parse::<f32>()
            .ok()
            .or_else(|| crate::css::math::eval_number(trimmed))
            .or_else(|| crate::css::math::eval_percentage(trimmed).map(|pct| pct / 100.0))?,
    };
    (amount.is_finite() && amount >= 0.0).then_some(amount)
}

// two or three lengths and an optional color on either side of them
fn parse_drop_shadow(value: &str) -> Option<Filter<Length>> {
    let mut lengths = Vec::new();
    let mut color = None;
    for word in split_words(value) {
        if let Some(length) = parse_length(word) {
            lengths.push(length);
        } else if color.is_none() {
            color = Some(parse_color(word)?);
        } else {
            return None;
        }
    }
    if !(2..=3).contains(&lengths.len()) {
        return None;
    }
    Some(Filter::DropShadow {
        offset: (lengths[0], lengths[1]),
        blur: lengths.get(2).copied().unwrap_or(Length::px(0.0)),
        color: color.or_else(|| parse_color("currentcolor"))?,
    })
}

// the matrices from the filter effects spec; amounts past one clamp where it says so
fn color_matrix(name: &str, amount: f32) -> Option<[f32; 20]> {
    let scale = |rgb: f32, alpha: f32, offset: f32| {
        [
            rgb, 0.0, 0.0, 0.0, offset, 0.0, rgb, 0.0, 0.0, offset, 0.0, 0.0, rgb, 0.0, offset,
            0.0, 0.0, 0.0, alpha, 0.0,
        ]
    };
    let mix = |coefficients: [f32; 9]| {
        let [a, b, c, d, e, f, g, h, i] = coefficients;
        [
            a, b, c, 0.0, 0.0, d, e, f, 0.0, 0.0, g, h, i, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0,
        ]
    };
    let rest = 1.0 - amount.min(1.0);
    Some(match name {
        "brightness" => scale(amount, 1.0, 0.0),
        "contrast" => scale(amount, 1.0, 0.5 - 0.5 * amount),
        "invert" => scale(1.0 - 2.0 * amount.min(1.0), 1.0, amount.min(1.0)),
        "opacity" => scale(1.0, amount.min(1.0), 0.0),
        "saturate" => mix([
            0.213 + 0.787 * amount,
            0.715 - 0.715 * amount,
            0.072 - 0.072 * amount,
            0.213 - 0.213 * amount,
            0.715 + 0.285 * amount,
            0.072 - 0.072 * amount,
            0.213 - 0.213 * amount,
            0.715 - 0.715 * amount,
            0.072 + 0.928 * amount,
        ]),
        "grayscale" => mix([
            0.2126 + 0.7874 * rest,
            0.7152 - 0.7152 * rest,
            0.0722 - 0.0722 * rest,
            0.2126 - 0.2126 * rest,
            0.7152 + 0.2848 * rest,
            0.0722 - 0.0722 * rest,
            0.2126 - 0.2126 * rest,
            0.7152 - 0.7152 * rest,
            0.0722 + 0.9278 * rest,
        ]),
        "sepia" => mix([
            0.393 + 0.607 * rest,
            0.769 - 0.769 * rest,
            0.189 - 0.189 * rest,
            0.349 - 0.349 * rest,
            0.686 + 0.314 * rest,
            0.168 - 0.168 * rest,
            0.272 - 0.272 * rest,
            0.534 - 0.534 * rest,
            0.131 + 0.869 * rest,
        ]),
        _ => return None,
    })
}

fn hue_rotate(angle: f32) -> [f32; 20] {
    let (sin, cos) = angle.sin_cos();
    let mix = [
        0.213 + cos * 0.787 - sin * 0.213,
        0.715 - cos * 0.715 - sin * 0.715,
        0.072 - cos * 0.072 + sin * 0.928,
        0.213 - cos * 0.213 + sin * 0.143,
        0.715 + cos * 0.285 + sin * 0.140,
        0.072 - cos * 0.072 - sin * 0.283,
        0.213 - cos * 0.213 - sin * 0.787,
        0.715 - cos * 0.715 + sin * 0.715,
        0.072 + cos * 0.928 + sin * 0.072,
    ];
    let mut matrix = [0.0; 20];
    for row in 0..3 {
        matrix[row * 5..row * 5 + 3].copy_from_slice(&mix[row * 3..row * 3 + 3]);
    }
    matrix[18] = 1.0;
    matrix
}

// how far past its content a list can draw, in css pixels: a blur spreads three standard
// deviations, and a shadow its offset as well
pub(crate) fn reach(filters: &[Filter]) -> f32 {
    filters
        .iter()
        .map(|filter| match *filter {
            Filter::Blur(sigma) => 3.0 * sigma + 2.0,
            Filter::DropShadow { offset, blur, .. } => {
                offset.0.abs().max(offset.1.abs()) + 3.0 * blur + 2.0
            }
            Filter::Matrix(_) => 0.0,
        })
        .sum()
}

// how many pixels of a surface, `scale` to a css pixel, lie at most between one that a list went
// over and those that it is made of
pub(crate) fn reach_in_pixels(filters: &[Filter], scale: f32) -> f32 {
    // to make one of many and many of one takes in those around as well
    let many = pixels_in_one(filters, scale);
    reach(filters) * scale + if many > 1 { 4.0 * many as f32 } else { 0.0 }
}

// how many pixels of a surface, `scale` to a css pixel, may go into one along each side before a
// list goes over it, as the first thing it does is a blur too wide for that to show
pub(crate) fn pixels_in_one(filters: &[Filter], scale: f32) -> usize {
    let mut many = None;
    for filter in filters {
        match filter {
            Filter::Blur(sigma) => {
                many.get_or_insert_with(|| crate::coarse::pixels_in_one(sigma * scale));
            }
            // one draws what it is the shadow of as well
            Filter::DropShadow { .. } => return 1,
            Filter::Matrix(_) => {}
        }
    }
    many.unwrap_or(1)
}

// a premultiplied rgba surface that a list goes over
pub(crate) struct Surface<'a> {
    pub(crate) pixels: &'a mut [u8],
    pub(crate) size: (usize, usize),
    // its pixels to a css pixel
    pub(crate) scale: f32,
    // a backdrop is read past the edges as if mirrored there, as chromium tiles one before it
    // filters it, while an element's content fades out past them
    pub(crate) mirrored: bool,
    // where on it the element starts, from which pixels are counted that a blur takes many at
    // once of, so that it comes out the same wherever it has scrolled to
    pub(crate) corner: (i32, i32),
    // whether each of its pixels is one for many already
    pub(crate) coarse: bool,
}

// a layer that a filter went over, as it was painted and as it came out
#[derive(Default)]
struct FilteredLayer {
    filters: Vec<Filter>,
    size: (usize, usize),
    scale: f32,
    mirrored: bool,
    painted: Vec<u8>,
    filtered: Vec<u8>,
}

#[derive(Default)]
struct FilteredLayers {
    // the latest last
    layers: Vec<FilteredLayer>,
    // how many went in since one was last of use, and how many more are not kept for that
    wasted: u32,
    skipped: u32,
}

thread_local! {
    static FILTERED: std::cell::RefCell<FilteredLayers> = const {
        std::cell::RefCell::new(FilteredLayers {
            layers: Vec::new(),
            wasted: 0,
            skipped: 0,
        })
    };
}

pub(crate) fn forget_filtered() {
    FILTERED.take();
}

// the same for a layer of a page, which frame after frame can paint alike while something else
// in the page moves: telling that takes a fraction of the time a filter does
pub(crate) fn apply_to_layer(filters: &[Filter], surface: Surface<'_>) {
    const MOST_BYTES: usize = 32 * 1024 * 1024;
    const LEAST_BYTES: usize = 16 * 1024;
    const WASTED: u32 = 8;
    const SKIPPED: u32 = 40;
    let length = surface.pixels.len();
    if filters.is_empty() || surface.coarse || length < LEAST_BYTES || length * 2 > MOST_BYTES {
        return apply(filters, surface);
    }
    let Surface {
        size,
        scale,
        mirrored,
        ..
    } = surface;
    FILTERED.with_borrow_mut(|kept| {
        let alike = |layer: &FilteredLayer| {
            layer.size == size
                && layer.scale == scale
                && layer.mirrored == mirrored
                && layer.filters == filters
                && layer.painted == surface.pixels
        };
        if let Some(at) = kept.layers.iter().rposition(alike) {
            let layer = kept.layers.remove(at);
            surface.pixels.copy_from_slice(&layer.filtered);
            kept.layers.push(layer);
            (kept.wasted, kept.skipped) = (0, 0);
            crate::profile::count("paint: filtered layer taken");
            return;
        }
        if kept.skipped > 0 {
            kept.skipped -= 1;
            return apply(filters, surface);
        }
        kept.wasted += 1;
        if kept.wasted == WASTED {
            (kept.wasted, kept.skipped) = (0, SKIPPED);
        }
        let mut held: usize = kept.layers.iter().map(|layer| layer.painted.len()).sum();
        let mut layer = FilteredLayer::default();
        while held + length > MOST_BYTES / 2 {
            layer = kept.layers.remove(0);
            held -= layer.painted.len();
        }
        layer.painted.clear();
        layer.painted.extend_from_slice(surface.pixels);
        let pixels = surface.pixels;
        apply(
            filters,
            Surface {
                pixels: &mut *pixels,
                ..surface
            },
        );
        layer.filtered.clear();
        layer.filtered.extend_from_slice(pixels);
        layer.filters = filters.to_vec();
        (layer.size, layer.scale, layer.mirrored) = (size, scale, mirrored);
        kept.layers.push(layer);
    });
}

pub(crate) fn apply(filters: &[Filter], surface: Surface<'_>) {
    let Surface {
        pixels,
        size,
        scale,
        mirrored,
        corner,
        coarse,
    } = surface;
    let mut index = 0;
    while index < filters.len() {
        match filters[index] {
            Filter::Blur(sigma) if coarse => {
                crate::coarse::blur(pixels, size, sigma * scale, mirrored);
            }
            Filter::Blur(sigma) => blur(pixels, size, sigma * scale, (mirrored, corner)),
            Filter::DropShadow {
                offset,
                blur: sigma,
                color,
            } => {
                let shift = (
                    (offset.0 * scale).round() as isize,
                    (offset.1 * scale).round() as isize,
                );
                let sigmas = (sigma * scale, sigma * scale);
                drop_shadow(pixels, size, (shift, sigmas, color), (mirrored, corner));
            }
            Filter::Matrix(_) => {
                // skia composes adjacent color filters, so no rounding happens between them
                let matrices = filters[index..]
                    .iter()
                    .map_while(|filter| match filter {
                        Filter::Matrix(matrix) => Some(matrix),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                index += matrices.len();
                apply_matrices(pixels, &matrices);
                continue;
            }
        }
        index += 1;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum EdgeMode {
    #[default]
    None,
    Duplicate,
    Wrap,
}

pub(crate) fn apply_color_matrix(pixels: &mut [u8], matrix: &[f32; 20]) {
    apply_matrices(pixels, &[matrix]);
}

pub(crate) fn apply_drop_shadow_xy(
    pixels: &mut [u8],
    size: (usize, usize),
    shift: (isize, isize),
    sigma_x: f32,
    sigma_y: f32,
    color: Color,
) {
    let shadow = (shift, (sigma_x, sigma_y), color);
    drop_shadow(pixels, size, shadow, (false, (0, 0)));
}

pub(crate) fn blur_xy_edge(
    pixels: &mut [u8],
    (width, height): (usize, usize),
    sigma_x: f32,
    sigma_y: f32,
    edge: EdgeMode,
) {
    if edge == EdgeMode::None && (sigma_x - sigma_y).abs() < 1e-6 {
        return blur(pixels, (width, height), sigma_x, (false, (0, 0)));
    }
    let sx = sigma_x.clamp(0.0, MAX_SIGMA);
    let sy = sigma_y.clamp(0.0, MAX_SIGMA);
    if edge == EdgeMode::None || width == 0 || height == 0 {
        if let Some(pass) = ThreeBox::new(sx) {
            pass.rows(pixels, (width, height));
        }
        if let Some(pass) = ThreeBox::new(sy) {
            pass.columns(pixels, (width, height));
        }
        return;
    }
    let pad_x = if ThreeBox::new(sx).is_some() {
        (3.0 * sx).ceil() as usize
    } else {
        0
    };
    let pad_y = if ThreeBox::new(sy).is_some() {
        (3.0 * sy).ceil() as usize
    } else {
        0
    };
    if pad_x == 0 && pad_y == 0 {
        return;
    }
    let pw = width + pad_x * 2;
    let ph = height + pad_y * 2;
    let mut padded = vec![0_u8; pw * ph * 4];
    let sample_idx = |i: isize, len: usize| -> usize {
        match edge {
            EdgeMode::Duplicate => i.clamp(0, len as isize - 1) as usize,
            EdgeMode::Wrap => i.rem_euclid(len as isize) as usize,
            EdgeMode::None => unreachable!(),
        }
    };
    for y in 0..ph {
        let sy_idx = sample_idx(y as isize - pad_y as isize, height) * width;
        for x in 0..pw {
            let sx_idx = sample_idx(x as isize - pad_x as isize, width);
            let src = (sy_idx + sx_idx) * 4;
            let dst = (y * pw + x) * 4;
            padded[dst..dst + 4].copy_from_slice(&pixels[src..src + 4]);
        }
    }
    if let Some(pass) = ThreeBox::new(sx) {
        pass.rows(&mut padded, (pw, ph));
    }
    if let Some(pass) = ThreeBox::new(sy) {
        pass.columns(&mut padded, (pw, ph));
    }
    for row in 0..height {
        let src = ((row + pad_y) * pw + pad_x) * 4;
        let dst = row * width * 4;
        pixels[dst..dst + width * 4].copy_from_slice(&padded[src..src + width * 4]);
    }
}

#[inline]
pub(crate) fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
pub(crate) fn linear_to_srgb(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

pub(crate) fn premul_srgb_to_linear_f32(pixels: &[u8]) -> Vec<[f32; 4]> {
    let mut out = Vec::with_capacity(pixels.len() / 4);
    for p in pixels.as_chunks::<4>().0 {
        let a = f32::from(p[3]) * (1.0 / 255.0);
        if p[3] == 0 {
            out.push([0.0; 4]);
            continue;
        }
        let inv = 1.0 / f32::from(p[3]);
        out.push([
            srgb_to_linear((f32::from(p[0]) * inv).clamp(0.0, 1.0)) * a,
            srgb_to_linear((f32::from(p[1]) * inv).clamp(0.0, 1.0)) * a,
            srgb_to_linear((f32::from(p[2]) * inv).clamp(0.0, 1.0)) * a,
            a,
        ]);
    }
    out
}

pub(crate) fn premul_linear_f32_to_srgb(linear: &[[f32; 4]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(linear.len() * 4);
    for p in linear {
        let a = p[3].clamp(0.0, 1.0);
        if a <= 1e-6 {
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        let inv = 1.0 / a;
        let to_u8 = |ch: f32| -> u8 {
            let s = linear_to_srgb((ch * inv).clamp(0.0, 1.0)) * a;
            (s.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
        };
        out.push(to_u8(p[0]));
        out.push(to_u8(p[1]));
        out.push(to_u8(p[2]));
        out.push((a * 255.0 + 0.5) as u8);
    }
    out
}

pub(crate) fn apply_color_matrix_linear(pixels: &mut [[f32; 4]], matrix: &[f32; 20]) {
    let skip_zero = matrix[19] == 0.0;
    for color in pixels.iter_mut() {
        if skip_zero && color[3] <= 0.0 {
            continue;
        }
        let inv = if color[3] > 1e-6 { 1.0 / color[3] } else { 0.0 };
        let src = [color[0] * inv, color[1] * inv, color[2] * inv, color[3]];
        let mut out = [0.0_f32; 4];
        for (row, ch) in out.iter_mut().enumerate() {
            let w = &matrix[row * 5..row * 5 + 5];
            *ch = (w[0] * src[0] + w[1] * src[1] + w[2] * src[2] + w[3] * src[3] + w[4])
                .clamp(0.0, 1.0);
        }
        *color = [out[0] * out[3], out[1] * out[3], out[2] * out[3], out[3]];
    }
}

fn box_blur_1d_f32(
    pixels: &mut [[f32; 4]],
    start: usize,
    stride: usize,
    len: usize,
    radius: usize,
    edge: EdgeMode,
    buf: &mut Vec<[f32; 4]>,
) {
    if radius == 0 || len == 0 {
        return;
    }
    buf.clear();
    buf.extend((0..len).map(|i| pixels[start + i * stride]));
    let sample = |buf: &[[f32; 4]], idx: isize| -> [f32; 4] {
        if idx >= 0 && (idx as usize) < len {
            buf[idx as usize]
        } else {
            match edge {
                EdgeMode::None => [0.0; 4],
                EdgeMode::Duplicate => buf[idx.clamp(0, len as isize - 1) as usize],
                EdgeMode::Wrap => buf[idx.rem_euclid(len as isize) as usize],
            }
        }
    };
    let win = (radius * 2 + 1) as f32;
    let inv = 1.0 / win;
    let mut sum = [0.0_f32; 4];
    for k in -(radius as isize)..=(radius as isize) {
        let s = sample(buf, k);
        for c in 0..4 {
            sum[c] += s[c];
        }
    }
    for i in 0..len {
        let dst = &mut pixels[start + i * stride];
        for c in 0..4 {
            dst[c] = sum[c] * inv;
        }
        let old = sample(buf, i as isize - radius as isize);
        let next = sample(buf, i as isize + radius as isize + 1);
        for c in 0..4 {
            sum[c] += next[c] - old[c];
        }
    }
}

pub(crate) fn blur_xy_linear(
    pixels: &mut [[f32; 4]],
    (width, height): (usize, usize),
    sigma_x: f32,
    sigma_y: f32,
    edge: EdgeMode,
) {
    if width == 0 || height == 0 {
        return;
    }
    let sx = sigma_x.clamp(0.0, MAX_SIGMA);
    let sy = sigma_y.clamp(0.0, MAX_SIGMA);
    let radius_for = |sigma: f32| -> usize {
        let w = (sigma * 3.0 * (2.0 * std::f32::consts::PI).sqrt() / 4.0 + 0.5).floor();
        if w <= 1.0 {
            0
        } else {
            ((w as usize).saturating_sub(1)) / 2
        }
    };
    let rx = radius_for(sx);
    let ry = radius_for(sy);
    let mut buf = Vec::new();
    if rx > 0 {
        for _ in 0..3 {
            for row in 0..height {
                box_blur_1d_f32(pixels, row * width, 1, width, rx, edge, &mut buf);
            }
        }
    }
    if ry > 0 {
        for _ in 0..3 {
            for col in 0..width {
                box_blur_1d_f32(pixels, col, width, height, ry, edge, &mut buf);
            }
        }
    }
}

pub(crate) fn apply_drop_shadow_linear(
    pixels: &mut [[f32; 4]],
    (width, height): (usize, usize),
    shift: (isize, isize),
    sigma_x: f32,
    sigma_y: f32,
    color: Color,
) {
    let mut shadow = pixels.to_vec();
    blur_xy_linear(
        &mut shadow,
        (width, height),
        sigma_x,
        sigma_y,
        EdgeMode::None,
    );
    let alpha = f32::from(color.alpha) * (1.0 / 255.0);
    let tint = [
        srgb_to_linear(f32::from(color.red) * (1.0 / 255.0)) * alpha,
        srgb_to_linear(f32::from(color.green) * (1.0 / 255.0)) * alpha,
        srgb_to_linear(f32::from(color.blue) * (1.0 / 255.0)) * alpha,
        alpha,
    ];
    for row in 0..height {
        let src_row = row as isize - shift.1;
        if !(0..height as isize).contains(&src_row) {
            continue;
        }
        for col in 0..width {
            let src_col = col as isize - shift.0;
            if !(0..width as isize).contains(&src_col) {
                continue;
            }
            let target = &mut pixels[row * width + col];
            if target[3] >= 1.0 - 1e-6 {
                continue;
            }
            let cov = shadow[src_row as usize * width + src_col as usize][3];
            if cov <= 0.0 {
                continue;
            }
            let inv = 1.0 - target[3];
            for c in 0..4 {
                target[c] = (target[c] + tint[c] * cov * inv).clamp(0.0, 1.0);
            }
        }
    }
}

fn apply_matrices(pixels: &mut [u8], matrices: &[&[f32; 20]]) {
    let skip_zero = matrices.iter().all(|matrix| matrix[19] == 0.0);
    for pixel in pixels.as_chunks_mut::<4>().0 {
        if skip_zero && pixel[3] == 0 {
            continue;
        }
        let mut color = [0.0_f32; 4];
        for (channel, value) in color.iter_mut().zip(pixel.iter()) {
            *channel = f32::from(*value) * (1.0 / 255.0);
        }
        for matrix in matrices {
            let inverse = 1.0 / color[3];
            let inverse = if inverse.is_finite() { inverse } else { 0.0 };
            let source = [
                color[0] * inverse,
                color[1] * inverse,
                color[2] * inverse,
                color[3],
            ];
            let mut output = [0.0_f32; 4];
            for (row, channel) in output.iter_mut().enumerate() {
                let weights = &matrix[row * 5..row * 5 + 5];
                *channel = (weights[0] * source[0]
                    + weights[1] * source[1]
                    + weights[2] * source[2]
                    + weights[3] * source[3]
                    + weights[4])
                    .clamp(0.0, 1.0);
            }
            color = [
                output[0] * output[3],
                output[1] * output[3],
                output[2] * output[3],
                output[3],
            ];
        }
        for (value, channel) in pixel.iter_mut().zip(color) {
            *value = (channel * 255.0 + 0.5) as u8;
        }
    }
}

// skia's raster blur clamps here and rescales the image for anything larger
const MAX_SIGMA: f32 = 135.0;
// a shadow is blurred in one go up to here, past which it is too faint to tell apart
pub(crate) const MAX_SHADOW_SIGMA: f32 = 532.0;

// a picture with one pixel for many of the surface's, blurred that far
struct Small {
    pixels: Vec<u8>,
    size: (usize, usize),
    many: usize,
    // how far before the surface it starts
    before: (usize, usize),
}

impl Small {
    fn blurred(
        pixels: &[u8],
        size: (usize, usize),
        (sigma, many): (f32, usize),
        (mirrored, corner): (bool, (i32, i32)),
    ) -> Self {
        let before = |corner: i32| (-corner).rem_euclid(many as i32) as usize;
        let before = (before(corner.0), before(corner.1));
        let part = crate::coarse::Part {
            pixels,
            stride: size.0 * 4,
            size,
            before,
        };
        let (mut pixels, size) = crate::coarse::shrink(part, many, !mirrored);
        crate::coarse::blur(&mut pixels, size, sigma / many as f32, mirrored);
        Self {
            pixels,
            size,
            many,
            before,
        }
    }

    // as large as a surface of that size again
    fn spread_out(&self, size: (usize, usize)) -> Scaled<'_> {
        let steps = |before: usize, count: usize, length: usize| {
            crate::coarse::steps(before..before + count, self.many, length)
        };
        Scaled::new(
            Texels::Premultiplied(self.pixels.as_chunks().0),
            self.size.0 as u32,
            steps(self.before.0, size.0, self.size.0),
            steps(self.before.1, size.1, self.size.1),
        )
    }
}

fn blur(
    pixels: &mut [u8],
    (width, height): (usize, usize),
    sigma: f32,
    (mirrored, corner): (bool, (i32, i32)),
) {
    if width == 0 || height == 0 {
        return;
    }
    let many = crate::coarse::pixels_in_one(sigma);
    if many > 1 {
        let small = Small::blurred(pixels, (width, height), (sigma, many), (mirrored, corner));
        let large = small.spread_out((width, height));
        let threads = sharers(width * height, WORTH_ONE * 2);
        share_rows(pixels, width * 4, threads, |first, rows| {
            let mut room = Room::default();
            for (nth, row) in rows.chunks_exact_mut(width * 4).enumerate() {
                row.copy_from_slice(large.row(first + nth, 0..width, &mut room).as_flattened());
            }
        });
        return;
    }
    let Some(pass) = ThreeBox::new(sigma) else {
        return;
    };
    if !mirrored {
        pass.blur(pixels, (width, height));
        return;
    }
    let pad = (3.0 * sigma).ceil() as usize;
    let size = (width + pad * 2, height + pad * 2);
    let mut padded = vec![0; size.0 * size.1 * 4];
    for (row, target) in padded.chunks_exact_mut(size.0 * 4).enumerate() {
        let source = mirror(row as isize - pad as isize, height) * width;
        for (column, target) in target.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let index = (source + mirror(column as isize - pad as isize, width)) * 4;
            target.copy_from_slice(&pixels[index..index + 4]);
        }
    }
    pass.blur(&mut padded, size);
    for (row, target) in pixels.chunks_exact_mut(width * 4).enumerate() {
        let start = ((row + pad) * size.0 + pad) * 4;
        target.copy_from_slice(&padded[start..start + width * 4]);
    }
}

// skia blurs a mask no further than this
pub(crate) const MAX_MASK_SIGMA: f32 = 128.0;

// blurs what something is drawn through, as the shadow of text is, which has a byte to a pixel,
// and rows and columns that come in fours. where it is blurred little, skia shares each pixel out
// by the discrete gaussian in place of three passes of a box
pub(crate) fn blur_mask(mask: &mut [u8], (width, height): (usize, usize), sigma: f32) {
    let sigma = sigma.min(MAX_MASK_SIGMA);
    if sigma < 2.0 {
        let weights = discrete_gaussian(sigma);
        if weights.len() > 1 {
            crate::coarse::share_out::<1>(mask, (width, height), &weights, false);
        }
        return;
    }
    let Some(pass) = ThreeBox::new(sigma) else {
        return;
    };
    // along its rows once they are columns, and down its columns, four of which go for a pixel
    let mut turned = vec![0; mask.len()];
    turn_mask(mask, width, &mut turned);
    pass.columns(&mut turned, (height / 4, width));
    turn_mask(&turned, height, mask);
    pass.columns(mask, (width / 4, height));
}

// puts the columns of a mask into another as its rows
fn turn_mask(from: &[u8], width: usize, to: &mut [u8]) {
    // a few at a time, so that what is read stays near
    const BLOCK: usize = 16;
    let height = from.len() / width;
    for (block, rows) in to.chunks_mut(height * BLOCK).enumerate() {
        for left in (0..height).step_by(BLOCK) {
            for (row, target) in rows.chunks_exact_mut(height).enumerate() {
                for column in left..(left + BLOCK).min(height) {
                    target[column] = from[column * width + block * BLOCK + row];
                }
            }
        }
    }
}

// the share of a pixel itself, and of those one, two and more away from it on each side: bessel
// functions of the variance over its exponential, as long as they make a hundredth
fn discrete_gaussian(sigma: f32) -> Vec<f32> {
    let half = f64::from(sigma * sigma) / 2.0;
    let mut weights = Vec::new();
    let mut first = (-2.0 * half).exp();
    for away in 0_i32.. {
        let (mut term, mut sum) = (first, first);
        for step in 1..16 {
            term *= half * half / f64::from(step * (step + away));
            sum += term;
        }
        if away > 0 && sum <= 0.01 {
            break;
        }
        weights.push(sum as f32);
        first *= half / f64::from(away + 1);
    }
    let all = weights[0] + 2.0 * weights[1..].iter().sum::<f32>();
    weights.iter().map(|weight| weight / all).collect()
}

// as skia's mirror tiling, which repeats the edge pixel: ... 1 0 | 0 1 ...
pub(crate) fn mirror(index: isize, length: usize) -> usize {
    let period = 2 * length as isize;
    let folded = index.rem_euclid(period);
    (if folded < length as isize {
        folded
    } else {
        period - 1 - folded
    }) as usize
}

// skia's drop shadow: the input blurred, tinted to the color through its alpha, moved, and
// drawn under the input
fn drop_shadow(
    pixels: &mut [u8],
    (width, height): (usize, usize),
    (shift, sigmas, color): ((isize, isize), (f32, f32), Color),
    (mirrored, corner): (bool, (i32, i32)),
) {
    if width == 0 || height == 0 {
        return;
    }
    let size = (width, height);
    let many = crate::coarse::pixels_in_one(sigmas.0);
    let even = mirrored || (sigmas.0 - sigmas.1).abs() < 1e-6;
    let (small, whole) = if even && many > 1 {
        let wide = (sigmas.0, many);
        let small = Small::blurred(pixels, size, wide, (mirrored, corner));
        (Some(small), Vec::new())
    } else {
        let mut whole = pixels.to_vec();
        if even {
            blur(&mut whole, size, sigmas.0, (mirrored, corner));
        } else {
            blur_xy_edge(&mut whole, size, sigmas.0, sigmas.1, EdgeMode::None);
        }
        (None, whole)
    };
    let alpha = f32::from(color.alpha) / 255.0;
    let tint = [color.red, color.green, color.blue, 255].map(|channel| f32::from(channel) * alpha);
    // the columns with a shadow, as far as they are on the surface
    let columns = shift.0.max(0) as usize..(width as isize + shift.0.min(0)).max(0) as usize;
    if columns.start >= columns.end {
        return;
    }
    let large = small.as_ref().map(|small| small.spread_out(size));
    let threads = sharers(width * height, WORTH_ONE * 2);
    share_rows(pixels, width * 4, threads, |first, rows| {
        let mut room = Room::default();
        for (nth, target) in rows.chunks_exact_mut(width * 4).enumerate() {
            let Ok(row) = usize::try_from((first + nth) as isize - shift.1) else {
                continue;
            };
            if row >= height {
                continue;
            }
            let shadow = match &large {
                Some(large) => large.row(row, 0..width, &mut room),
                None => &whole.as_chunks::<4>().0[row * width..][..width],
            };
            let from = (columns.start as isize - shift.0) as usize;
            let target = &mut target.as_chunks_mut::<4>().0[columns.clone()];
            for (target, shadow) in target.iter_mut().zip(&shadow[from..]) {
                if target[3] == 255 || shadow[3] == 0 {
                    continue;
                }
                let coverage = f32::from(shadow[3]) / 255.0;
                let inverse = 255 - u32::from(target[3]);
                for (value, tint) in target.iter_mut().zip(tint) {
                    let under = (tint * coverage + 0.5) as u32;
                    *value = (u32::from(*value) + (under * inverse + 127) / 255).min(255) as u8;
                }
            }
        }
    });
}

// skia's raster blur for 8-bit colors: three box passes run in one sweep stand in for the
// gaussian, with the sums kept whole between passes; chromium builds skia to take this path
// for small blurs too
struct ThreeBox {
    window: usize,
    border: usize,
    factor: u64,
    half: u32,
}

// the pixels of a pass that are worth a thread of their own
const WORTH_ONE: usize = 64 * 1024;

// puts columns of a picture that is `width` wide, from the one numbered `first` on, into another
// as its rows, which are `length` long
fn turn(from: &[u8], (width, first): (usize, usize), to: &mut [u8], length: usize) {
    // a few at a time, so that what is read stays near
    const BLOCK: usize = 16;
    let (from, to) = (from.as_chunks::<4>().0, to.as_chunks_mut::<4>().0);
    let rows = to.len() / length;
    for top in (0..rows).step_by(BLOCK) {
        for left in (0..length).step_by(BLOCK) {
            for row in top..(top + BLOCK).min(rows) {
                let target = &mut to[row * length..(row + 1) * length];
                for column in left..(left + BLOCK).min(length) {
                    target[column] = from[column * width + first + row];
                }
            }
        }
    }
}

// how many lines a pass takes side by side, and their channels
const LINES: usize = 8;
const LANES: usize = LINES * 4;

impl ThreeBox {
    fn new(sigma: f32) -> Option<Self> {
        let window = (sigma * 3.0 * (2.0 * std::f32::consts::PI).sqrt() / 4.0 + 0.5).floor();
        let window = window.max(1.0) as usize;
        if window <= 1 {
            return None;
        }
        let odd = window % 2 == 1;
        let divisor = (window * window * window + if odd { 0 } else { window * window }) as u32;
        Some(Self {
            window,
            border: if odd {
                3 * ((window - 1) / 2)
            } else {
                3 * (window / 2) - 1
            },
            factor: (f64::from(divisor).recip() * 4_294_967_296.0).round() as u64,
            half: divisor.div_ceil(2),
        })
    }

    // rows first, then columns, each read past its ends as transparent
    fn blur(&self, pixels: &mut [u8], size: (usize, usize)) {
        self.rows(pixels, size);
        self.columns(pixels, size);
    }

    fn rows(&self, pixels: &mut [u8], (width, height): (usize, usize)) {
        let threads = sharers(width * height, WORTH_ONE);
        if threads < 2 {
            return self.lines(pixels, (width, 1), (height, width));
        }
        share_rows(pixels, width * 4, threads, |_, part| {
            self.lines(part, (width, 1), (part.len() / (width * 4), width));
        });
    }

    fn columns(&self, pixels: &mut [u8], (width, height): (usize, usize)) {
        let threads = sharers(width * height, WORTH_ONE);
        if threads < 2 {
            return self.lines(pixels, (height, width), (width, 1));
        }
        // each thread turns columns into rows of its own, and then puts some rows back
        let mut turned = vec![0; pixels.len()];
        let upright = &*pixels;
        share_rows(&mut turned, height * 4, threads, |first, part| {
            let columns = part.len() / (height * 4);
            turn(upright, (width, first), part, height);
            self.lines(part, (height, 1), (columns, height));
        });
        share_rows(pixels, width * 4, threads, |first, part| {
            turn(&turned, (height, first), part, width);
        });
    }

    // blurs a number of lines, given the length of each and the step between its pixels, and
    // how many there are and the step from one to the next
    fn lines(
        &self,
        pixels: &mut [u8],
        (length, along): (usize, usize),
        (count, across): (usize, usize),
    ) {
        let mut line = vec![[0_u8; LANES]; length];
        let mut trailing = [
            vec![[0_u32; LANES]; self.window - 1],
            vec![[0; LANES]; self.window - 1],
            vec![[0; LANES]; self.window - self.window % 2],
        ];
        for first in (0..count).step_by(LINES) {
            let taken = LINES.min(count - first);
            for (index, values) in line.iter_mut().enumerate() {
                for (nth, value) in values.as_chunks_mut::<4>().0[..taken]
                    .iter_mut()
                    .enumerate()
                {
                    let at = ((first + nth) * across + index * along) * 4;
                    value.copy_from_slice(&pixels[at..at + 4]);
                }
            }
            // much of a layer is the room around what it shows, which stays as it is
            if line.iter().all(|values| *values == [0; LANES]) {
                continue;
            }
            self.sweep(&mut line, &mut trailing);
            for (index, values) in line.iter().enumerate() {
                for (nth, value) in values.as_chunks::<4>().0[..taken].iter().enumerate() {
                    let at = ((first + nth) * across + index * along) * 4;
                    pixels[at..at + 4].copy_from_slice(value);
                }
            }
        }
    }

    // each output pixel trails its leading edge by the border, so the line is fed that far
    // past its end
    fn sweep(&self, line: &mut [[u8; LANES]], trailing: &mut [Vec<[u32; LANES]>; 3]) {
        let [first, second, third] = trailing;
        for buffer in [&mut *first, &mut *second, &mut *third] {
            buffer.fill([0; LANES]);
        }
        let mut cursors = [0_usize; 3];
        let mut sums = [[0_u32; LANES], [0; LANES], [self.half; LANES]];
        for step in 0..line.len() + self.border {
            let mut edge = [0_u32; LANES];
            if let Some(read) = line.get(step) {
                for lane in 0..LANES {
                    edge[lane] = u32::from(read[lane]);
                }
            }
            let [one, two, three] = &mut sums;
            for lane in 0..LANES {
                one[lane] += edge[lane];
                two[lane] += one[lane];
                three[lane] += two[lane];
            }
            // written behind the edge being read
            if step >= self.border {
                let blurred = &mut line[step - self.border];
                for lane in 0..LANES {
                    blurred[lane] = ((u64::from(three[lane]) * self.factor) >> 32) as u8;
                }
            }
            // each sum drops its trailing edge, which the next sum stored before dropping its own
            let drop = |sum: &mut [u32; LANES],
                        buffer: &mut [[u32; LANES]],
                        cursor: &mut usize,
                        stored: &[u32; LANES]| {
                let slot = &mut buffer[*cursor];
                for lane in 0..LANES {
                    sum[lane] -= slot[lane];
                }
                *slot = *stored;
                *cursor += 1;
                if *cursor == buffer.len() {
                    *cursor = 0;
                }
            };
            drop(three, third, &mut cursors[2], two);
            drop(two, second, &mut cursors[1], one);
            drop(one, first, &mut cursors[0], &edge);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layer_painted_alike_comes_out_as_if_filtered_again() {
        let size = (90, 70);
        let painted = |shade: usize| -> Vec<u8> {
            let pixel = |at: usize| (at * 7 % 251 + shade) as u8;
            (0..size.0 * size.1 * 4).map(pixel).collect()
        };
        let blurred = [Filter::Blur(3.0)];
        let gray = [Filter::Matrix(
            color_matrix("saturate", 0.3).expect("saturate is a colour filter"),
        )];
        let shadow = Filter::DropShadow {
            offset: (2.0, 3.0),
            blur: 2.0,
            color: Color::BLACK,
        };
        forget_filtered();
        // more than are kept, and enough of them unlike to stop it for a while
        for shade in [0, 0, 1, 0, 2, 3, 4, 5, 6, 7, 8, 9, 9, 0, 0] {
            for (filters, scale, mirrored) in [
                (&blurred[..], 1.0, false),
                (&blurred[..], 1.0, true),
                (&blurred[..], 1.5, false),
                (&[Filter::Blur(3.0), shadow][..], 1.0, false),
                (&gray[..], 1.0, false),
            ] {
                let (mut kept, mut fresh) = (painted(shade), painted(shade));
                let surface = |pixels| Surface {
                    pixels,
                    size,
                    scale,
                    mirrored,
                    corner: (0, 0),
                    coarse: false,
                };
                apply_to_layer(filters, surface(&mut kept));
                apply(filters, surface(&mut fresh));
                assert!(
                    kept == fresh,
                    "{filters:?} at {scale}, {mirrored}, shade {shade}"
                );
            }
        }
        forget_filtered();
    }

    #[test]
    fn a_blur_is_the_same_however_many_threads_share_it() {
        let size = (701_usize, 403_usize);
        assert!(size.0 * size.1 > 2 * WORTH_ONE);
        let pixels = (0..size.0 * size.1 * 4)
            .map(|index| (index * 7919 % 251) as u8)
            .collect::<Vec<_>>();
        for sigma in [1.4, 9.0, 60.0] {
            let pass = ThreeBox::new(sigma).expect("the blur should not be an identity");
            let (mut shared, mut alone) = (pixels.clone(), pixels.clone());
            pass.blur(&mut shared, size);
            pass.lines(&mut alone, (size.0, 1), (size.1, size.0));
            pass.lines(&mut alone, (size.1, size.0), (size.0, 1));
            assert!(shared == alone, "{sigma}");
        }
    }

    #[test]
    fn lines_blurred_side_by_side_match_each_alone() {
        let size = (13_usize, 21_usize);
        let pixels = (0..size.0 * size.1 * 4)
            .map(|index| (index * 7919 % 251) as u8)
            .collect::<Vec<_>>();
        for sigma in [0.8, 1.4, 2.5] {
            let pass = ThreeBox::new(sigma).expect("the blur should not be an identity");
            let mut rows = pixels.clone();
            pass.rows(&mut rows, size);
            for (row, line) in pixels.chunks(size.0 * 4).enumerate() {
                let mut alone = line.to_vec();
                pass.rows(&mut alone, (size.0, 1));
                assert_eq!(alone, rows[row * size.0 * 4..][..size.0 * 4], "row {row}");
            }
            let turn = |from: &[u8], (width, height): (usize, usize)| {
                (0..width * height)
                    .flat_map(|at| {
                        let index = (at % height * width + at / height) * 4;
                        from[index..index + 4].to_vec()
                    })
                    .collect::<Vec<_>>()
            };
            let mut columns = pixels.clone();
            pass.columns(&mut columns, size);
            let mut turned = turn(&pixels, size);
            pass.rows(&mut turned, (size.1, size.0));
            assert_eq!(turn(&columns, size), turned);
        }
    }

    fn line_alpha(line: &[u8], sigma: f32, mirrored: bool) -> Vec<u8> {
        let mut pixels = line
            .iter()
            .flat_map(|&alpha| [0, 0, 0, alpha])
            .collect::<Vec<_>>();
        if mirrored {
            blur(&mut pixels, (line.len(), 1), sigma, (true, (0, 0)));
        } else {
            ThreeBox::new(sigma)
                .expect("the blur should not be an identity")
                .rows(&mut pixels, (line.len(), 1));
        }
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| pixel[3])
            .collect()
    }

    #[test]
    fn blurs_match_skia_three_box_passes_at_small_and_large_sigmas() {
        let mut step = vec![0_u8; 20];
        step.extend([255; 60]);
        step.extend([0; 20]);
        // edge's pixels at the left side of a 60px opaque box under blur(4px) and blur(1.5px)
        let wide = line_alpha(&step, 4.0, false);
        assert_eq!(
            wide[8..32],
            [
                0, 0, 2, 4, 9, 15, 25, 37, 53, 72, 93, 116, 139, 162, 183, 202, 218, 230, 240, 246,
                251, 253, 255, 255
            ]
        );
        let narrow = line_alpha(&step, 1.5, false);
        assert_eq!(
            narrow[14..26],
            [0, 0, 0, 9, 38, 94, 161, 217, 246, 255, 255, 255]
        );
        assert_eq!(wide[50], 255, "the middle of the box stays opaque");
        assert!(
            ThreeBox::new(0.2).is_none(),
            "a one pixel window is no blur"
        );
    }

    #[test]
    fn a_small_blur_of_a_mask_is_a_gaussian() {
        let blurred = |sigma: f32| {
            let mut mask = [0; 25];
            mask[12] = 255;
            blur_mask(&mut mask, (5, 5), sigma);
            mask
        };
        assert_eq!(blurred(0.1)[12], 255, "too little to see");
        #[rustfmt::skip]
        assert_eq!(blurred(0.5), [
            0,  0,   0,  0, 0,
            0,  3,  20,  3, 0,
            0, 20, 164, 20, 0,
            0,  3,  20,  3, 0,
            0,  0,   0,  0, 0,
        ]);
    }

    #[test]
    fn a_mask_blurs_as_the_alpha_of_a_picture_does() {
        let (width, height) = (52, 36);
        let inside =
            |at: usize| (14..31).contains(&(at % width)) && (11..25).contains(&(at / width));
        let mask = (0..width * height).map(|at| if inside(at) { 255 - (at % 90) as u8 } else { 0 });
        for sigma in [2.0, 2.7, 3.9] {
            let mut blurred: Vec<u8> = mask.clone().collect();
            let mut pixels: Vec<u8> = mask.clone().flat_map(|alpha| [0, 0, 0, alpha]).collect();
            blur_mask(&mut blurred, (width, height), sigma);
            blur(&mut pixels, (width, height), sigma, (false, (0, 0)));
            assert!(
                pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|pixel| pixel[3])
                    .eq(blurred)
            );
        }
    }

    #[test]
    fn backdrops_blur_as_if_mirrored_past_their_edges() {
        // 10px black and white stripes, the backdrop starting at a black one, as edge blurs
        // them under backdrop-filter: blur(6px)
        let stripes = (0..120)
            .map(|x| if x % 20 < 10 { 0 } else { 255 })
            .collect::<Vec<_>>();
        let blurred = line_alpha(&stripes, 6.0, true);
        assert_eq!(
            blurred[..20],
            [
                17, 20, 25, 32, 42, 55, 68, 83, 98, 112, 125, 137, 147, 154, 158, 158, 155, 149,
                141, 132
            ]
        );
        assert_eq!(
            blurred[104..],
            [
                97, 97, 101, 108, 118, 130, 143, 157, 172, 187, 200, 213, 223, 230, 235, 238
            ]
        );
    }

    #[test]
    fn minified_lists_parse_function_by_function() {
        let filters = parse("blur(18px)brightness(.5)").expect("the list should parse");
        assert_eq!(filters.len(), 2);
        assert_eq!(filters[0], Filter::Blur(Length::px(18.0)));
        assert_eq!(
            filters[1],
            Filter::Matrix(color_matrix("brightness", 0.5).unwrap())
        );
        let Some(
            [
                Filter::DropShadow {
                    offset,
                    blur,
                    color,
                },
            ],
        ) = parse("drop-shadow(0 2px 8px #000000b3)")
            .as_deref()
            .map(|list| [list[0]])
        else {
            panic!("drop-shadow should parse");
        };
        assert_eq!(offset, (Length::px(0.0), Length::px(2.0)));
        assert_eq!(blur, Length::px(8.0));
        assert_eq!(color, Color::rgba(0, 0, 0, 0xb3));
        assert!(parse("brightness(-1)").is_none());
        assert!(parse("blur(2px) url(#glow)").is_none());
        assert!(parse("drop-shadow(1px)").is_none());
        assert_eq!(
            parse("grayscale()"),
            Some(vec![Filter::Matrix(
                color_matrix("grayscale", 1.0).unwrap()
            )])
        );
    }

    #[test]
    fn adjacent_color_functions_round_once() {
        // brightness(.5) twice in one run keeps the half of a half that a rounded step loses
        let mut pixels = [101, 0, 0, 255];
        let half = color_matrix("brightness", 0.5).unwrap();
        apply_matrices(&mut pixels, &[&half, &half]);
        assert_eq!(pixels, [25, 0, 0, 255]);
        let mut translucent = [100, 50, 0, 128];
        apply_matrices(&mut translucent, &[&color_matrix("invert", 1.0).unwrap()]);
        assert_eq!(translucent, [28, 78, 128, 128]);
    }
}
