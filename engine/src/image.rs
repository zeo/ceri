use crate::css::Color;
use crate::dom::Document;
use crate::hashing::HashMap;
use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

const MAX_IMAGE_DIMENSION: u32 = 2048;
const MAX_IMAGE_PIXELS: usize = 4_000_000;
// decoded raster images are larger than rasterized SVG, but still bounded before allocation
const MAX_RASTER_DIMENSION: u32 = 16_384;
pub(crate) const MAX_RASTER_PIXELS: usize = 40_000_000;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Image {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixels: Vec<Color>,
    // whether the channels are multiplied by alpha already, as a canvas has them
    pub(crate) premultiplied: bool,
    pub(crate) levels: Levels,
    // what an svg is drawn from at any size but its own
    pub(crate) vector: Option<Arc<Vector>>,
}

// the size a picture has by itself, when it has one, and its width over its height
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Natural {
    pub(crate) size: Option<(f32, f32)>,
    pub(crate) ratio: Option<f32>,
    // there is no picture and none is on its way
    pub(crate) failed: bool,
}

impl Natural {
    pub(crate) const FAILED: Self = Self {
        size: Some((0.0, 0.0)),
        ratio: None,
        failed: true,
    };

    pub(crate) fn of((width, height): (u32, u32)) -> Self {
        let size = (width as f32, height as f32);
        Self {
            size: Some(size),
            ratio: (width > 0 && height > 0).then_some(size.0 / size.1),
            failed: false,
        }
    }
}

// a decoded picture, the same as another only when both are the one decode
#[derive(Clone, Debug)]
pub(crate) struct Picture(pub(crate) Arc<Image>);

impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Vector {
    source: String,
    natural: Natural,
}

// an svg file read once for all the elements that draw parts of it again
pub(crate) struct Drawing {
    pub(crate) document: Box<Document>,
    pub(crate) root: crate::dom::NodeId,
    pub(crate) stylesheet: Box<crate::css::Stylesheet>,
}

