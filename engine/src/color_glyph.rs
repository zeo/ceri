// colour glyphs: COLR version 0 layers painted from a CPAL palette, and the PNG bitmaps of
// CBDT strikes, as emoji fonts carry them

use crate::css::Color;
use crate::font::{FontFace, rasterize};
use crate::image::{Image, MAX_RASTER_PIXELS, check_dimensions};

// a glyph drawn in its own colours, placed like a coverage bitmap
#[derive(Clone, Debug, PartialEq)]
pub struct ColorGlyph {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) pixels: Vec<Color>,
}

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*data.get(at)?, *data.get(at + 1)?]))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes([
        *data.get(at)?,
        *data.get(at + 1)?,
        *data.get(at + 2)?,
        *data.get(at + 3)?,
    ]))
}

// the glyph and palette entry of each COLR version 0 layer of a glyph, bottom first
fn colr_layers(face: &FontFace, glyph: u16) -> Option<Vec<(u16, u16)>> {
    let data = face.data();
    let colr = face.table(b"COLR")?;
    let base_count = usize::from(u16_at(data, colr + 2)?);
    let bases = colr + u32_at(data, colr + 4)? as usize;
    let layers = colr + u32_at(data, colr + 8)? as usize;
    let (mut low, mut high) = (0, base_count);
    while low < high {
        let middle = (low + high) / 2;
        let record = bases + middle * 6;
        let base = u16_at(data, record)?;
        match base.cmp(&glyph) {
            std::cmp::Ordering::Equal => {
                let first = usize::from(u16_at(data, record + 2)?);
                let count = usize::from(u16_at(data, record + 4)?);
                return (first..first + count)
                    .map(|layer| {
                        let at = layers + layer * 4;
                        Some((u16_at(data, at)?, u16_at(data, at + 2)?))
                    })
                    .collect();
            }
            std::cmp::Ordering::Less => low = middle + 1,
            std::cmp::Ordering::Greater => high = middle,
        }
    }
    None
}

// an entry of the first CPAL palette; 0xFFFF is the text's own colour
fn palette_color(face: &FontFace, index: u16, foreground: Color) -> Color {
    if index == 0xFFFF {
        return foreground;
    }
    let lookup = || -> Option<Color> {
        let data = face.data();
        let cpal = face.table(b"CPAL")?;
        let entries = u16_at(data, cpal + 2)?;
        if index >= entries {
            return None;
        }
        let records = cpal + u32_at(data, cpal + 8)? as usize;
        let first = usize::from(u16_at(data, cpal + 12)?);
        let at = records + (first + usize::from(index)) * 4;
        let bytes = data.get(at..at + 4)?;
        Some(Color::rgba(bytes[2], bytes[1], bytes[0], bytes[3]))
    };
    lookup().unwrap_or(foreground)
}

pub(crate) fn has_color(face: &FontFace) -> bool {
    [b"COLR", b"CBDT", b"sbix"]
        .into_iter()
        .any(|tag| face.table(tag).is_some())
}

// characters drawn as colour emoji without a variation selector asking for it: unicode's
// Emoji_Presentation, and all of the pictograph, emoticon, transport and supplemental symbol blocks
pub(crate) fn prefers_emoji(character: char) -> bool {
    matches!(
        u32::from(character),
        0x231A..=0x231B | 0x23E9..=0x23EC | 0x23F0 | 0x23F3 | 0x25FD..=0x25FE | 0x2614..=0x2615 | 0x2648..=0x2653 | 0x267F | 0x2693 | 0x26A1 | 0x26AA..=0x26AB | 0x26BD..=0x26BE | 0x26C4..=0x26C5 | 0x26CE | 0x26D4 | 0x26EA | 0x26F2..=0x26F3 | 0x26F5 | 0x26FA | 0x26FD | 0x2705 | 0x270A..=0x270B | 0x2728 | 0x274C | 0x274E | 0x2753..=0x2755 | 0x2757 | 0x2795..=0x2797 | 0x27B0 | 0x27BF | 0x2B1B..=0x2B1C | 0x2B50 | 0x2B55 | 0x1F004 | 0x1F0CF | 0x1F18E | 0x1F191..=0x1F19A | 0x1F1E6..=0x1F1FF | 0x1F201 | 0x1F21A | 0x1F22F | 0x1F232..=0x1F236 | 0x1F238..=0x1F23A | 0x1F250..=0x1F251 | 0x1F300..=0x1F64F | 0x1F680..=0x1F6FF | 0x1F7E0..=0x1F7EB | 0x1F7F0 | 0x1F900..=0x1F9FF | 0x1FA70..=0x1FAFF
    )
}