thread_local! {
    static DRAWINGS: std::cell::RefCell<Vec<(std::sync::Weak<Vector>, Rc<Drawing>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

impl Vector {
    pub(crate) fn drawing(self: &Arc<Self>) -> Option<Rc<Drawing>> {
        let kept = DRAWINGS.with_borrow(|drawings| {
            drawings
                .iter()
                .find(|(of, _)| std::ptr::eq(of.as_ptr(), Arc::as_ptr(self)))
                .map(|(_, drawing)| drawing.clone())
        });
        kept.or_else(|| {
            let (document, root) = svg_document(&self.source).ok()?;
            let stylesheet = svg_stylesheet(&document, root).ok()?;
            let drawing = Rc::new(Drawing {
                document,
                root,
                stylesheet,
            });
            DRAWINGS.with_borrow_mut(|drawings| {
                drawings.retain(|(of, _)| of.strong_count() > 0);
                drawings.push((Arc::downgrade(self), drawing.clone()));
            });
            Some(drawing)
        })
    }

    // what the svg draws in a viewport of this size, and nothing outside it
    pub(crate) fn scene(&self, (width, height): (f32, f32)) -> Option<crate::svg::Scene> {
        let (document, root) = svg_document(&self.source).ok()?;
        let stylesheet = svg_stylesheet(&document, root).ok()?;
        let mut scene = build_svg_scene(&document, &stylesheet, root, (width, height)).ok()?;
        scene.spill = None;
        Some(scene)
    }
}

// what is worked out of a picture when a draw first needs it: the next smaller mip, which a
// half-size thumbnail does, and whether all of it is opaque. a picture is no longer written once
// it is shared, so neither goes stale
#[derive(Default)]
pub(crate) struct Levels {
    next: std::sync::OnceLock<Option<Box<Image>>>,
    opaque: std::sync::OnceLock<bool>,
}

impl Clone for Levels {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl PartialEq for Levels {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl fmt::Debug for Levels {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Levels")
    }
}

// what four pixels are together
#[inline(always)]
fn mean(above: [[u8; 4]; 2], below: [[u8; 4]; 2]) -> Color {
    // every other channel has room for the sum of four
    const EVERY_OTHER: u32 = 0x00FF_00FF;
    let (mut even, mut odd) = (0x0002_0002_u32, 0x0002_0002_u32);
    for pixel in [above[0], above[1], below[0], below[1]] {
        let pixel = u32::from_le_bytes(pixel);
        even += pixel & EVERY_OTHER;
        odd += (pixel >> 8) & EVERY_OTHER;
    }
    let all = ((even >> 2) & EVERY_OTHER) | (((odd >> 2) & EVERY_OTHER) << 8);
    let [red, green, blue, alpha] = all.to_le_bytes();
    Color {
        red,
        green,
        blue,
        alpha,
    }
}

impl Image {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![Color::transparent(); width as usize * height as usize],
            premultiplied: false,
            levels: Levels::default(),
            vector: None,
        }
    }

    #[cfg(feature = "media")]
    pub(crate) fn from_pixels(width: u32, height: u32, pixels: Vec<Color>) -> Self {
        Self {
            width,
            height,
            pixels,
            premultiplied: false,
            levels: Levels::default(),
            vector: None,
        }
    }

    // level 0 is the picture itself, and each one after it half the one before, every pixel
    // the mean of a two by two block in premultiplied alpha, as skia builds its mipmaps
    pub(crate) fn level(&self, index: usize) -> &Image {
        let mut current = self;
        for _ in 0..index {
            let Some(next) = current
                .levels
                .next
                .get_or_init(|| current.halved().map(Box::new))
            else {
                break;
            };
            current = next;
        }
        current
    }

    // whether no part of its pixels lets through what is beneath
    pub(crate) fn is_opaque(&self) -> bool {
        let opaque = || self.pixels.iter().all(|pixel| pixel.alpha == 255);
        *self.levels.opaque.get_or_init(opaque)
    }

    // its pixels as they are laid over others, where they are what they would be premultiplied
    pub(crate) fn texels(&self) -> Option<&[[u8; 4]]> {
        (self.premultiplied || self.is_opaque()).then(|| {
            // a color is four bytes in this order, as its repr says
            unsafe { std::slice::from_raw_parts(self.pixels.as_ptr().cast(), self.pixels.len()) }
        })
    }

    fn halved(&self) -> Option<Image> {
        if self.width <= 1 && self.height <= 1 {
            return None;
        }
        let (width, height) = ((self.width / 2).max(1), (self.height / 2).max(1));
        let mut pixels = Vec::with_capacity(width as usize * height as usize);
        if let Some(texels) = self.texels().filter(|_| self.width > 1) {
            let wide = self.width as usize;
            let line = |at: u32| &texels[at.min(self.height - 1) as usize * wide..][..wide];
            for row in 0..height {
                let above = line(row * 2).as_chunks::<2>().0.iter();
                let below = line(row * 2 + 1).as_chunks::<2>().0;
                pixels.extend(above.zip(below).map(|(above, below)| mean(*above, *below)));
            }
            return Some(Image {
                width,
                height,
                pixels,
                premultiplied: self.premultiplied,
                levels: Levels::default(),
                vector: None,
            });
        }
        for row in 0..height {
            for column in 0..width {
                let x = column * 2;
                let y = row * 2;
                let x1 = (x + 1).min(self.width - 1);
                let y1 = (y + 1).min(self.height - 1);
                let texels = [
                    self.pixel(x, y),
                    self.pixel(x1, y),
                    self.pixel(x, y1),
                    self.pixel(x1, y1),
                ];
                // with four opaque texels the alpha weighting cancels out exactly
                if self.premultiplied || texels.iter().all(|texel| texel.alpha == 255) {
                    let [a, b, c, d] =
                        texels.map(|texel| [texel.red, texel.green, texel.blue, texel.alpha]);
                    pixels.push(mean([a, b], [c, d]));
                    continue;
                }
                let mut sum = [0_u32; 4];
                for texel in texels {
                    let alpha = u32::from(texel.alpha);
                    sum[0] += u32::from(texel.red) * alpha;
                    sum[1] += u32::from(texel.green) * alpha;
                    sum[2] += u32::from(texel.blue) * alpha;
                    sum[3] += alpha;
                }
                pixels.push(if sum[3] == 0 {
                    Color::transparent()
                } else {
                    let channel = |total: u32| ((total + sum[3] / 2) / sum[3]) as u8;
                    Color {
                        red: channel(sum[0]),
                        green: channel(sum[1]),
                        blue: channel(sum[2]),
                        alpha: ((sum[3] + 2) / 4) as u8,
                    }
                });
            }
        }
        Some(Image {
            width,
            height,
            pixels,
            premultiplied: self.premultiplied,
            levels: Levels::default(),
            vector: None,
        })
    }

    // what the picture tells layout when it is drawn at this many pixels to a css pixel
    pub(crate) fn natural(&self, density: f32) -> Natural {
        let mut natural = match &self.vector {
            Some(vector) => vector.natural,
            None => Natural::of((self.width, self.height)),
        };
        natural.size = natural
            .size
            .map(|(width, height)| (width / density, height / density));
        natural
    }

    pub(crate) fn pixel(&self, x: u32, y: u32) -> Color {
        self.pixels[(y * self.width + x) as usize]
    }

    pub(crate) fn blend_pixel(&mut self, x: i32, y: i32, color: Color) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        if color.alpha == 0 {
            return;
        }
        let index = (y as u32 * self.width + x as u32) as usize;
        let destination = self.pixels[index];
        let source_alpha = color.alpha as u32;
        let destination_alpha = destination.alpha as u32;
        let output_alpha = source_alpha + destination_alpha * (255 - source_alpha) / 255;
        if output_alpha == 0 {
            self.pixels[index] = Color::transparent();
            return;
        }
        let source_weight = source_alpha * 255 / output_alpha;
        let destination_weight = 255 - source_weight;
        self.pixels[index] = Color {
            red: ((color.red as u32 * source_weight + destination.red as u32 * destination_weight)
                / 255) as u8,
            green: ((color.green as u32 * source_weight
                + destination.green as u32 * destination_weight)
                / 255) as u8,
            blue: ((color.blue as u32 * source_weight
                + destination.blue as u32 * destination_weight)
                / 255) as u8,
            alpha: output_alpha.min(255) as u8,
        };
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ImageError(String);

impl ImageError {
    pub(crate) fn new(detail: impl Into<String>) -> Self {
        Self(detail.into())
    }
}

// rejects raster dimensions before a decoder allocates for them
pub(crate) fn check_dimensions(width: u32, height: u32) -> Result<(), ImageError> {
    if width == 0 || height == 0 {
        return Err(ImageError::new("image has no pixels"));
    }
    if width > MAX_RASTER_DIMENSION
        || height > MAX_RASTER_DIMENSION
        || (width as usize) * (height as usize) > MAX_RASTER_PIXELS
    {
        return Err(ImageError::new(format!(
            "image of {width}x{height} exceeds the decode limit"
        )));
    }
    Ok(())
}

impl fmt::Display for ImageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ImageError {}

// what a request for a picture asks for, in an Accept header
pub(crate) const ACCEPTED: &str =
    "image/avif,image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8";

// decodes any supported image by its leading bytes, falling back to the declared type for SVG
pub(crate) fn decode_image(bytes: &[u8], mime_type: &str) -> Result<Image, ImageError> {
    // a file broken in a way no decoder foresaw costs its picture, not the page
    std::panic::catch_unwind(|| decode_known_image(bytes, mime_type))
        .unwrap_or_else(|_| Err(ImageError::new("the decoder stopped at a broken file")))
}

fn decode_known_image(bytes: &[u8], mime_type: &str) -> Result<Image, ImageError> {
    if crate::png::is_png(bytes) {
        return crate::png::decode_png(bytes);
    }
    if crate::jpeg::is_jpeg(bytes) {
        return crate::jpeg::decode_jpeg(bytes);
    }
    if crate::gif::is_gif(bytes) {
        return crate::gif::decode_gif(bytes);
    }
    if crate::webp::is_webp(bytes) {
        return crate::webp::decode_webp(bytes);
    }
    if crate::avif::is_avif(bytes) {
        return crate::avif::decode_avif(bytes);
    }
    let declared_svg = mime_type
        .split(';')
        .next()
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("image/svg+xml"));
    let text = std::str::from_utf8(bytes).ok();
    if declared_svg
        || text.is_some_and(|text| text.trim_start().starts_with('<') && text.contains("<svg"))
    {
        return parse_svg(text.ok_or_else(|| ImageError::new("SVG is not UTF-8"))?);
    }
    Err(ImageError::new("unsupported image format"))
}

// whether it is made of pixels, unlike a drawing
pub(crate) fn is_photo(bytes: &[u8]) -> bool {
    crate::png::is_png(bytes)
        || crate::jpeg::is_jpeg(bytes)
        || crate::gif::is_gif(bytes)
        || crate::webp::is_webp(bytes)
        || crate::avif::is_avif(bytes)
}

// the MIME type and bytes of a data: URL, with base64 or percent-encoded payloads
pub(crate) fn decode_data_url(url: &str) -> Option<(String, Vec<u8>)> {
    let rest = url
        .get(..5)?
        .eq_ignore_ascii_case("data:")
        .then(|| &url[5..])?;
    let (header, payload) = rest.split_once(',')?;
    let base64 = header.to_ascii_lowercase().ends_with(";base64");
    let mime_type = header
        .split(';')
        .next()
        .filter(|mime| !mime.is_empty())
        .unwrap_or("text/plain")
        .to_ascii_lowercase();
    let bytes = if base64 {
        decode_base64(payload)?
    } else {
        percent_decode(payload)
    };
    Some((mime_type, bytes))
}

pub fn decode_base64(payload: &str) -> Option<Vec<u8>> {
    let mut output = Vec::with_capacity(payload.len() * 3 / 4);
    let (mut buffer, mut bits) = (0_u32, 0_u32);
    for byte in payload.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\t' | b'\n' | b'\r' => continue,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(output)
}

fn percent_decode(payload: &str) -> Vec<u8> {
    let bytes = payload.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let decoded = (bytes[index] == b'%')
            .then(|| payload.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match decoded {
            Some(byte) => {
                output.push(byte);
                index += 3;
            }
            None => {
                output.push(bytes[index]);
                index += 1;
            }
        }
    }
    output
}

// a copyable handle for an image URL written in a stylesheet, so computed styles stay Copy
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ImageSource(u32);

const MAX_IMAGE_SOURCES: usize = 4096;

#[derive(Default)]
struct ImageSourceTable {
    urls: Vec<Rc<str>>,
    ids: HashMap<Rc<str>, ImageSource>,
}

thread_local! {
    static IMAGE_SOURCES: RefCell<ImageSourceTable> = RefCell::default();
}

pub(crate) fn intern_image_source(url: &str) -> Option<ImageSource> {
    IMAGE_SOURCES.with(|table| {
        let mut table = table.borrow_mut();
        if let Some(source) = table.ids.get(url) {
            return Some(*source);
        }
        if table.urls.len() >= MAX_IMAGE_SOURCES {
            return None;
        }
        let url: Rc<str> = url.into();
        let source = ImageSource(table.urls.len() as u32);
        table.urls.push(url.clone());
        table.ids.insert(url, source);
        Some(source)
    })
}

pub(crate) fn image_source_url(source: ImageSource) -> Option<Rc<str>> {
    IMAGE_SOURCES.with(|table| table.borrow().urls.get(source.0 as usize).cloned())
}

// the icon as a png file's bytes, for system surfaces that load icons from disk
// an encoded picture as its size and straight RGBA pixels, row after row
pub fn decode_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let image = decode_image(bytes, "").ok()?;
    let rgba = image
        .pixels
        .iter()
        .flat_map(|color| [color.red, color.green, color.blue, color.alpha])
        .collect();
    Some((image.width, image.height, rgba))
}

pub fn icon_png(bytes: &[u8], size: u32) -> Option<Vec<u8>> {
    let (rgba, size) = rasterize_icon(bytes, size)?;
    Some(crate::png::encode_png(size, size, 4, &rgba))
}

// a square RGBA buffer for window and taskbar icons, scaled from an app owned image;
// each icon pixel averages the source pixels it covers, so large images shrink cleanly
pub fn rasterize_icon(bytes: &[u8], size: u32) -> Option<(Vec<u8>, u32)> {
    let size = size.clamp(16, 512);
    let image = decode_image(bytes, "").ok()?;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for row in 0..size {
        let top = row * image.height / size;
        let bottom = ((row + 1) * image.height / size)
            .max(top + 1)
            .min(image.height);
        for column in 0..size {
            let left = column * image.width / size;
            let right = ((column + 1) * image.width / size)
                .max(left + 1)
                .min(image.width);
            let mut sum = [0_u64; 4];
            for y in top..bottom {
                for x in left..right {
                    let color = image.pixel(x, y);
                    let alpha = u64::from(color.alpha);
                    sum[0] += u64::from(color.red) * alpha;
                    sum[1] += u64::from(color.green) * alpha;
                    sum[2] += u64::from(color.blue) * alpha;
                    sum[3] += alpha;
                }
            }
            let count = u64::from((bottom - top) * (right - left));
            let channel = |value: u64| value.checked_div(sum[3]).unwrap_or(0) as u8;
            rgba.extend_from_slice(&[
                channel(sum[0]),
                channel(sum[1]),
                channel(sum[2]),
                (sum[3] / count) as u8,
            ]);
        }
    }
    Some((rgba, size))
}