// whether a character is one more part of the sequence the one before it is in: a variation
// selector, a joiner, the keycap around an emoji or a tag that names the region of a flag
pub(crate) fn goes_on(before: char, character: char) -> bool {
    is_variation_selector(character)
        || matches!(character, '\u{200D}' | '\u{E0020}'..='\u{E007F}')
        || (before, character) == ('\u{FE0F}', '\u{20E3}')
}

pub(crate) fn is_variation_selector(character: char) -> bool {
    matches!(character, '\u{FE00}'..='\u{FE0F}')
}

pub(crate) fn render(
    face: &FontFace,
    glyph: u16,
    size: f32,
    subpixel: f32,
    foreground: Color,
) -> Option<ColorGlyph> {
    if let Some(layers) = colr_layers(face, glyph) {
        return render_layers(face, &layers, size, subpixel, foreground);
    }
    bitmap(face, glyph, size).or_else(|| sbix(face, glyph, size))
}

fn render_layers(
    face: &FontFace,
    layers: &[(u16, u16)],
    size: f32,
    subpixel: f32,
    foreground: Color,
) -> Option<ColorGlyph> {
    let scale = size / face.units_per_em();
    let mut rendered = Vec::new();
    let mut pixels = 0;
    for &(layer, palette) in layers {
        let Some(coverage) = face
            .outline(layer)
            .and_then(|outline| rasterize(&outline, scale, subpixel))
        else {
            continue;
        };
        pixels += coverage.coverage.len();
        if pixels > MAX_RASTER_PIXELS {
            return None;
        }
        rendered.push((coverage, palette_color(face, palette, foreground)));
    }
    let left = rendered.iter().map(|(bitmap, _)| bitmap.left).min()?;
    let top = rendered.iter().map(|(bitmap, _)| bitmap.top).min()?;
    let right = rendered
        .iter()
        .map(|(bitmap, _)| i64::from(bitmap.left) + bitmap.width as i64)
        .max()?;
    let bottom = rendered
        .iter()
        .map(|(bitmap, _)| i64::from(bitmap.top) + bitmap.height as i64)
        .max()?;
    // layers small on their own may sit far apart
    let width = u32::try_from(right - i64::from(left)).ok()?;
    let height = u32::try_from(bottom - i64::from(top)).ok()?;
    check_dimensions(width, height).ok()?;
    let mut image = Image::new(width, height);
    for (bitmap, color) in rendered {
        for row in 0..bitmap.height {
            for column in 0..bitmap.width {
                let coverage = bitmap.coverage[row * bitmap.width + column];
                if coverage == 0 {
                    continue;
                }
                let alpha = (u32::from(color.alpha) * u32::from(coverage) / 255) as u8;
                image.blend_pixel(
                    bitmap.left - left + column as i32,
                    bitmap.top - top + row as i32,
                    Color { alpha, ..color },
                );
            }
        }
    }
    Some(ColorGlyph {
        left,
        top,
        width: width as usize,
        height: height as usize,
        pixels: image.pixels,
    })
}