// the parsed svg and its root, which stretches with its viewport when it gives a size but no
// viewBox
#[cfg_attr(debug_assertions, inline(never))]
fn svg_document(source: &str) -> Result<(Box<Document>, crate::dom::NodeId), ImageError> {
    let mut document =
        Box::new(Document::parse_markup(source).map_err(|error| ImageError(error.to_string()))?);
    let root_node = document
        .element_children(document.root())
        .find(|&node| {
            document
                .element(node)
                .is_some_and(|element| element.name == "svg")
        })
        .ok_or_else(|| ImageError("SVG has no root element".to_string()))?;
    let root = document
        .element(root_node)
        .expect("the svg root is an element");
    // a viewBox that does not parse counts as none
    if crate::svg::view_box(root).is_none()
        && let (Some(width), Some(height)) = (
            root_length(root, "width", 16.0),
            root_length(root, "height", 16.0),
        )
    {
        document.set_attribute(root_node, "viewBox", format!("0 0 {width} {height}"));
        document.set_attribute(root_node, "preserveAspectRatio", "none".to_string());
    }
    Ok((document, root_node))
}

// a side the svg root gives itself, which a percentage leaves to its user
fn root_length(root: &crate::dom::Element, name: &str, font_size: f32) -> Option<f32> {
    let value = root.attr(name)?.trim();
    if let Ok(number) = value.parse::<f32>() {
        return Some(number).filter(|number| number.is_finite());
    }
    let length = crate::css::parse_length(value)?;
    (!length.has_percent())
        .then(|| length.resolve(0.0, font_size))
        .flatten()
        .filter(|length| length.is_finite())
}