// a CBDT bitmap from the strike nearest above the size, scaled to it
fn bitmap(face: &FontFace, glyph: u16, size: f32) -> Option<ColorGlyph> {
    let data = face.data();
    let cblc = face.table(b"CBLC")?;
    let cbdt = face.table(b"CBDT")?;
    let strikes = u32_at(data, cblc + 4)? as usize;
    let mut chosen: Option<(usize, u8)> = None;
    for strike in 0..strikes.min(64) {
        let record = cblc + 8 + strike * 48;
        let (first, last) = (u16_at(data, record + 40)?, u16_at(data, record + 42)?);
        if !(first..=last).contains(&glyph) {
            continue;
        }
        let ppem = *data.get(record + 44)?;
        let better =
            chosen.is_none_or(|(_, current)| closer_strike(ppem.into(), current.into(), size));
        if better {
            chosen = Some((record, ppem));
        }
    }
    let (record, ppem) = chosen?;
    let array = cblc + u32_at(data, record)? as usize;
    let tables = u32_at(data, record + 8)? as usize;
    for table in 0..tables.min(1024) {
        let entry = array + table * 8;
        let (first, last) = (u16_at(data, entry)?, u16_at(data, entry + 2)?);
        if !(first..=last).contains(&glyph) {
            continue;
        }
        let subtable = array + u32_at(data, entry + 4)? as usize;
        let index_format = u16_at(data, subtable)?;
        let image_format = u16_at(data, subtable + 2)?;
        let image_data = cbdt + u32_at(data, subtable + 4)? as usize;
        let offset = usize::from(glyph - first);
        let start = match index_format {
            1 => u32_at(data, subtable + 8 + offset * 4)? as usize,
            3 => usize::from(u16_at(data, subtable + 8 + offset * 2)?),
            _ => return None,
        };
        let at = image_data + start;
        let (bearing_x, bearing_y, png) = match image_format {
            17 => {
                let length = u32_at(data, at + 5)? as usize;
                (
                    data[at + 2] as i8,
                    data[at + 3] as i8,
                    data.get(at + 9..at + 9 + length)?,
                )
            }
            18 => {
                let length = u32_at(data, at + 8)? as usize;
                (
                    data[at + 2] as i8,
                    data[at + 3] as i8,
                    data.get(at + 12..at + 12 + length)?,
                )
            }
            _ => return None,
        };
        let image = crate::png::decode_png(png).ok()?;
        let scale = size / f32::from(ppem.max(1));
        return scaled(
            &image,
            scale,
            f32::from(bearing_x) * scale,
            f32::from(bearing_y) * scale,
        );
    }
    None
}

// an sbix PNG from the strike nearest above the size, as Apple's colour fonts carry them
fn sbix(face: &FontFace, glyph: u16, size: f32) -> Option<ColorGlyph> {
    let data = face.data();
    let sbix = face.table(b"sbix")?;
    let strikes = u32_at(data, sbix + 4)? as usize;
    let mut chosen: Option<(usize, u16)> = None;
    for strike in 0..strikes.min(64) {
        let at = sbix + u32_at(data, sbix + 8 + strike * 4)? as usize;
        let ppem = u16_at(data, at)?;
        let better = chosen.is_none_or(|(_, current)| closer_strike(ppem, current, size));
        if better {
            chosen = Some((at, ppem));
        }
    }
    let (strike, ppem) = chosen?;
    let offsets = strike + 4 + usize::from(glyph) * 4;
    let start = strike + u32_at(data, offsets)? as usize;
    let end = strike + u32_at(data, offsets + 4)? as usize;
    if end < start + 8 || data.get(start + 4..start + 8)? != b"png " {
        return None;
    }
    let origin_x = u16_at(data, start)? as i16;
    let origin_y = u16_at(data, start + 2)? as i16;
    let image = crate::png::decode_png(data.get(start + 8..end)?).ok()?;
    let scale = size / f32::from(ppem.max(1));
    // the origin offsets place the image's bottom left corner from the glyph origin
    let top = f32::from(origin_y) + image.height as f32;
    scaled(&image, scale, f32::from(origin_x) * scale, top * scale)
}

// whether a strike suits a size better than the one chosen so far: the smallest at or above
// the size, else the largest below it
fn closer_strike(ppem: u16, current: u16, size: f32) -> bool {
    match (f32::from(ppem) >= size, f32::from(current) >= size) {
        (true, true) => ppem < current,
        (true, false) => true,
        (false, true) => false,
        (false, false) => ppem > current,
    }
}