// what the attributes of an svg root give it for a size and a ratio
pub(crate) fn svg_natural(root: &crate::dom::Element, font_size: f32) -> Natural {
    let side = |name| root_length(root, name, font_size).filter(|&side| side >= 0.0);
    let sides = (side("width"), side("height"));
    let ratio = match sides {
        (Some(width), Some(height)) if width > 0.0 && height > 0.0 => Some(width / height),
        _ => crate::svg::view_box(root)
            .map(|(_, _, width, height)| width / height)
            .filter(|ratio| ratio.is_finite() && *ratio > 0.0),
    };
    // a side the root leaves out follows the other through the ratio
    let size = match (sides, ratio) {
        ((Some(width), Some(height)), _) => Some((width, height)),
        ((Some(width), None), Some(ratio)) => Some((width, width / ratio)),
        ((None, Some(height)), Some(ratio)) => Some((height * ratio, height)),
        ((None, None), _) => None,
        ((width, height), None) => Some((width.unwrap_or(300.0), height.unwrap_or(150.0))),
    };
    Natural {
        size,
        ratio,
        failed: false,
    }
}

// the natural size of an svg, and the pixels its picture is kept at
fn svg_size(root: &crate::dom::Element) -> Result<(Natural, u32, u32), ImageError> {
    let view_box = crate::svg::view_box(root);
    if view_box.is_some_and(|(_, _, width, height)| !width.is_finite() || !height.is_finite()) {
        return Err(ImageError("SVG view box must be finite".to_string()));
    }
    // a file of parts to draw elsewhere often shows nothing itself
    let Natural { size, ratio, .. } = svg_natural(root, 16.0);
    let empty = |(width, height): (f32, f32)| width <= 0.0 || height <= 0.0;
    if size.is_some_and(empty) || view_box.is_some_and(|area| empty((area.2, area.3))) {
        return Ok((Natural::of((0, 0)), 1, 1));
    }
    // without a size, the picture is the largest of its ratio in the default 300 by 150
    let (mut width, mut height) = size.unwrap_or(match ratio {
        Some(ratio) if ratio > 2.0 => (300.0, 300.0 / ratio),
        Some(ratio) => (150.0 * ratio, 150.0),
        None => (300.0, 150.0),
    });
    if view_box.is_some()
        && width.is_finite()
        && height.is_finite()
        && width > 0.0
        && height > 0.0
        && width <= MAX_RASTER_DIMENSION as f32
        && height <= MAX_RASTER_DIMENSION as f32
    {
        // scale oversized nominal svg sizes proportionally when viewbox defines coordinate mapping
        let area = f64::from(width) * f64::from(height);
        let scale = (f64::from(MAX_IMAGE_DIMENSION) / f64::from(width))
            .min(f64::from(MAX_IMAGE_DIMENSION) / f64::from(height))
            .min((MAX_IMAGE_PIXELS as f64 / area).sqrt())
            .min(1.0);
        if scale < 1.0 {
            width = (f64::from(width) * scale).floor().max(1.0) as f32;
            height = (f64::from(height) * scale).floor().max(1.0) as f32;
        }
    }
    let natural = Natural {
        size,
        ratio: size.map(|(width, height)| width / height).or(ratio),
        failed: false,
    };
    let width = parse_dimension(width, "width")?;
    let height = parse_dimension(height, "height")?;
    if (width as usize).saturating_mul(height as usize) > MAX_IMAGE_PIXELS {
        return Err(ImageError("SVG image is too large".to_string()));
    }
    Ok((natural, width, height))
}