// an image resampled by a factor, with its top-left corner at a bearing from the pen, or none
// when that would be too large
fn scaled(image: &Image, scale: f32, left: f32, top: f32) -> Option<ColorGlyph> {
    let width = ((image.width as f32 * scale).round() as u32).max(1);
    let height = ((image.height as f32 * scale).round() as u32).max(1);
    check_dimensions(width, height).ok()?;
    // the pixels of the image under one of the glyph, and under no less than a whole one of its own,
    // with how much of each
    let under = |at: u32, length: u32| {
        let middle = (at as f32 + 0.5) / scale;
        let half = (0.5 / scale).max(0.5);
        let (start, end) = ((middle - half).max(0.0), (middle + half).min(length as f32));
        (start as u32..(end.ceil() as u32).min(length)).map(move |pixel| {
            let near = start.max(pixel as f32);
            (pixel, (end.min(pixel as f32 + 1.0) - near).max(0.0))
        })
    };
    let mut pixels = Vec::with_capacity(width as usize * height as usize);
    for row in 0..height {
        for column in 0..width {
            let (mut colors, mut alpha, mut area) = ([0.0_f32; 3], 0.0_f32, 0.0_f32);
            for (y, down) in under(row, image.height) {
                for (x, across) in under(column, image.width) {
                    let pixel = image.pixel(x, y);
                    let weight = f32::from(pixel.alpha) * down * across;
                    let channels = [pixel.red, pixel.green, pixel.blue];
                    for (color, channel) in colors.iter_mut().zip(channels) {
                        *color += f32::from(channel) * weight;
                    }
                    alpha += weight;
                    area += down * across;
                }
            }
            let mean = |sum: f32, of: f32| {
                if of > 0.0 {
                    (sum / of).round() as u8
                } else {
                    0
                }
            };
            let [red, green, blue] = colors.map(|color| mean(color, alpha));
            pixels.push(Color::rgba(red, green, blue, mean(alpha, area)));
        }
    }
    Some(ColorGlyph {
        left: left.round() as i32,
        top: -top.round() as i32,
        width: width as usize,
        height: height as usize,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> FontFace {
        let path = format!(
            "{}/tests/fixtures/fonts/ceri-color.ttf",
            env!("CARGO_MANIFEST_DIR")
        );
        FontFace::parse(std::fs::read(path).expect("fixture font should exist"))
            .expect("fixture should parse")
    }

    #[test]
    fn colr_layers_take_palette_colours_and_the_text_colour() {
        let face = fixture();
        assert!(has_color(&face));
        let glyph = face.glyph_for('\u{263A}');
        let blue = Color::rgba(0, 0, 255, 255);
        let drawn = render(&face, glyph, 20.0, 0.0, blue).expect("the layered glyph draws");
        assert!((20..=21).contains(&drawn.width) && (20..=21).contains(&drawn.height));
        // the outer box is the palette's red, the inner box takes the text colour
        assert_eq!(
            drawn.pixels[2 * drawn.width + 2],
            Color::rgba(255, 0, 0, 255)
        );
        assert_eq!(drawn.pixels[10 * drawn.width + 10], blue);
        assert!((-21..=-20).contains(&drawn.top));
    }

    #[test]
    fn cbdt_bitmaps_scale_from_their_strike() {
        let face = fixture();
        let glyph = face.glyph_for('\u{25CF}');
        let drawn =
            render(&face, glyph, 40.0, 0.0, Color::rgba(0, 0, 0, 255)).expect("the bitmap draws");
        assert_eq!((drawn.width, drawn.height), (20, 20));
        assert_eq!(drawn.top, -20);
        assert!(
            drawn
                .pixels
                .iter()
                .all(|pixel| *pixel == Color::rgba(0, 255, 0, 255))
        );
    }

    #[test]
    fn bitmaps_shrink_to_the_mean_of_what_a_pixel_covers() {
        let red = Color::rgba(200, 0, 0, 255);
        let clear = Color::rgba(0, 90, 0, 0);
        let checks = (0..16).map(|at| [red, clear][(at + at / 4) % 2]);
        let image = Image::from_pixels(4, 4, checks.collect());
        let glyph = scaled(&image, 0.5, 0.0, 0.0).expect("a glyph");
        assert_eq!(glyph.pixels, [Color::rgba(200, 0, 0, 128); 4]);
    }

    #[test]
    fn a_font_of_bitmaps_alone_needs_no_outlines() {
        let mut data = fixture().data().to_vec();
        for tag in [b"glyf", b"loca"] {
            let at = data.windows(4).position(|four| four == tag);
            data[at.expect("the fixture should have outlines")] = b'_';
        }
        let face = FontFace::parse(data).expect("the font should parse");
        let glyph = face.glyph_for('\u{25CF}');
        assert!(render(&face, glyph, 40.0, 0.0, Color::BLACK).is_some());
    }

    #[test]
    fn sbix_bitmaps_sit_on_their_origin() {
        let face = fixture();
        let glyph = face.glyph_for('\u{2605}');
        let drawn =
            render(&face, glyph, 20.0, 0.0, Color::rgba(0, 0, 0, 255)).expect("the bitmap draws");
        assert_eq!((drawn.width, drawn.height, drawn.top), (10, 10, -10));
        assert!(
            drawn
                .pixels
                .iter()
                .all(|pixel| *pixel == Color::rgba(0, 0, 255, 255))
        );
    }

    #[test]
    fn a_layered_glyph_whose_layers_sit_too_far_apart_is_left_out() {
        let square = |left: i16| {
            let mut glyph = [1, left, 0, left + 10, 10, 3, 0]
                .map(i16::to_be_bytes)
                .concat();
            glyph.extend([1; 4]);
            glyph.extend(
                [left, 10, 0, -10, 0, 0, 10, 0]
                    .map(i16::to_be_bytes)
                    .concat(),
            );
            glyph
        };
        let glyf = [square(-32_000), square(32_000)].concat();
        let end = glyf.len() as u16 / 2;
        // glyph 0 is empty, and glyph 1's layers are itself and glyph 2
        let loca = [0, 0, end / 2, end].map(u16::to_be_bytes).concat();
        let mut maxp = vec![0; 32];
        maxp[..6].copy_from_slice(&[0, 1, 0, 0, 0, 3]);
        let colr = [0_u16, 1, 0, 14, 0, 20, 2, 1, 0, 2, 1, 0xffff, 2, 0xffff];
        let colr = colr.map(u16::to_be_bytes).concat();
        let face = FontFace::parse(crate::font::tests::synthetic_font_with(vec![
            (b"glyf", glyf),
            (b"loca", loca),
            (b"maxp", maxp),
            (b"COLR", colr),
        ]))
        .expect("the font parses");
        let draw = |size: f32| render(&face, 1, size, 0.0, Color::BLACK);
        assert!(draw(100.0).expect("the glyph draws").width > 6_000);
        assert!(draw(1_000.0).is_none());
        assert!(draw(1.0e30).is_none());
    }

    #[test]
    fn bitmaps_are_not_scaled_past_what_an_image_may_be() {
        let face = fixture();
        for character in ['\u{25CF}', '\u{2605}'] {
            let glyph = face.glyph_for(character);
            for size in [1.0e6, 1.0e30] {
                assert!(render(&face, glyph, size, 0.0, Color::BLACK).is_none());
            }
        }
    }

    #[test]
    fn emoji_presentation_and_selectors() {
        assert!(prefers_emoji('\u{1F600}'));
        assert!(prefers_emoji('\u{2728}'));
        assert!(prefers_emoji('\u{2B50}'));
        assert!(!prefers_emoji('\u{2764}'));
        assert!(!prefers_emoji('\u{2714}'));
        assert!(is_variation_selector('\u{FE0F}'));
        assert!(!is_variation_selector('a'));
        assert!(goes_on('\u{1F44D}', '\u{FE0F}') && goes_on('\u{1F3F4}', '\u{E0067}'));
        assert!(goes_on('\u{FE0F}', '\u{20E3}') && !goes_on('2', '\u{20E3}'));
    }
}