// the rules of the style elements an svg holds, which an xml file may wrap in cdata
#[cfg_attr(debug_assertions, inline(never))]
fn svg_stylesheet(
    document: &Document,
    root: crate::dom::NodeId,
) -> Result<Box<crate::css::Stylesheet>, ImageError> {
    let mut source = String::new();
    for node in document.descendants(root) {
        if document
            .element(node)
            .is_some_and(|element| element.name == "style")
        {
            let rules = document.text_content(node);
            source.push_str(&rules.replace("<![CDATA[", "").replace("]]>", ""));
            source.push('\n');
        }
    }
    crate::css::Stylesheet::parse(&source)
        .map(Box::new)
        .map_err(ImageError)
}

#[cfg_attr(debug_assertions, inline(never))]
fn build_svg_scene(
    document: &Document,
    stylesheet: &crate::css::Stylesheet,
    root_node: crate::dom::NodeId,
    (width, height): (f32, f32),
) -> Result<crate::svg::Scene, ImageError> {
    let state = crate::css::StyleState {
        viewport_width: width,
        viewport_height: height,
        ..Default::default()
    };
    let (style, font_size) = stylesheet
        .computed_style(document, root_node, &state)
        .ok_or_else(|| ImageError("SVG has no root element".to_string()))?;
    let style_of = |node, parent: &crate::css::Style, parent_font_size| {
        stylesheet.child_style(document, node, parent, parent_font_size, &state)
    };
    Ok(crate::svg::build(
        document,
        root_node,
        (&style, font_size),
        (0.0, 0.0, width, height),
        &style_of,
    ))
}

pub(crate) fn parse_svg(source: &str) -> Result<Image, ImageError> {
    let (document, root_node) = svg_document(source)?;
    let root = document
        .element(root_node)
        .expect("the svg root is an element");
    let (natural, width, height) = svg_size(root)?;
    let mut image = Image::new(width, height);
    let stylesheet = svg_stylesheet(&document, root_node)?;
    let size = (width as f32, height as f32);
    let scene = build_svg_scene(&document, &stylesheet, root_node, size)?;
    crate::svg::rasterize(&scene, &mut image, crate::svg::IDENTITY);
    image.vector = Some(Arc::new(Vector {
        source: source.to_string(),
        natural,
    }));
    Ok(image)
}

fn parse_dimension(value: f32, name: &str) -> Result<u32, ImageError> {
    if !value.is_finite() || value <= 0.0 || value > MAX_IMAGE_DIMENSION as f32 {
        return Err(ImageError(format!(
            "SVG {name} must be between 1 and {MAX_IMAGE_DIMENSION}"
        )));
    }
    Ok(value.round().max(1.0) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mip_chain_only_builds_requested_levels_and_clamps_at_one_pixel() {
        let image = Image::new(31, 33);
        let half = image.level(1);
        assert_eq!((half.width, half.height), (15, 16));
        assert!(half.levels.next.get().is_none());
        let quarter = image.level(2);
        assert!(std::ptr::eq(half.level(1), quarter));
        assert_eq!((quarter.width, quarter.height), (7, 8));
        assert!(quarter.levels.next.get().is_none());
        let one = image.level(5);
        assert_eq!((one.width, one.height), (1, 1));
        assert!(std::ptr::eq(image.level(usize::MAX), one));
    }

    #[test]
    fn mip_filter_keeps_alpha_weighting_and_single_axis_edges() {
        let mut transparent = Image::new(2, 2);
        transparent.pixels.fill(Color::rgba(255, 7, 91, 0));
        assert_eq!(transparent.level(1).pixel(0, 0), Color::transparent());
        for (width, height) in [(1, 7), (9, 1), (17, 15)] {
            let mut image = Image::new(width, height);
            for (i, texel) in image.pixels.iter_mut().enumerate() {
                *texel = Color::rgba(
                    (17 * i) as u8,
                    (253 * i) as u8,
                    (127 * i) as u8,
                    match i % 17 {
                        9 => 0,
                        13 => 11,
                        _ => 255,
                    },
                );
            }
            let mip = image.level(1);
            for row in 0..mip.height {
                for col in 0..mip.width {
                    let mut sum = [0_u32; 4];
                    for y in 0..2 {
                        for x in 0..2 {
                            let c = image
                                .pixel((col * 2 + x).min(width - 1), (row * 2 + y).min(height - 1));
                            let a = u32::from(c.alpha);
                            for (i, v) in [c.red, c.green, c.blue].into_iter().enumerate() {
                                sum[i] += u32::from(v) * a;
                            }
                            sum[3] += a;
                        }
                    }
                    let channel = |i: usize| ((sum[i] + sum[3] / 2) / sum[3].max(1)) as u8;
                    let expected =
                        Color::rgba(channel(0), channel(1), channel(2), ((sum[3] + 2) / 4) as u8);
                    assert_eq!(mip.pixel(col, row), expected);
                }
            }
        }
    }

    #[test]
    fn data_urls_decode_base64_and_percent_encoded_payloads() {
        let (mime, bytes) = decode_data_url("data:text/plain;base64,aGVs\nbG8=").expect("base64");
        assert_eq!(
            (mime.as_str(), bytes.as_slice()),
            ("text/plain", b"hello".as_slice())
        );
        let (mime, bytes) =
            decode_data_url("DATA:image/svg+xml,%3Csvg%20width='2'%20height='2'/%3E")
                .expect("text");
        assert_eq!(mime, "image/svg+xml");
        assert_eq!(bytes, b"<svg width='2' height='2'/>");
        assert!(decode_data_url("data:;base64,!!").is_none());
        assert!(decode_data_url("https://app.ceri.invalid/").is_none());
    }

    #[test]
    fn decoding_sniffs_the_format_and_names_broken_ones() {
        // a WebP header with no image in it
        let webp = b"RIFF\x04\x00\x00\x00WEBP";
        assert!(
            decode_image(webp, "image/webp")
                .unwrap_err()
                .to_string()
                .contains("webp")
        );
        let svg = decode_image(
            b"<svg width='3' height='2'><rect width='3' height='2'/></svg>",
            "",
        )
        .expect("SVG is recognized without a declared type");
        assert_eq!((svg.width, svg.height), (3, 2));
    }

    #[test]
    fn icons_shrink_any_supported_image_by_area_averaging() {
        let png = std::fs::read(format!(
            "{}/tests/fixtures/rgb8.png",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("fixture");
        let (rgba, size) = rasterize_icon(&png, 16).expect("PNG icon");
        assert_eq!((rgba.len(), size), (16 * 16 * 4, 16));
        assert!(rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255));
    }

    #[test]
    fn an_svg_side_left_out_follows_the_view_box_ratio() {
        let size = |source: &str| {
            let image = parse_svg(source).expect("svg should parse");
            let natural = image.natural(1.0);
            (image.width, image.height, natural.size, natural.ratio)
        };
        // an svg with only a ratio fills the default 300 by 150 and has no size of its own
        assert_eq!(
            size(r#"<svg viewBox="0 0 80 70"></svg>"#),
            (171, 150, None, Some(80.0 / 70.0))
        );
        assert_eq!(
            size(r#"<svg width="100%" height="100%" viewBox="0 0 40 10"></svg>"#),
            (300, 75, None, Some(4.0))
        );
        assert_eq!(size("<svg></svg>"), (300, 150, None, None));
        let sized = |width: u32, height: u32| {
            let natural = Natural::of((width, height));
            (width, height, natural.size, natural.ratio)
        };
        assert_eq!(
            size(r#"<svg width="24" viewBox="0 0 48 24"></svg>"#),
            sized(24, 12)
        );
        assert_eq!(
            size(r#"<svg height="30" viewBox="0 0 48 24"></svg>"#),
            sized(60, 30)
        );
        assert_eq!(
            size(r#"<svg width="10" height="30" viewBox="0 0 48 24"></svg>"#),
            sized(10, 30)
        );
        assert_eq!(
            size(r#"<svg width="1in" height="2em" viewBox="0 0 48 24"></svg>"#),
            sized(96, 32)
        );
    }

    #[test]
    fn an_svg_whose_view_box_does_not_parse_stretches_over_its_picture() {
        let image = parse_svg(
            r##"<svg width="40px" height="20px" viewBox="0 0 40px 20"><rect width="40" height="20" fill="#f00"/></svg>"##,
        )
        .expect("svg should parse");
        let whole = parse_svg(
            r##"<svg width="40px" height="20px" viewBox="0 0 40 20" preserveAspectRatio="none"><rect width="40" height="20" fill="#f00"/></svg>"##,
        )
        .expect("svg should parse");
        let halved = |image: &Image| image.vector.as_ref()?.scene((20.0, 10.0));
        assert!(halved(&image).is_some());
        assert_eq!(halved(&image), halved(&whole));
    }

    #[test]
    fn an_svg_image_takes_the_rules_of_its_own_style_elements() {
        let image = parse_svg(
            r##"<svg width="20" height="10"><defs><style><![CDATA[.a{fill:#f00}]]></style></defs>
                <style>#b { fill: #00f }</style><rect class="a" width="10" height="10"/><rect id="b" x="10" width="10" height="10"/></svg>"##,
        )
        .expect("svg should parse");
        assert_eq!(image.pixel(5, 5), Color::opaque(255, 0, 0));
        assert_eq!(image.pixel(15, 5), Color::opaque(0, 0, 255));
    }

    #[test]
    fn parses_svg_shapes_into_pixels() {
        let image = parse_svg(
            r##"<svg width="20" height="12" viewbox="0 0 20 12">
                <rect x="1" y="2" width="8" height="5" fill="#ff0000"/>
                <circle cx="15" cy="6" r="4" fill="#0000ff"/>
            </svg>"##,
        )
        .expect("svg should parse");
        assert_eq!((image.width, image.height), (20, 12));
        assert_eq!(image.pixel(2, 3), Color::opaque(255, 0, 0));
        assert_eq!(image.pixel(15, 6), Color::opaque(0, 0, 255));
        assert_eq!(image.pixel(0, 0).alpha, 0);
    }

    #[test]
    fn an_svg_root_fades_what_it_draws_and_fills_the_canvas() {
        let drawn = |root: &str| {
            let image = parse_svg(&format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="2" {root}><rect width="2" height="2"/></svg>"#
            ))
            .expect("the svg should parse");
            [image.pixel(0, 0), image.pixel(3, 0)]
        };
        let alphas = drawn(r#"opacity=".5""#).map(|pixel| pixel.alpha);
        assert!(alphas[0].abs_diff(128) <= 1 && alphas[1] == 0, "{alphas:?}");
        let [faded, filled] = drawn(r#"opacity=".5" style="background: #00f""#);
        assert!(
            faded.blue.abs_diff(128) <= 1 && faded.alpha == 255,
            "{faded:?}"
        );
        assert_eq!((filled.blue, filled.alpha), (255, 255));
    }

    #[test]
    fn strokes_svg_paths_with_round_caps_in_the_current_color() {
        let image = parse_svg(
            r##"<svg width="20" height="10" color="#ff0000">
                <path d="M5 5H15" fill="none" stroke="currentColor" stroke-width="4" stroke-linecap="round"/>
            </svg>"##,
        )
        .expect("svg should parse");
        assert_eq!(image.pixel(10, 4), Color::opaque(255, 0, 0));
        assert!(
            image.pixel(3, 5).alpha > 128,
            "the round cap reaches past the end"
        );
        assert_eq!(image.pixel(1, 5).alpha, 0);
        assert_eq!(image.pixel(10, 1).alpha, 0);
    }

    #[test]
    fn rejects_oversized_svg_dimensions() {
        let error = parse_svg(r#"<svg width="99999" height="99999"></svg>"#)
            .expect_err("oversized svg should fail");
        assert!(error.to_string().contains("width must be between"));
    }
}
