use crate::hashing::HashMap;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::{Duration, Instant};

use crate::color_glyph::ColorGlyph;

const MAX_COMPOSITE_DEPTH: u8 = 5;
const MAX_CONTOUR_POINTS: usize = 20_000;
pub(crate) const MAX_GLYPH_PIXELS: usize = 4_000_000;

// cached ascii glyph ids, advance units, and whether default latin shaping is a no-op
pub(crate) struct AsciiMetrics {
    pub(crate) glyphs: [u16; 128],
    pub(crate) advances: [f32; 128],
    pub(crate) plain: bool,
}

// a cached bitmap can outlive the face whose address keyed it
fn next_face_id() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

// glyph outlines and metrics read straight from an sfnt file, no shaping engine
pub struct FontFace {
    cache_id: usize,
    data: Arc<[u8]>,
    units_per_em: f32,
    // the @font-face size-adjust the em above was shrunk by, for the system rasterizer and the
    // hinter, which take the font's own em and a size in pixels
    pub(crate) size_adjust: f32,
    // the font-feature-settings of its @font-face rule
    features: FontFeatureSettings,
    ascent: f32,
    descent: f32,
    line_gap: f32,
    num_glyphs: u16,
    long_loca: bool,
    loca: (usize, usize),
    glyf: (usize, usize),
    // the PostScript outlines of an OpenType CFF font, used when it has no glyf table
    cff: Option<crate::cff::CffFont>,
    hmtx: (usize, usize),
    horizontal_metrics: u16,
    characters: Rc<BTreeMap<u32, u16>>,
    // usWeightClass and the italic flag, from OS/2 and head
    weight: u16,
    // sxHeight from OS/2 version 2 on, or half an em
    x_height: f32,
    // sCapHeight from OS/2 version 2 on, or the ascent
    cap_height: f32,
    italic: bool,
    // where each table starts, for the layout tables shaping reads
    tables: BTreeMap<[u8; 4], (usize, usize)>,
    // the axes of a variable truetype face
    variations: Option<Rc<crate::variation::Variations>>,
    // the normalized coordinates an instance draws at, empty for the default instance
    coordinates: Vec<f32>,
    // the same instance as axis tags and user values
    #[cfg(windows)]
    axis_values: Vec<([u8; 4], f32)>,
    #[cfg(windows)]
    bitmap_strike: std::cell::Cell<Option<(i32, bool)>>,
    #[cfg(windows)]
    directwrite:
        [std::cell::OnceCell<Option<windows::Win32::Graphics::DirectWrite::IDWriteFontFace>>; 4],
    // the auto-hinter's widths and blue zones, measured on first use
    autohint: std::cell::OnceCell<Option<crate::autohint::Metrics>>,
    // an instance's outlines and advances, varied once per glyph
    outlines: RefCell<HashMap<u16, Option<Outline>>>,
    advances: RefCell<HashMap<u16, f32>>,
    ascii_cache: std::cell::OnceCell<Box<AsciiMetrics>>,
    // the instances of a variable face, by their coordinates in F2DOT14 units
    instances: RefCell<HashMap<Vec<i16>, Rc<FontFace>>>,
}

// the descriptors of an @font-face rule that change how its face draws: its size and line
// metrics, as shares of the font size, and the features it starts from
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct FaceAdjust {
    pub(crate) size: Option<f32>,
    pub(crate) ascent: Option<f32>,
    pub(crate) descent: Option<f32>,
    pub(crate) line_gap: Option<f32>,
    pub(crate) features: FontFeatureSettings,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Outline {
    pub contours: Vec<Vec<OutlinePoint>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutlinePoint {
    pub x: f32,
    pub y: f32,
    pub on_curve: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlyphBitmap {
    pub left: i32,
    pub top: i32,
    pub width: usize,
    pub height: usize,
    pub coverage: Vec<u8>,
    // coverage holds a red, green and blue subpixel value for each pixel
    pub subpixels: bool,
}

impl FontFace {
    pub fn parse(data: Vec<u8>) -> Result<Self, String> {
        let data = if crate::woff::is_woff(&data) {
            crate::woff::decode(&data)?
        } else {
            data
        };
        let tables = read_table_directory(&data)?;
        let head = *tables.get(b"head").ok_or("font has no head table")?;
        let hhea = *tables.get(b"hhea").ok_or("font has no hhea table")?;
        let maxp = *tables.get(b"maxp").ok_or("font has no maxp table")?;
        let hmtx = *tables.get(b"hmtx").ok_or("font has no hmtx table")?;
        let (loca, glyf, cff) = match (tables.get(b"loca"), tables.get(b"glyf")) {
            (Some(loca), Some(glyf)) => (*loca, *glyf, None),
            _ => {
                let pictures = [b"CBDT", b"sbix"];
                let cff = match tables.get(b"CFF ") {
                    Some(table) => Some(crate::cff::parse(&data, table.0)?),
                    // the glyphs of a color font can be pictures alone
                    None if pictures.iter().any(|tag| tables.contains_key(*tag)) => None,
                    None => return Err("font has neither glyf nor CFF outlines".to_string()),
                };
                ((0, 0), (0, 0), cff)
            }
        };
        let cmap = *tables.get(b"cmap").ok_or("font has no cmap table")?;

        let units_per_em = f32::from(read_u16(&data, head.0 + 18)?);
        if units_per_em <= 0.0 {
            return Err("font declares no units per em".to_string());
        }
        let long_loca = match read_u16(&data, head.0 + 50)? {
            0 => false,
            1 => true,
            other => return Err(format!("unsupported loca format {other}")),
        };
        let ascent = f32::from(read_i16(&data, hhea.0 + 4)?);
        let descent = f32::from(read_i16(&data, hhea.0 + 6)?);
        let line_gap = f32::from(read_i16(&data, hhea.0 + 8)?);
        let horizontal_metrics = read_u16(&data, hhea.0 + 34)?;
        let num_glyphs = read_u16(&data, maxp.0 + 4)?;
        let characters = read_character_map(&data, cmap.0)?;
        if characters.is_empty() {
            return Err("font has no usable unicode character map".to_string());
        }
        let os2 = tables.get(b"OS/2").map(|table| table.0);
        // a face's line metrics are the typographic ones in OS/2 when it asks for them. else
        // directwrite, which chromium draws text with on windows, takes the windows ascent and
        // descent there with what they leave of the hhea line gap
        let table_metrics = os2.and_then(|os2| {
            let signed = |at: usize| read_i16(&data, os2 + at).ok().map(f32::from);
            let unsigned = |at: usize| read_u16(&data, os2 + at).ok().map(f32::from);
            if read_u16(&data, os2 + 62).ok()? & 0x80 != 0 {
                return Some((signed(68)?, signed(70)?, signed(72)?));
            }
            if !cfg!(windows) {
                return None;
            }
            let (up, down) = (unsigned(74)?, unsigned(76)?);
            (up + down > 0.0).then(|| {
                let gap = line_gap - ((up + down) - (ascent - descent));
                (up, -down, gap.max(0.0))
            })
        });
        let (ascent, descent, line_gap) = table_metrics.unwrap_or((ascent, descent, line_gap));
        let weight = os2
            .and_then(|os2| read_u16(&data, os2 + 4).ok())
            .filter(|weight| (1..=1000).contains(weight))
            .unwrap_or(400);
        let x_height = os2
            .filter(|&os2| read_u16(&data, os2).is_ok_and(|version| version >= 2))
            .and_then(|os2| read_i16(&data, os2 + 86).ok())
            .filter(|&height| height > 0)
            .map_or(units_per_em / 2.0, f32::from);
        let cap_height = os2
            .filter(|&os2| read_u16(&data, os2).is_ok_and(|version| version >= 2))
            .and_then(|os2| read_i16(&data, os2 + 88).ok())
            .filter(|&height| height > 0)
            .map_or(ascent, f32::from);
        let italic = os2
            .and_then(|os2| read_u16(&data, os2 + 62).ok())
            .map(|selection| selection & 1 != 0)
            .or_else(|| {
                read_u16(&data, head.0 + 44)
                    .ok()
                    .map(|style| style & 2 != 0)
            })
            .unwrap_or(false);
        let variations = cff
            .is_none()
            .then(|| crate::variation::Variations::parse(&data, &tables))
            .flatten()
            .map(Rc::new);

        Ok(Self {
            cache_id: next_face_id(),
            data: data.into(),
            units_per_em,
            size_adjust: 1.0,
            features: FontFeatureSettings::default(),
            ascent,
            descent: -descent,
            line_gap,
            num_glyphs,
            long_loca,
            loca,
            glyf,
            cff,
            hmtx,
            horizontal_metrics,
            characters: Rc::new(characters),
            weight,
            x_height,
            cap_height,
            italic,
            tables,
            variations,
            coordinates: Vec::new(),
            #[cfg(windows)]
            axis_values: Vec::new(),
            #[cfg(windows)]
            directwrite: Default::default(),
            #[cfg(windows)]
            bitmap_strike: Default::default(),
            autohint: Default::default(),
            outlines: RefCell::default(),
            advances: RefCell::default(),
            ascii_cache: Default::default(),
            instances: RefCell::default(),
        })
    }

    // the instance of a variable face that draws a style: font-weight on the wght axis and
    // font-stretch on wdth within what the face is used for, italic on ital or else slnt, opsz
    // at the optical size, and font-variation-settings over all of them
    pub(crate) fn instance(self: &Rc<Self>, style: FontStyle, used_for: FaceRange) -> Rc<Self> {
        let Some(variations) = &self.variations else {
            return self.clone();
        };
        let within = |value: u16, range: Option<(u16, u16)>| {
            f32::from(range.map_or(value, |(low, high)| value.clamp(low, high)))
        };
        let settings = font_variation_values(style.variations);
        let has_ital = variations.axis(b"ital").is_some();
        let values = variations
            .axes
            .iter()
            .map(|axis| {
                let requested = match &axis.tag {
                    b"wght" => Some(within(style.weight, used_for.weights)),
                    b"wdth" => Some(within(style.stretch, used_for.stretch) / 100.0),
                    b"ital" if style.italic => Some(1.0),
                    // css oblique's default angle, counter-clockwise as slnt measures it
                    b"slnt" if style.italic && !has_ital => Some(-14.0),
                    b"opsz" if style.optical_size != 0 => Some(f32::from_bits(style.optical_size)),
                    _ => None,
                };
                settings
                    .iter()
                    .rev()
                    .find(|(tag, _)| tag == &axis.tag)
                    .map(|&(_, value)| value)
                    .or(requested)
                    .unwrap_or(axis.default)
                    .clamp(axis.minimum, axis.maximum)
            })
            .collect::<Vec<_>>();
        let key = variations.normalize(&values);
        if key.iter().all(|&coordinate| coordinate == 0) {
            return self.clone();
        }
        if let Some(instance) = self.instances.borrow().get(&key) {
            return instance.clone();
        }
        let value = |tag: &[u8; 4]| {
            variations
                .axes
                .iter()
                .position(|axis| &axis.tag == tag)
                .map(|index| values[index])
        };
        let coordinates = key
            .iter()
            .map(|&coordinate| f32::from(coordinate) / 16384.0)
            .collect::<Vec<_>>();
        let metric = |tag, default| {
            let delta = self.tables.get(b"MVAR").and_then(|&(start, end)| {
                crate::variation::metric_delta(&self.data[start..end], tag, &coordinates)
            });
            default + delta.unwrap_or_default().round()
        };
        let base: &Self = self;
        let instance = Rc::new(Self {
            cache_id: next_face_id(),
            data: base.data.clone(),
            cff: None,
            characters: base.characters.clone(),
            weight: value(b"wght").map_or(base.weight, |weight| weight.round() as u16),
            italic: base.italic
                || value(b"ital").is_some_and(|ital| ital > 0.0)
                || value(b"slnt").is_some_and(|slnt| slnt < 0.0),
            tables: base.tables.clone(),
            variations: base.variations.clone(),
            x_height: metric(b"xhgt", base.x_height),
            cap_height: metric(b"cpht", base.cap_height),
            coordinates,
            #[cfg(windows)]
            axis_values: variations
                .axes
                .iter()
                .zip(&values)
                .map(|(axis, &value)| (axis.tag, value))
                .collect(),
            #[cfg(windows)]
            directwrite: Default::default(),
            #[cfg(windows)]
            bitmap_strike: Default::default(),
            autohint: Default::default(),
            outlines: RefCell::default(),
            advances: RefCell::default(),
            ascii_cache: Default::default(),
            instances: RefCell::default(),
            ..*base
        });
        self.instances.borrow_mut().insert(key, instance.clone());
        instance
    }

    // cached glyph ids, raw advance units, and plain-shaping check for ascii bytes
    pub(crate) fn ascii_metrics(&self) -> &AsciiMetrics {
        self.ascii_cache.get_or_init(|| {
            let mut glyphs = [0_u16; 128];
            let mut advances = [0.0_f32; 128];
            for b in 0_u8..128 {
                let glyph = self.glyph_for(b as char);
                glyphs[usize::from(b)] = glyph;
                // a missing character takes the room of the font's stand-in, glyph 0
                advances[usize::from(b)] = self.advance_units(glyph);
            }
            let plain = crate::shaping::ascii_plain(self, &glyphs);
            Box::new(AsciiMetrics {
                glyphs,
                advances,
                plain,
            })
        })
    }

    // the weights a face can draw: its wght axis, or its one weight
    pub(crate) fn weight_range(&self) -> (u16, u16) {
        self.variations
            .as_ref()
            .and_then(|variations| variations.axis(b"wght"))
            .map_or((self.weight, self.weight), |axis| {
                (axis.minimum.round() as u16, axis.maximum.round() as u16)
            })
    }

    // the widths a face can draw, in hundredths of a percent: its wdth axis, or the normal one
    fn stretch_range(&self) -> (u16, u16) {
        self.variations
            .as_ref()
            .and_then(|variations| variations.axis(b"wdth"))
            .map_or((NORMAL_STRETCH, NORMAL_STRETCH), |axis| {
                (
                    (axis.minimum * 100.0).round() as u16,
                    (axis.maximum * 100.0).round() as u16,
                )
            })
    }

    pub(crate) fn coordinates(&self) -> &[f32] {
        &self.coordinates
    }

    pub fn units_per_em(&self) -> f32 {
        self.units_per_em
    }

    // an @font-face rule's metric overrides replace the face's own, and its size-adjust draws
    // and measures the face at that multiple of the font size, overrides too, which a smaller
    // em does for every metric, advance and outline at once
    pub(crate) fn adjusted(mut self, adjust: FaceAdjust) -> Self {
        for (metric, share) in [
            (&mut self.ascent, adjust.ascent),
            (&mut self.descent, adjust.descent),
            (&mut self.line_gap, adjust.line_gap),
        ] {
            if let Some(share) = share {
                *metric = share * self.units_per_em;
            }
        }
        if let Some(size) = adjust.size.filter(|size| *size > 0.0) {
            self.units_per_em /= size;
            self.size_adjust = size;
        }
        self.features = adjust.features;
        self
    }

    pub fn ascent(&self, size: f32) -> f32 {
        self.ascent / self.units_per_em * size
    }

    pub fn descent(&self, size: f32) -> f32 {
        self.descent / self.units_per_em * size
    }

    pub fn x_height(&self, size: f32) -> f32 {
        self.x_height / self.units_per_em * size
    }

    pub fn cap_height(&self, size: f32) -> f32 {
        self.cap_height / self.units_per_em * size
    }

    // how wide the box is that holds every glyph
    fn widest_glyph(&self, size: f32) -> f32 {
        let edge = |at: usize| {
            self.table(b"head")
                .and_then(|head| read_i16(&self.data, head + at).ok())
                .map_or(0.0, f32::from)
        };
        (edge(40) - edge(36)) / self.units_per_em * size
    }

    // normal line height, each part rounded to whole device pixels as blink's line spacing is
    pub fn line_height(&self, size: f32) -> f32 {
        [self.ascent, self.descent, self.line_gap]
            .map(|metric| round_to_device(metric / self.units_per_em * size))
            .iter()
            .sum()
    }

    pub(crate) fn data(&self) -> &[u8] {
        &self.data
    }

    #[cfg(windows)]
    pub(crate) fn uses_bitmap_strike(&self, ppem: i32) -> bool {
        if let Some((previous, allowed)) = self.bitmap_strike.get()
            && previous == ppem
        {
            return allowed;
        }
        let allowed = self.table(b"EBLC").is_some()
            && crate::dwrite::has_bitmap_strike(self, ppem)
            && self
                .directwrite(false, false)
                .is_some_and(|face| crate::dwrite::allows_bitmaps(&face));
        self.bitmap_strike.set(Some((ppem, allowed)));
        allowed
    }

    #[inline]
    fn bitmap_metrics(&self, device_size: f32) -> bool {
        #[cfg(windows)]
        {
            device_size > 0.0
                && self.uses_bitmap_strike(
                    crate::dwrite::gdi_size(device_size * self.size_adjust) as i32
                )
        }
        #[cfg(not(windows))]
        {
            let _ = device_size;
            false
        }
    }

    #[cfg(windows)]
    fn directwrite(
        &self,
        bold: bool,
        italic: bool,
    ) -> Option<windows::Win32::Graphics::DirectWrite::IDWriteFontFace> {
        self.directwrite[usize::from(bold) * 2 + usize::from(italic)]
            .get_or_init(|| crate::dwrite::font_face(&self.data, &self.axis_values, bold, italic))
            .clone()
    }

    fn native_styles(&self) -> bool {
        cfg!(windows) && self.table(b"EBDT").is_some()
    }

    pub(crate) fn table(&self, tag: &[u8; 4]) -> Option<usize> {
        self.tables.get(tag).map(|(start, _)| *start)
    }

    // how far this instance moves a gpos value that a device table varies
    pub(crate) fn layout_delta(&self, outer: u16, inner: u16) -> f32 {
        self.table(b"GDEF")
            .filter(|_| !self.coordinates.is_empty())
            .and_then(|gdef| {
                crate::variation::layout_delta(&self.data, gdef, outer, inner, &self.coordinates)
            })
            .unwrap_or(0.0)
    }

    // a glyph's advance in font units, as HVAR or else the phantom points move it
    pub(crate) fn advance_units(&self, glyph: u16) -> f32 {
        let metrics = self.horizontal_metrics.max(1);
        let index = glyph.min(metrics - 1);
        let advance =
            f32::from(read_u16(&self.data, self.hmtx.0 + usize::from(index) * 4).unwrap_or(0));
        let Some(variations) = self
            .variations
            .as_ref()
            .filter(|_| !self.coordinates.is_empty())
        else {
            return advance;
        };
        if let Some(&varied) = self.advances.borrow().get(&glyph) {
            return varied;
        }
        // composite glyphs can use a component's metrics instead of their own variation delta
        #[cfg(windows)]
        if let Some(varied) = self
            .directwrite(false, false)
            .and_then(|face| crate::dwrite::design_advance(&face, glyph))
        {
            self.advances.borrow_mut().insert(glyph, varied);
            return varied;
        }
        let delta = variations
            .advance_delta(&self.data, glyph, &self.coordinates)
            .or_else(|| {
                let points = self.point_count(glyph);
                let deltas = self.point_deltas(glyph, &vec![(0.0, 0.0); points], &[])?;
                Some(deltas[points + 1].0 - deltas[points].0)
            })
            .unwrap_or(0.0);
        let varied = (advance + delta).max(0.0);
        self.advances.borrow_mut().insert(glyph, varied);
        varied
    }

    // the points gvar moves in a glyph before its four phantom points: a simple glyph's
    // outline points, or one per component of a composite
    fn point_count(&self, glyph: u16) -> usize {
        let Some((start, end)) = self.glyph_range(glyph) else {
            return 0;
        };
        match read_i16(&self.data, start) {
            Ok(contours) if contours > 0 => {
                read_u16(&self.data, start + 10 + (contours as usize - 1) * 2)
                    .map_or(0, |last| usize::from(last) + 1)
            }
            Ok(contours) if contours < 0 => self
                .components(start, end)
                .map_or(0, |components| components.len()),
            _ => 0,
        }
    }

    // how gvar moves a glyph's points, then its phantom points, at this instance's
    // coordinates; none at the default instance
    fn point_deltas(
        &self,
        glyph: u16,
        points: &[(f32, f32)],
        contour_ends: &[usize],
    ) -> Option<Vec<(f32, f32)>> {
        if self.coordinates.is_empty() {
            return None;
        }
        let mut points = points.to_vec();
        points.extend([(0.0, 0.0); 4]);
        self.variations.as_ref()?.glyph_deltas(
            &self.data,
            glyph,
            &self.coordinates,
            &points,
            contour_ends,
        )
    }

    pub fn weight(&self) -> u16 {
        self.weight
    }

    pub fn is_italic(&self) -> bool {
        self.italic
    }

    pub fn has_glyph(&self, character: char) -> bool {
        self.characters.contains_key(&u32::from(character))
    }

    pub(crate) fn characters(&self) -> &BTreeMap<u32, u16> {
        &self.characters
    }

    // postscript outlines take freetype's own cff hinter, which this does not follow
    pub(crate) fn autohint(&self) -> Option<&crate::autohint::Metrics> {
        self.autohint
            .get_or_init(|| {
                self.cff
                    .is_none()
                    .then(|| crate::autohint::Metrics::new(self))
                    .flatten()
            })
            .as_ref()
    }

    pub fn glyph_for(&self, character: char) -> u16 {
        self.characters
            .get(&u32::from(character))
            .copied()
            .unwrap_or(0)
    }

    pub fn advance(&self, glyph: u16, size: f32) -> f32 {
        self.advance_units(glyph) / self.units_per_em * size
    }

    pub fn outline(&self, glyph: u16) -> Option<Outline> {
        if let Some(cff) = &self.cff {
            return cff.outline(&self.data, glyph);
        }
        if let Some(cached) = self.outlines.borrow().get(&glyph) {
            return cached.clone();
        }
        let mut outline = Outline::default();
        let outline = self
            .append_outline(glyph, (1.0, 0.0, 0.0, 1.0), (0.0, 0.0), 0, &mut outline)
            .map(|()| outline);
        if !self.coordinates.is_empty() {
            self.outlines.borrow_mut().insert(glyph, outline.clone());
        }
        outline
    }

    fn glyph_range(&self, glyph: u16) -> Option<(usize, usize)> {
        if glyph >= self.num_glyphs {
            return None;
        }
        let index = usize::from(glyph);
        let (start, end) = if self.long_loca {
            (
                read_u32(&self.data, self.loca.0 + index * 4)? as usize,
                read_u32(&self.data, self.loca.0 + index * 4 + 4)? as usize,
            )
        } else {
            (
                usize::from(read_u16(&self.data, self.loca.0 + index * 2).ok()?) * 2,
                usize::from(read_u16(&self.data, self.loca.0 + index * 2 + 2).ok()?) * 2,
            )
        };
        if end <= start || end > self.glyf.1 {
            return None;
        }
        Some((self.glyf.0 + start, self.glyf.0 + end))
    }

    fn append_outline(
        &self,
        glyph: u16,
        transform: (f32, f32, f32, f32),
        offset: (f32, f32),
        depth: u8,
        outline: &mut Outline,
    ) -> Option<()> {
        if depth > MAX_COMPOSITE_DEPTH {
            return None;
        }
        let Some((start, end)) = self.glyph_range(glyph) else {
            return Some(());
        };
        let contour_count = read_i16(&self.data, start).ok()?;
        if contour_count >= 0 {
            self.append_simple_glyph(
                glyph,
                (start, end),
                contour_count as usize,
                transform,
                offset,
                outline,
            )
        } else {
            self.append_composite_glyph(glyph, (start, end), transform, offset, depth, outline)
        }
    }

    fn append_simple_glyph(
        &self,
        glyph: u16,
        (start, end): (usize, usize),
        contour_count: usize,
        transform: (f32, f32, f32, f32),
        offset: (f32, f32),
        outline: &mut Outline,
    ) -> Option<()> {
        let mut cursor = start + 10;
        let mut contour_ends = Vec::with_capacity(contour_count);
        for _ in 0..contour_count {
            contour_ends.push(usize::from(read_u16(&self.data, cursor).ok()?));
            cursor += 2;
        }
        let point_count = contour_ends.last().map(|last| last + 1).unwrap_or(0);
        if point_count == 0 || point_count > MAX_CONTOUR_POINTS {
            return Some(());
        }
        let instruction_length = usize::from(read_u16(&self.data, cursor).ok()?);
        cursor += 2 + instruction_length;

        let mut flags = Vec::with_capacity(point_count);
        while flags.len() < point_count {
            let flag = *self.data.get(cursor)?;
            cursor += 1;
            flags.push(flag);
            if flag & 0x08 != 0 {
                let repeats = *self.data.get(cursor)?;
                cursor += 1;
                for _ in 0..repeats {
                    if flags.len() == point_count {
                        break;
                    }
                    flags.push(flag);
                }
            }
        }

        let mut x_coordinates = Vec::with_capacity(point_count);
        let mut x = 0_i32;
        for flag in &flags {
            if flag & 0x02 != 0 {
                let delta = i32::from(*self.data.get(cursor)?);
                cursor += 1;
                x += if flag & 0x10 != 0 { delta } else { -delta };
            } else if flag & 0x10 == 0 {
                x += i32::from(read_i16(&self.data, cursor).ok()?);
                cursor += 2;
            }
            x_coordinates.push(x);
        }

        let mut y_coordinates = Vec::with_capacity(point_count);
        let mut y = 0_i32;
        for flag in &flags {
            if flag & 0x04 != 0 {
                let delta = i32::from(*self.data.get(cursor)?);
                cursor += 1;
                y += if flag & 0x20 != 0 { delta } else { -delta };
            } else if flag & 0x20 == 0 {
                y += i32::from(read_i16(&self.data, cursor).ok()?);
                cursor += 2;
            }
            y_coordinates.push(y);
        }
        if cursor > end {
            return None;
        }
        let mut points = x_coordinates
            .iter()
            .zip(&y_coordinates)
            .map(|(&x, &y)| (x as f32, y as f32))
            .collect::<Vec<_>>();
        if let Some(deltas) = self.point_deltas(glyph, &points, &contour_ends) {
            for (point, delta) in points.iter_mut().zip(deltas) {
                point.0 += delta.0;
                point.1 += delta.1;
            }
        }

        let mut first = 0;
        for &last in &contour_ends {
            if last >= point_count || last < first {
                break;
            }
            let mut contour = Vec::with_capacity(last + 1 - first);
            for index in first..=last {
                let (point_x, point_y) = points[index];
                contour.push(OutlinePoint {
                    x: transform.0 * point_x + transform.2 * point_y + offset.0,
                    y: transform.1 * point_x + transform.3 * point_y + offset.1,
                    on_curve: flags[index] & 0x01 != 0,
                });
            }
            outline.contours.push(contour);
            first = last + 1;
        }
        Some(())
    }

    fn append_composite_glyph(
        &self,
        glyph: u16,
        (start, end): (usize, usize),
        transform: (f32, f32, f32, f32),
        offset: (f32, f32),
        depth: u8,
        outline: &mut Outline,
    ) -> Option<()> {
        let mut components = self.components(start, end)?;
        let offsets = components
            .iter()
            .map(|component| component.offset)
            .collect::<Vec<_>>();
        if let Some(deltas) = self.point_deltas(glyph, &offsets, &[]) {
            for (component, delta) in components.iter_mut().zip(deltas) {
                if component.offset_is_xy {
                    component.offset.0 += delta.0;
                    component.offset.1 += delta.1;
                }
            }
        }
        for component in components {
            let component_transform = component.transform;
            // only offsets in component space are supported, matching ARGS_ARE_XY_VALUES
            let (component_offset_x, component_offset_y) = if component.offset_is_xy {
                component.offset
            } else {
                (0.0, 0.0)
            };
            let combined = (
                transform.0 * component_transform.0 + transform.2 * component_transform.1,
                transform.1 * component_transform.0 + transform.3 * component_transform.1,
                transform.0 * component_transform.2 + transform.2 * component_transform.3,
                transform.1 * component_transform.2 + transform.3 * component_transform.3,
            );
            let component_origin = (
                offset.0 + transform.0 * component_offset_x + transform.2 * component_offset_y,
                offset.1 + transform.1 * component_offset_x + transform.3 * component_offset_y,
            );
            self.append_outline(
                component.glyph,
                combined,
                component_origin,
                depth + 1,
                outline,
            )?;
        }
        Some(())
    }

    // a composite glyph's component records, in order
    fn components(&self, start: usize, end: usize) -> Option<Vec<Component>> {
        let mut components = Vec::new();
        let mut cursor = start + 10;
        loop {
            if cursor + 4 > end {
                return Some(components);
            }
            let flags = read_u16(&self.data, cursor).ok()?;
            let component = read_u16(&self.data, cursor + 2).ok()?;
            cursor += 4;
            let (argument_x, argument_y) = if flags & 0x0001 != 0 {
                let x = f32::from(read_i16(&self.data, cursor).ok()?);
                let y = f32::from(read_i16(&self.data, cursor + 2).ok()?);
                cursor += 4;
                (x, y)
            } else {
                let x = f32::from(*self.data.get(cursor)? as i8);
                let y = f32::from(*self.data.get(cursor + 1)? as i8);
                cursor += 2;
                (x, y)
            };
            let mut component_transform = (1.0, 0.0, 0.0, 1.0);
            if flags & 0x0008 != 0 {
                let scale = read_f2dot14(&self.data, cursor).ok()?;
                cursor += 2;
                component_transform = (scale, 0.0, 0.0, scale);
            } else if flags & 0x0040 != 0 {
                let x_scale = read_f2dot14(&self.data, cursor).ok()?;
                let y_scale = read_f2dot14(&self.data, cursor + 2).ok()?;
                cursor += 4;
                component_transform = (x_scale, 0.0, 0.0, y_scale);
            } else if flags & 0x0080 != 0 {
                component_transform = (
                    read_f2dot14(&self.data, cursor).ok()?,
                    read_f2dot14(&self.data, cursor + 2).ok()?,
                    read_f2dot14(&self.data, cursor + 4).ok()?,
                    read_f2dot14(&self.data, cursor + 6).ok()?,
                );
                cursor += 8;
            }
            components.push(Component {
                glyph: component,
                offset: (argument_x, argument_y),
                offset_is_xy: flags & 0x0002 != 0,
                transform: component_transform,
            });
            if flags & 0x0020 == 0 {
                return Some(components);
            }
        }
    }
}

// one glyph a composite places, with its offset (or the point numbers it matches up) and
// its 2x2 transform
struct Component {
    glyph: u16,
    offset: (f32, f32),
    offset_is_xy: bool,
    transform: (f32, f32, f32, f32),
}

// signed-area accumulation, the same approach font-rs uses for antialiased coverage
pub fn rasterize(outline: &Outline, scale: f32, subpixel_x: f32) -> Option<GlyphBitmap> {
    let mut segments = Vec::new();
    for contour in &outline.contours {
        flatten_contour(contour, scale, subpixel_x, &mut segments);
    }
    coverage_bitmap(&segments)
}

// the outline stroked at a device width, as the union of a quad along every flattened edge
// and a disc at every joint
pub fn rasterize_stroke(
    outline: &Outline,
    scale: f32,
    subpixel_x: f32,
    width: f32,
) -> Option<GlyphBitmap> {
    let mut path = Vec::new();
    for contour in &outline.contours {
        flatten_contour(contour, scale, subpixel_x, &mut path);
    }
    let half = width / 2.0;
    let mut segments = Vec::new();
    for &(from, to) in &path {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let length = dx.hypot(dy);
        if length > f32::EPSILON {
            let normal = (-dy / length * half, dx / length * half);
            push_polygon(
                &mut segments,
                &[
                    (from.0 + normal.0, from.1 + normal.1),
                    (to.0 + normal.0, to.1 + normal.1),
                    (to.0 - normal.0, to.1 - normal.1),
                    (from.0 - normal.0, from.1 - normal.1),
                ],
            );
        }
        let disc = (0..8)
            .map(|step| {
                let angle = step as f32 * std::f32::consts::FRAC_PI_4;
                (to.0 + half * angle.cos(), to.1 + half * angle.sin())
            })
            .collect::<Vec<_>>();
        push_polygon(&mut segments, &disc);
    }
    coverage_bitmap(&segments)
}

// how far a synthetic bold moves each edge out, as skia thickens text: from a 48th of the size
// at 9px and below to a 64th at 36px and above
fn bold_growth(size: f32) -> f32 {
    let along = ((size - 9.0) / 27.0).clamp(0.0, 1.0);
    size * (1.0 / 48.0 + along * (1.0 / 64.0 - 1.0 / 48.0))
}

// the outline with every edge moved outwards, meeting in miters except at the sharpest corners
fn rasterize_bold(
    outline: &Outline,
    scale: f32,
    subpixel_x: f32,
    growth: f32,
) -> Option<GlyphBitmap> {
    let contours: Vec<Vec<Segment>> = outline
        .contours
        .iter()
        .map(|contour| {
            let mut path = Vec::new();
            flatten_contour(contour, scale, subpixel_x, &mut path);
            path.retain(|(from, to)| from != to);
            path
        })
        .collect();
    // a hole winds against the contour around it, so one side is outwards for both
    let area: f32 = contours
        .iter()
        .flatten()
        .map(|(from, to)| from.0 * to.1 - to.0 * from.1)
        .sum();
    let growth = growth.copysign(area);
    let mut segments = Vec::new();
    for contour in &contours {
        let normals: Vec<(f32, f32)> = contour
            .iter()
            .map(|(from, to)| {
                let (dx, dy) = (to.0 - from.0, to.1 - from.1);
                let length = dx.hypot(dy);
                (dy / length, -dx / length)
            })
            .collect();
        let mut points = Vec::with_capacity(contour.len());
        for (index, &(corner, _)) in contour.iter().enumerate() {
            let before = normals[(index + normals.len() - 1) % normals.len()];
            let after = normals[index];
            let spread = 1.0 + before.0 * after.0 + before.1 * after.1;
            let moved =
                |normal: (f32, f32), by: f32| (corner.0 + normal.0 * by, corner.1 + normal.1 * by);
            // a miter reaches 4 times the growth where the spread is an eighth
            if spread >= 0.125 {
                let middle = (before.0 + after.0, before.1 + after.1);
                points.push(moved(middle, growth / spread));
            } else {
                points.extend([moved(before, growth), moved(after, growth)]);
            }
        }
        let next = points.iter().copied().cycle().skip(1);
        segments.extend(points.iter().copied().zip(next));
    }
    coverage_bitmap(&segments)
}

// winds every polygon the same way, so where they overlap their coverage adds up instead of
// cancelling
pub(crate) fn push_polygon(segments: &mut Vec<Segment>, points: &[(f32, f32)]) {
    if points.is_empty() {
        return;
    }
    let edges = || {
        let next = points[1..].iter().chain(&points[..1]);
        points.iter().copied().zip(next.copied())
    };
    let area: f32 = edges()
        .map(|(from, to)| from.0 * to.1 - to.0 * from.1)
        .sum();
    segments.extend(edges().map(|edge| if area < 0.0 { (edge.1, edge.0) } else { edge }));
}

fn coverage_bitmap(segments: &[Segment]) -> Option<GlyphBitmap> {
    let mut minimum = (f32::MAX, f32::MAX);
    let mut maximum = (f32::MIN, f32::MIN);
    if segments.is_empty() {
        return None;
    }
    for segment in segments {
        for point in [segment.0, segment.1] {
            minimum.0 = minimum.0.min(point.0);
            minimum.1 = minimum.1.min(point.1);
            maximum.0 = maximum.0.max(point.0);
            maximum.1 = maximum.1.max(point.1);
        }
    }
    let left = minimum.0.floor();
    let top = minimum.1.floor();
    let width = ((maximum.0.ceil() - left).max(1.0) as usize).saturating_add(1);
    let height = ((maximum.1.ceil() - top).max(1.0) as usize).saturating_add(1);
    if width.saturating_mul(height) > MAX_GLYPH_PIXELS {
        return None;
    }
    Some(GlyphBitmap {
        left: left as i32,
        top: top as i32,
        width,
        height,
        coverage: coverage_grid(segments, (left, top), width, height, false),
        subpixels: false,
    })
}

// coverage of the closed edges over a grid whose top left pixel sits at `origin`; edges may
// reach past the grid, and the part of an edge left of it still winds the pixels to its right
pub(crate) fn coverage_grid(
    segments: &[Segment],
    origin: (f32, f32),
    width: usize,
    height: usize,
    even_odd: bool,
) -> Vec<u8> {
    let mut grid = GRID.take();
    grid.fit(width, height);
    let mut accumulate = |from: (f32, f32), to: (f32, f32)| {
        accumulate_segment(&mut grid, width, height, from, to);
    };
    for segment in segments {
        let from = (segment.0.0 - origin.0, segment.0.1 - origin.1);
        let to = (segment.1.0 - origin.0, segment.1.1 - origin.1);
        if (from.0 < 0.0) != (to.0 < 0.0) {
            let t = from.0 / (from.0 - to.0);
            let crossing = (0.0, from.1 + (to.1 - from.1) * t);
            accumulate((from.0.max(0.0), from.1), crossing);
            accumulate(crossing, (to.0.max(0.0), to.1));
        } else {
            accumulate((from.0.max(0.0), from.1), (to.0.max(0.0), to.1));
        }
    }
    // the winding only changes at a touched cell, so the cells up to the next one share a value
    let mut coverage = vec![0_u8; width * height];
    for (row, values) in coverage.chunks_exact_mut(width).enumerate() {
        let area = &mut grid.area[row * width..][..width];
        let touched = &mut grid.touched[row * grid.words..][..grid.words];
        let mut accumulator = 0.0_f32;
        let (mut value, mut start) = (0_u8, 0);
        for (word, bits) in touched.iter_mut().enumerate() {
            let mut left = std::mem::take(bits);
            while left != 0 {
                let column = word * 64 + left.trailing_zeros() as usize;
                left &= left - 1;
                if value != 0 {
                    values[start..column].fill(value);
                }
                accumulator += std::mem::take(&mut area[column]);
                let winding = if even_odd {
                    let folded = accumulator.abs() % 2.0;
                    if folded > 1.0 { 2.0 - folded } else { folded }
                } else {
                    accumulator.abs().min(1.0)
                };
                value = nearest(winding * 255.0) as u8;
                start = column;
            }
        }
        if value != 0 {
            values[start..].fill(value);
        }
    }
    if grid.area.len() <= MAX_KEPT_CELLS {
        GRID.set(grid);
    }
    coverage
}

const MAX_KEPT_CELLS: usize = 1 << 20;

// the signed area edges leave in each cell, and a bit for each cell they touch; all clear
// between uses, so a shape costs what its edges touch rather than its whole box
#[derive(Default)]
struct Grid {
    area: Vec<f32>,
    touched: Vec<u64>,
    words: usize,
}

thread_local! {
    static GRID: std::cell::Cell<Grid> = std::cell::Cell::default();
}

impl Grid {
    fn fit(&mut self, width: usize, height: usize) {
        self.words = width.div_ceil(64);
        if self.area.len() < width * height {
            self.area = vec![0.0; width * height];
        }
        if self.touched.len() < self.words * height {
            self.touched = vec![0; self.words * height];
        }
    }

    fn add(&mut self, width: usize, row: usize, column: usize, amount: f32) {
        self.area[row * width + column] += amount;
        self.touched[row * self.words + column / 64] |= 1 << (column % 64);
    }
}

// f32::floor and f32::round are library calls on the baseline processor; these give the same
// values without one
pub(crate) fn floor(value: f32) -> f32 {
    const WHOLE_FROM: f32 = 8_388_608.0;
    if value.abs() < WHOLE_FROM {
        let whole = value as i32 as f32;
        if whole > value { whole - 1.0 } else { whole }
    } else {
        value
    }
}

// a value that is not negative rounded to the nearest whole number, halves up
pub(crate) fn nearest(value: f32) -> u32 {
    let whole = value as u32;
    whole + u32::from(value - whole as f32 >= 0.5)
}

pub(crate) type Segment = ((f32, f32), (f32, f32));

// a glyph's outline as straight edges at a size, its origin on the baseline and rows
// growing downwards, for drawing it under a transform a glyph bitmap cannot take
pub(crate) fn glyph_edges(face: &FontFace, glyph: u16, size: f32) -> Vec<Segment> {
    let mut edges = Vec::new();
    if let Some(outline) = face.outline(glyph) {
        let scale = size / face.units_per_em();
        for contour in &outline.contours {
            flatten_contour(contour, scale, 0.0, &mut edges);
        }
    }
    edges
}

fn flatten_contour(
    contour: &[OutlinePoint],
    scale: f32,
    subpixel_x: f32,
    segments: &mut Vec<Segment>,
) {
    let points = resolve_implied_points(contour);
    if points.len() < 2 {
        return;
    }
    // font units grow upwards, device rows grow downwards
    let place = |point: &OutlinePoint| (point.x * scale + subpixel_x, -point.y * scale);
    let mut index = 0;
    let start = points[0];
    let mut current = place(&start);
    while index < points.len() {
        let point = points[(index + 1) % points.len()];
        if point.on_curve {
            let next = place(&point);
            segments.push((current, next));
            current = next;
            index += 1;
            continue;
        }
        let after = points[(index + 2) % points.len()];
        let control = place(&point);
        let next = place(&after);
        flatten_quadratic(current, control, next, segments);
        current = next;
        index += 2;
    }
    let first = place(&start);
    if current != first {
        segments.push((current, first));
    }
}

pub(crate) fn resolve_implied_points(contour: &[OutlinePoint]) -> Vec<OutlinePoint> {
    if contour.is_empty() {
        return Vec::new();
    }
    let mut points = Vec::with_capacity(contour.len() + 2);
    // truetype contours may start off curve, so rotate to an on-curve point first
    let start = contour
        .iter()
        .position(|point| point.on_curve)
        .unwrap_or_default();
    let ordered: Vec<OutlinePoint> = contour[start..]
        .iter()
        .chain(contour[..start].iter())
        .copied()
        .collect();
    if !ordered[0].on_curve {
        let last = ordered[ordered.len() - 1];
        points.push(OutlinePoint {
            x: (ordered[0].x + last.x) / 2.0,
            y: (ordered[0].y + last.y) / 2.0,
            on_curve: true,
        });
    }
    for (index, point) in ordered.iter().enumerate() {
        if index > 0 {
            let previous = ordered[index - 1];
            if !previous.on_curve && !point.on_curve {
                points.push(OutlinePoint {
                    x: (previous.x + point.x) / 2.0,
                    y: (previous.y + point.y) / 2.0,
                    on_curve: true,
                });
            }
        }
        points.push(*point);
    }
    points
}

fn flatten_quadratic(
    from: (f32, f32),
    control: (f32, f32),
    to: (f32, f32),
    segments: &mut Vec<Segment>,
) {
    // freetype's smooth rasterizer splits the arc into equal steps, doubling them until each
    // step bends by at most a quarter pixel, so curves cover the area its bitmaps do
    let mut bend = (from.0 + to.0 - 2.0 * control.0)
        .abs()
        .max((from.1 + to.1 - 2.0 * control.1).abs());
    let mut steps = 1;
    while bend > 0.25 && steps < 1 << 16 {
        bend /= 4.0;
        steps *= 2;
    }
    let mut previous = from;
    for step in 1..=steps {
        let t = step as f32 / steps as f32;
        let inverse = 1.0 - t;
        let point = (
            inverse * inverse * from.0 + 2.0 * inverse * t * control.0 + t * t * to.0,
            inverse * inverse * from.1 + 2.0 * inverse * t * control.1 + t * t * to.1,
        );
        segments.push((previous, point));
        previous = point;
    }
}

fn accumulate_segment(
    grid: &mut Grid,
    width: usize,
    height: usize,
    from: (f32, f32),
    to: (f32, f32),
) {
    if (from.1 - to.1).abs() < f32::EPSILON {
        return;
    }
    let (direction, top, bottom) = if from.1 < to.1 {
        (1.0_f32, from, to)
    } else {
        (-1.0_f32, to, from)
    };
    let (across, down) = (bottom.0 - top.0, bottom.1 - top.1);
    // most lines come cut into quarters of a row, which need no slope
    if down == 0.25 && top.1 >= 0.0 {
        let row = top.1 as i32;
        if bottom.1 <= (row + 1) as f32 {
            if (row as usize) < height {
                cross_row(
                    grid,
                    width,
                    row as usize,
                    down,
                    (top.0, top.0 + across),
                    direction,
                );
            }
            return;
        }
    }
    let slope = across / down;
    // conversion to an integer drops the fraction and takes what is below zero to zero
    let first_row = top.1 as usize;
    let end = bottom.1.min(height as f32);
    let last_row = end as usize + usize::from(end > end as usize as f32);
    for row in first_row..last_row {
        let row_top = (row as f32).max(top.1);
        let row_bottom = ((row + 1) as f32).min(bottom.1);
        let height_in_row = row_bottom - row_top;
        if height_in_row <= 0.0 {
            continue;
        }
        let x_start = top.0 + (row_top - top.1) * slope;
        let x_end = top.0 + (row_bottom - top.1) * slope;
        cross_row(grid, width, row, height_in_row, (x_start, x_end), direction);
    }
}

// the part of a line within one row, `height` of it from top to bottom
#[inline]
fn cross_row(
    grid: &mut Grid,
    width: usize,
    row: usize,
    height: f32,
    (x_start, x_end): (f32, f32),
    direction: f32,
) {
    let (left_x, right_x) = if x_start <= x_end {
        (x_start, x_end)
    } else {
        (x_end, x_start)
    };
    let column_of = |x: f32| (x as i32).max(0) as usize;
    let first_column = column_of(left_x);
    if first_column >= width {
        return;
    }
    let last_column = column_of(right_x).min(width - 1);
    if first_column == last_column {
        let center = (left_x + right_x) / 2.0;
        let coverage = (1.0 - (center - first_column as i32 as f32).clamp(0.0, 1.0)) * height;
        grid.add(width, row, first_column, direction * coverage);
        if first_column + 1 < width {
            grid.add(
                width,
                row,
                first_column + 1,
                direction * (height - coverage),
            );
        }
        return;
    }
    let span = right_x - left_x;
    // what a line leaves in a cell it crosses from side to side
    let whole = (1.0 / span).clamp(0.0, 1.0) * height;
    for column in first_column..=last_column {
        if column > first_column && column < last_column {
            let inside = 0.5 * whole;
            grid.add(width, row, column, direction * inside);
            grid.add(width, row, column + 1, direction * (whole - inside));
            continue;
        }
        let start = column as i32 as f32;
        let cell_left = start.max(left_x);
        let cell_right = (start + 1.0).min(right_x);
        let covered = ((cell_right - cell_left) / span).clamp(0.0, 1.0) * height;
        let center = (cell_left + cell_right) / 2.0;
        let inside = (1.0 - (center - start).clamp(0.0, 1.0)) * covered;
        grid.add(width, row, column, direction * inside);
        if column + 1 < width {
            grid.add(width, row, column + 1, direction * (covered - inside));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct GlyphKey {
    face: usize,
    glyph: u16,
    size: u32,
    synthetic_bold: bool,
    synthetic_italic: bool,
    // the pen's fraction of a pixel, in quarters
    quarter: u8,
    // drawn by the platform's text rasterizer
    system: bool,
    // the device width of the outline's stroke, or zero for the filled glyph
    stroke: u32,
}

// shaped runs kept before the cache is emptied
const MAX_SHAPED_RUNS: usize = 16_384;

// a glyph of a shaped run: its face (none for the builtin bitmap face), its pen position
// from the run's start and its advance, in pixels
#[derive(Clone)]
pub(crate) struct RunGlyph {
    pub(crate) cluster: u32,
    pub(crate) rtl: bool,
    pub(crate) face: Option<ChosenFace>,
    pub(crate) glyph: u16,
    pub(crate) x: f32,
    pub(crate) advance: f32,
    // how much smaller than the run it is drawn, as a small capital is
    pub(crate) scale: f32,
}

#[derive(Default)]
pub(crate) struct ShapedRun {
    offsets: Vec<[f32; 3]>,
    pub(crate) glyphs: Vec<RunGlyph>,
    pub(crate) width: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct LineOptions {
    pub(crate) rtl: bool,
    pub(crate) letter_spacing: f32,
    pub(crate) word_spacing: f32,
    pub(crate) split_words: bool,
}

pub(crate) struct Cluster {
    pub(crate) bytes: std::ops::Range<usize>,
    pub(crate) left: f32,
    pub(crate) right: f32,
    pub(crate) rtl: bool,
}

impl ShapedRun {
    pub(crate) fn offset(&self, index: usize, rtl: bool) -> (f32, f32) {
        self.offsets
            .get(index)
            .map_or((0.0, 0.0), |pos| (pos[usize::from(rtl)], pos[2]))
    }

    fn extend(&mut self, part: &Self, first: usize) {
        let start = self.glyphs.len();
        if !part.offsets.is_empty() {
            self.offsets.resize(start, [0.0; 3]);
            self.offsets.extend_from_slice(&part.offsets);
        }
        self.glyphs
            .extend(part.glyphs.iter().cloned().map(|mut glyph| {
                glyph.x += self.width;
                glyph.cluster += first as u32;
                glyph
            }));
        self.width += part.width;
    }

    fn add_spacing(&mut self, first: usize, base: usize, text: &str, options: LineOptions) {
        let glyphs = &mut self.glyphs[first..];
        let mut before = Vec::with_capacity(text.len() + 1);
        let mut start = 0;
        let mut added = 0.0;
        for end in crate::linebreak::grapheme_boundaries(text) {
            let piece = &text[start..end];
            before.extend(piece.chars().map(|_| added));
            let ch = piece.chars().next().unwrap();
            if !crate::shaping::hidden_character(ch)
                && ch != '\u{202f}'
                && !crate::color_glyph::is_variation_selector(ch)
                && !crate::shaping::joins_letters(ch)
            {
                added += options.letter_spacing;
            }
            if matches!(
                ch,
                ' ' | '\u{a0}' | '\u{1361}' | '\u{10100}' | '\u{10101}' | '\u{1039f}' | '\u{1091f}'
            ) {
                added += options.word_spacing;
            }
            start = end;
        }
        before.push(added);
        for i in 0..glyphs.len() {
            let extra = |g: &RunGlyph| before[g.cluster as usize - base];
            let left = extra(&glyphs[i]);
            let right = glyphs.get(i + 1).map_or(added, extra);
            glyphs[i].x += left;
            glyphs[i].advance += right - left;
        }
        self.width += added;
    }

    pub(crate) fn clusters(&self, text: &str, spacing: f32) -> Vec<Cluster> {
        if text.is_ascii()
            && self.glyphs.len() == text.len()
            && self
                .glyphs
                .iter()
                .enumerate()
                .all(|(i, g)| g.cluster as usize == i)
        {
            return self
                .glyphs
                .iter()
                .enumerate()
                .map(|(i, g)| {
                    let left = g.x + i as f32 * spacing;
                    Cluster {
                        bytes: i..i + 1,
                        left,
                        right: left + g.advance + spacing,
                        rtl: g.rtl,
                    }
                })
                .collect();
        }
        let ends = crate::linebreak::grapheme_boundaries(text);
        let mut ids = Vec::with_capacity(text.len());
        let mut pos = 0;
        for (i, &end) in ends.iter().enumerate() {
            ids.extend(text[pos..end].chars().map(|_| i));
            pos = end;
        }
        let mut spans = vec![None; ends.len()];
        for (i, glyph) in self.glyphs.iter().enumerate() {
            let Some(&group) = ids.get(glyph.cluster as usize) else {
                continue;
            };
            let start = glyph.x + i as f32 * spacing;
            let end = start + glyph.advance + spacing;
            let (left, right, _) = spans[group].get_or_insert((start, end, glyph.rtl));
            *left = left.min(start);
            *right = right.max(end);
        }
        let mut clusters = Vec::<Cluster>::with_capacity(ends.len());
        for (end, span) in ends.into_iter().zip(spans) {
            if let Some((left, right, rtl)) = span {
                let start = clusters.last().map_or(0, |group| group.bytes.end);
                clusters.push(Cluster {
                    bytes: start..end,
                    left,
                    right,
                    rtl,
                });
            } else if let Some(group) = clusters.last_mut() {
                group.bytes.end = end;
            }
        }
        if clusters.is_empty() && !text.is_empty() {
            clusters.push(Cluster {
                bytes: 0..text.len(),
                left: 0.0,
                right: 0.0,
                rtl: false,
            });
        }
        clusters
    }
}

type ShapeKey = (String, FontStack, u32, u32, FontStyle, bool);

// font-stretch normal, in hundredths of a percent
pub(crate) const NORMAL_STRETCH: u16 = 10_000;

// the weight, width and slant text asks for, and how it tunes a variable face's axes
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FontStyle {
    pub weight: u16,
    // in hundredths of a percent
    pub stretch: u16,
    pub italic: bool,
    pub variations: FontVariations,
    // the opsz font-optical-sizing auto asks for, the font size in css pixels as f32 bits, or
    // zero when optical sizing is off
    pub optical_size: u32,
    pub features: FontFeatures,
}

impl FontStyle {
    pub const NORMAL: Self = Self {
        weight: 400,
        stretch: NORMAL_STRETCH,
        italic: false,
        variations: FontVariations(0),
        optical_size: 0,
        features: FontFeatures {
            ligatures: 0,
            numeric: 0,
            no_kerning: false,
            settings: FontFeatureSettings(0),
            no_synthesis: 0,
            capitals: Capitals::Normal,
        },
    };

    pub fn is_bold(self) -> bool {
        self.weight >= 600
    }
}

impl Default for FontStyle {
    fn default() -> Self {
        Self::NORMAL
    }
}

// a css font-family list, interned so inherited style values stay copyable
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FontStack(u32);

const MAX_FONT_STACKS: usize = 256;

thread_local! {
    static FONT_STACKS: RefCell<FontStackTable> = RefCell::new(FontStackTable::default());
}

#[derive(Default)]
struct FontStackTable {
    families: Vec<Rc<[String]>>,
    names: Vec<Rc<[String]>>,
    ids: HashMap<String, FontStack>,
}

const GENERIC_FAMILIES: [&str; 13] = [
    "serif",
    "sans-serif",
    "monospace",
    "cursive",
    "fantasy",
    "system-ui",
    "math",
    "emoji",
    "fangsong",
    "ui-serif",
    "ui-sans-serif",
    "ui-monospace",
    "ui-rounded",
];

// the next character of a name or string, with a css escape read as the character it stands for
pub(crate) fn unescaped(
    first: char,
    rest: &mut std::iter::Peekable<std::str::Chars>,
) -> Option<char> {
    if first != '\\' {
        return Some(first);
    }
    let mut code = 0u32;
    let mut digits = 0;
    while digits < 6
        && let Some(digit) = rest.peek().and_then(|c| c.to_digit(16))
    {
        code = code * 16 + digit;
        digits += 1;
        rest.next();
    }
    if digits == 0 {
        return rest.next();
    }
    rest.next_if(|c| c.is_whitespace());
    Some(
        char::from_u32(code)
            .filter(|&c| c != '\0')
            .unwrap_or('\u{FFFD}'),
    )
}

// each family of a font-family list, unescaped, with the text chrome serializes it as: a generic
// family bare and lowercase, any other name bare when it reads back as one identifier that is not a
// generic or css-wide keyword, and quoted otherwise
fn font_families(source: &str) -> Vec<(String, String)> {
    let mut families = Vec::new();
    let mut chars = source.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let Some(&first) = chars.peek() else {
            break;
        };
        let mut name = String::new();
        let quote = matches!(first, '"' | '\'').then_some(first);
        if quote.is_some() {
            chars.next();
        }
        let mut space = false;
        while let Some(c) = chars.next() {
            match quote {
                Some(quote) if c == quote => break,
                None if c == ',' => break,
                None if c.is_whitespace() => space = !name.is_empty(),
                _ => {
                    if space {
                        name.push(' ');
                        space = false;
                    }
                    name.extend(unescaped(c, &mut chars));
                }
            }
        }
        if quote.is_some() {
            while chars.next().is_some_and(|c| c != ',') {}
        }
        let lower = name.to_ascii_lowercase();
        if quote.is_none() && GENERIC_FAMILIES.contains(&lower.as_str()) {
            families.push((lower.clone(), lower));
            continue;
        }
        let ident = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii();
        let body = name.strip_prefix('-').unwrap_or(&name);
        let bare = body.starts_with(|c: char| ident(c) && !c.is_ascii_digit())
            && name.chars().all(ident)
            && !GENERIC_FAMILIES.contains(&lower.as_str())
            && !matches!(
                lower.as_str(),
                "inherit" | "initial" | "unset" | "revert" | "revert-layer" | "default"
            );
        if bare {
            families.push((name.clone(), name));
        } else if !name.is_empty() {
            let text = format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""));
            families.push((name, text));
        }
    }
    families
}

// the family an @font-face rule names
pub(crate) fn first_family(source: &str) -> Option<String> {
    font_families(source)
        .into_iter()
        .next()
        .map(|(name, _)| name)
        .filter(|name| !name.is_empty())
}

// a font-family list as chrome serializes it, for the value script reads back
pub fn font_family_text(source: &str) -> String {
    font_families(source)
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn intern_font_stack(source: &str) -> FontStack {
    let (families, names): (Vec<String>, Vec<String>) = font_families(source)
        .into_iter()
        .map(|(name, text)| (name.to_ascii_lowercase(), text))
        .unzip();
    if families.is_empty() {
        return FontStack::default();
    }
    let key = names.join(",").to_ascii_lowercase();
    FONT_STACKS.with(|table| {
        let mut table = table.borrow_mut();
        if let Some(stack) = table.ids.get(&key) {
            return *stack;
        }
        if table.families.len() >= MAX_FONT_STACKS {
            return FontStack::default();
        }
        let stack = FontStack(table.families.len() as u32 + 1);
        table.families.push(families.into());
        table.names.push(names.into());
        table.ids.insert(key, stack);
        stack
    })
}

pub fn font_stack_families(stack: FontStack) -> Option<Rc<[String]>> {
    if stack.0 == 0 {
        return None;
    }
    FONT_STACKS.with(|table| table.borrow().families.get(stack.0 as usize - 1).cloned())
}

// the family names as first authored and serialized, for getComputedStyle, which keeps their case
pub fn font_stack_names(stack: FontStack) -> Option<Rc<[String]>> {
    if stack.0 == 0 {
        return None;
    }
    FONT_STACKS.with(|table| table.borrow().names.get(stack.0 as usize - 1).cloned())
}

// a font-variation-settings list, interned like font stacks; the default is normal
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FontVariations(u32);

type AxisSettings = Rc<[([u8; 4], f32)]>;

const MAX_TAG_SETTINGS: usize = 64;

thread_local! {
    // the tag and value lists of font-variation-settings and font-feature-settings
    static TAG_LISTS: RefCell<(Vec<AxisSettings>, HashMap<String, u32>)> = RefCell::default();
}

// a list of quoted four letter tags, each followed by what value_of reads as its value, interned
// as a nonzero id
fn parse_tag_list(value: &str, value_of: impl Fn(&str) -> Option<f32>) -> Option<u32> {
    let settings = value
        .split(',')
        .take(MAX_TAG_SETTINGS + 1)
        .map(|setting| {
            let setting = setting.trim();
            let quote = setting
                .chars()
                .next()
                .filter(|&quote| quote == '"' || quote == '\'')?;
            let (tag, rest) = setting[1..].split_once(quote)?;
            let tag: [u8; 4] = tag.as_bytes().try_into().ok()?;
            let number = value_of(rest.trim())?;
            (tag.iter().all(|byte| (0x20..=0x7E).contains(byte))).then_some((tag, number))
        })
        .collect::<Option<Vec<_>>>()?;
    if settings.len() > MAX_TAG_SETTINGS {
        return None;
    }
    let key = settings
        .iter()
        .map(|(tag, number)| format!("{}={number}", String::from_utf8_lossy(tag)))
        .collect::<Vec<_>>()
        .join(",");
    TAG_LISTS.with(|table| {
        let (lists, ids) = &mut *table.borrow_mut();
        if let Some(id) = ids.get(&key) {
            return Some(*id);
        }
        if lists.len() >= MAX_FONT_STACKS {
            return None;
        }
        lists.push(settings.into());
        let id = lists.len() as u32;
        ids.insert(key, id);
        Some(id)
    })
}

fn tag_list(id: u32) -> AxisSettings {
    if id == 0 {
        return Rc::from([]);
    }
    TAG_LISTS.with(|table| {
        table
            .borrow()
            .0
            .get(id as usize - 1)
            .cloned()
            .unwrap_or_else(|| Rc::from([]))
    })
}

// font-variation-settings: normal, or a list of quoted four letter axis tags and values
pub(crate) fn parse_font_variations(value: &str) -> Option<FontVariations> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("normal") {
        return Some(FontVariations::default());
    }
    parse_tag_list(value, |number| {
        number
            .parse::<f32>()
            .ok()
            .filter(|number| number.is_finite())
    })
    .map(FontVariations)
}

fn font_variation_values(variations: FontVariations) -> AxisSettings {
    tag_list(variations.0)
}

// the font-variant-ligatures, font-variant-numeric, font-kerning and font-feature-settings text
// asks for, each inheriting on its own; the default is normal for all four
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FontFeatures {
    // a bit per LIGATURE_KEYWORDS entry
    pub ligatures: u8,
    // a bit per NUMERIC_KEYWORDS entry
    pub numeric: u8,
    // font-kerning none
    pub no_kerning: bool,
    pub settings: FontFeatureSettings,
    // a bit per SYNTHESIS_KEYWORDS entry that font-synthesis turns off
    pub no_synthesis: u8,
    pub capitals: Capitals,
}

// which letters font-variant-caps draws as small capitals
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Capitals {
    #[default]
    Normal,
    Small,
    AllSmall,
}

pub(crate) fn parse_variant_caps(value: &str) -> Option<Capitals> {
    Some(match value.trim().to_ascii_lowercase().as_str() {
        "normal" | "unicase" | "titling-caps" => Capitals::Normal,
        "small-caps" | "petite-caps" => Capitals::Small,
        "all-small-caps" | "all-petite-caps" => Capitals::AllSmall,
        _ => return None,
    })
}

pub(crate) const SYNTHESIS_KEYWORDS: [&str; 3] = ["weight", "style", "small-caps"];

// the font-synthesis kinds turned off, or none for an invalid value
pub(crate) fn parse_font_synthesis(value: &str) -> Option<u8> {
    let value = value.trim().to_ascii_lowercase();
    if value == "none" {
        return Some(0b111);
    }
    let mut on = 0u8;
    for word in value.split_ascii_whitespace() {
        let bit = 1 << SYNTHESIS_KEYWORDS.iter().position(|&kind| kind == word)?;
        if on & bit != 0 {
            return None;
        }
        on |= bit;
    }
    (on != 0).then_some(0b111 & !on)
}

// a font-feature-settings list, interned with the variation settings; the default is normal
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FontFeatureSettings(u32);

// a keyword, the group it excludes the rest of, and the features it turns on, or off for no-
type FeatureKeyword = (&'static str, u8, &'static [[u8; 4]]);

const LIGATURE_KEYWORDS: [FeatureKeyword; 8] = [
    ("common-ligatures", 0, &[*b"liga", *b"clig"]),
    ("no-common-ligatures", 0, &[*b"liga", *b"clig"]),
    ("discretionary-ligatures", 1, &[*b"dlig"]),
    ("no-discretionary-ligatures", 1, &[*b"dlig"]),
    ("historical-ligatures", 2, &[*b"hlig"]),
    ("no-historical-ligatures", 2, &[*b"hlig"]),
    ("contextual", 3, &[*b"calt"]),
    ("no-contextual", 3, &[*b"calt"]),
];

const NUMERIC_KEYWORDS: [FeatureKeyword; 8] = [
    ("lining-nums", 0, &[*b"lnum"]),
    ("oldstyle-nums", 0, &[*b"onum"]),
    ("proportional-nums", 1, &[*b"pnum"]),
    ("tabular-nums", 1, &[*b"tnum"]),
    ("diagonal-fractions", 2, &[*b"frac"]),
    ("stacked-fractions", 2, &[*b"afrc"]),
    ("ordinal", 3, &[*b"ordn"]),
    ("slashed-zero", 4, &[*b"zero"]),
];

// space separated keywords, at most one from each group, as a bit per keyword
fn parse_feature_keywords(value: &str, keywords: &[FeatureKeyword]) -> Option<u8> {
    let (mut bits, mut groups) = (0_u8, 0_u8);
    for word in value.split_ascii_whitespace() {
        let index = keywords
            .iter()
            .position(|(keyword, _, _)| word.eq_ignore_ascii_case(keyword))?;
        let group = 1 << keywords[index].1;
        if groups & group != 0 {
            return None;
        }
        groups |= group;
        bits |= 1 << index;
    }
    (groups != 0).then_some(bits)
}

pub(crate) fn parse_variant_ligatures(value: &str) -> Option<u8> {
    match value.trim().to_ascii_lowercase().as_str() {
        "normal" => Some(0),
        // every no- keyword
        "none" => Some(0b1010_1010),
        words => parse_feature_keywords(words, &LIGATURE_KEYWORDS),
    }
}

pub(crate) fn parse_variant_numeric(value: &str) -> Option<u8> {
    if value.trim().eq_ignore_ascii_case("normal") {
        return Some(0);
    }
    parse_feature_keywords(value, &NUMERIC_KEYWORDS)
}

// font-feature-settings: normal, or quoted tags each with on, off, a whole number or nothing
// for on
pub(crate) fn parse_feature_settings(value: &str) -> Option<FontFeatureSettings> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("normal") {
        return Some(FontFeatureSettings::default());
    }
    parse_tag_list(value, |setting| {
        if setting.is_empty() || setting.eq_ignore_ascii_case("on") {
            Some(1.0)
        } else if setting.eq_ignore_ascii_case("off") {
            Some(0.0)
        } else {
            setting.parse::<u32>().ok().map(|number| number as f32)
        }
    })
    .map(FontFeatureSettings)
}

impl FontFeatureSettings {
    fn tags(self) -> Vec<([u8; 4], u32)> {
        tag_list(self.0)
            .iter()
            .map(|&(tag, value)| (tag, value as u32))
            .collect()
    }
}

impl FontFeatures {
    #[inline]
    fn has_no_overrides(self, ligatures: bool) -> bool {
        ligatures
            && self.ligatures == 0
            && self.numeric == 0
            && !self.no_kerning
            && self.settings == FontFeatureSettings::default()
            && self.capitals == Capitals::Normal
    }

    // the features to set over a font's defaults, zero for off, later ones winning: the variant
    // properties and font-kerning, then letter spacing's ban on ligatures, then
    // font-feature-settings, the order css fonts 4 gives them
    pub(crate) fn overrides(self, ligatures: bool) -> Vec<([u8; 4], u32)> {
        let keywords = |bits: u8, keywords: &'static [FeatureKeyword]| {
            keywords
                .iter()
                .enumerate()
                .filter(move |(index, _)| bits & (1 << index) != 0)
                .flat_map(|(_, (keyword, _, tags))| {
                    tags.iter()
                        .map(|tag| (*tag, u32::from(!keyword.starts_with("no-"))))
                })
        };
        let mut overrides = keywords(self.ligatures, &LIGATURE_KEYWORDS)
            .chain(keywords(self.numeric, &NUMERIC_KEYWORDS))
            .collect::<Vec<_>>();
        if self.no_kerning {
            overrides.push((*b"kern", 0));
        }
        // chromium also keeps discretionary and historical ligatures off under letter spacing
        if !ligatures {
            overrides
                .extend([*b"liga", *b"clig", *b"calt", *b"dlig", *b"hlig"].map(|tag| (tag, 0)));
        }
        overrides.extend(self.settings.tags());
        overrides
    }
}

// the host owns font discovery, the engine only asks for a family by name and style
pub trait FontSource {
    fn face(&self, family: &str, style: FontStyle) -> Option<Rc<FontFace>>;

    // the one installed face whose full or postscript name an @font-face local() gives
    fn local(&self, _name: &str) -> Option<Rc<FontFace>> {
        None
    }

    // a face that can draw a character none of the requested families have
    fn fallback(&self, _character: char, _style: FontStyle) -> Option<Rc<FontFace>> {
        None
    }

    // the platform's colour emoji face
    fn emoji(&self, _style: FontStyle) -> Option<Rc<FontFace>> {
        None
    }
}

struct SingleFaceSource {
    regular: Rc<FontFace>,
    bold: Option<Rc<FontFace>>,
}

impl FontSource for SingleFaceSource {
    fn face(&self, _family: &str, style: FontStyle) -> Option<Rc<FontFace>> {
        if style.is_bold() {
            return self.bold.clone().or_else(|| Some(self.regular.clone()));
        }
        Some(self.regular.clone())
    }
}

pub(crate) type WebFontFetcher = Rc<dyn Fn(&str) -> Option<Vec<u8>>>;

pub(crate) type WebFontSender = Rc<dyn Fn(&str) -> Option<Rc<WebFontRequest>>>;

// faces may share a download while applying different metric overrides
pub(crate) struct WebFontRequest {
    pub(crate) pending: Box<dyn Fn() -> bool>,
    pub(crate) body: std::cell::OnceCell<Option<Vec<u8>>>,
}

impl WebFontRequest {
    pub(crate) fn read(self: Rc<Self>, fetch: impl FnOnce() -> Option<Vec<u8>>) -> Option<Vec<u8>> {
        match Rc::try_unwrap(self) {
            Ok(last) => last.body.into_inner().unwrap_or_else(fetch),
            Err(shared) => shared.body.get_or_init(fetch).clone(),
        }
    }
}

type WebFontLoader = dyn Fn(Option<&WebFontSender>) -> Poll<Option<Rc<FontFace>>>;

// what text is like until its font is here, as font-display asks
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum FontDisplay {
    // not to be seen for up to three seconds
    #[default]
    Block,
    Swap,
    // not to be seen for a moment, and set in the font only where that comes soon
    Fallback,
    Optional,
}

impl FontDisplay {
    pub(crate) fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "swap" => Self::Swap,
            "fallback" => Self::Fallback,
            "optional" => Self::Optional,
            _ => Self::Block,
        }
    }

    // how long text waits for the font unseen, and how long the font may take to be used at all
    fn patience(self) -> (Duration, Duration) {
        let (moment, long) = (Duration::from_millis(100), Duration::from_secs(3));
        match self {
            Self::Block => (long, Duration::MAX),
            Self::Swap => (Duration::ZERO, Duration::MAX),
            Self::Fallback => (moment, moment + long),
            // that goes by the frames drawn
            Self::Optional => (Duration::ZERO, Duration::MAX),
        }
    }
}

thread_local! {
    // until when some text may wait for its font unseen, so drawing asks only then
    static UNSEEN_UNTIL: Cell<Option<Instant>> = const { Cell::new(None) };
    static FRAMES_DRAWN: Cell<u64> = const { Cell::new(0) };
}

// text that has been drawn without a font that is optional stays without it
pub(crate) fn note_frame_drawn() {
    FRAMES_DRAWN.set(FRAMES_DRAWN.get() + 1);
}

// where the bytes of an @font-face rule come from
pub(crate) struct WebFontSource {
    // tells the face apart from others, so a sheet that is read again keeps the ones it loaded
    pub(crate) key: String,
    pub(crate) sender: Option<WebFontSender>,
    pub(crate) loader: Box<WebFontLoader>,
    pub(crate) display: FontDisplay,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FaceStatus {
    Unloaded,
    Loading,
    Loaded,
    Error,
}

pub(crate) struct LazyWebFace {
    source: WebFontSource,
    // text is set without the face until its bytes are here
    waiting: Cell<bool>,
    // when text first asked for it, by the clock and by the frames drawn until then, and whether
    // that text is not to be seen for now
    asked: OnceCell<(Instant, u64)>,
    unseen: Cell<bool>,
    // it took longer than text that is set in another face waits for it
    late: Cell<bool>,
    loaded: OnceCell<Option<Rc<FontFace>>>,
}

impl LazyWebFace {
    // takes the face if it is here, and answers whether text looks otherwise now
    fn poll(&self, wait: bool) -> bool {
        let sender = self.source.sender.as_ref().filter(|_| !wait);
        let (unseen, patience) = self.source.display.patience();
        match (self.source.loader)(sender) {
            Poll::Pending => {
                let now = || (Instant::now(), FRAMES_DRAWN.get());
                let (asked, _) = *self.asked.get_or_init(now);
                if !self.waiting.replace(true) {
                    self.unseen.set(!unseen.is_zero());
                    if self.unseen.get() {
                        let until = UNSEEN_UNTIL.get().max(Some(asked + unseen));
                        UNSEEN_UNTIL.set(until);
                    }
                    return false;
                }
                self.unseen.get() && asked.elapsed() >= unseen && self.unseen.replace(false)
            }
            Poll::Ready(face) => {
                let late = self.asked.get().is_some_and(|(asked, frame)| {
                    let drawn_without = FRAMES_DRAWN.get() > *frame;
                    asked.elapsed() > patience
                        || self.source.display == FontDisplay::Optional && drawn_without
                });
                self.late.set(!wait && late);
                self.waiting.set(false);
                self.unseen.set(false);
                self.loaded.get_or_init(|| face);
                true
            }
        }
    }

    // the face that text is set in
    fn taken(&self) -> Option<Rc<FontFace>> {
        self.loaded.get()?.clone().filter(|_| !self.late.get())
    }
}

#[derive(Clone)]
pub(crate) enum FaceSource {
    Failed,
    Ready(Rc<FontFace>),
    Lazy {
        file: Rc<LazyWebFace>,
        requested: Rc<Cell<bool>>,
    },
}

impl FaceSource {
    pub(crate) fn lazy(source: WebFontSource) -> Self {
        Self::linked(Rc::new(LazyWebFace {
            source,
            waiting: Cell::new(false),
            asked: OnceCell::new(),
            unseen: Cell::new(false),
            late: Cell::new(false),
            loaded: OnceCell::new(),
        }))
    }

    // rules can share a download and still have independent loading states
    fn linked(file: Rc<LazyWebFace>) -> Self {
        Self::Lazy {
            file,
            requested: Rc::new(Cell::new(false)),
        }
    }

    pub(crate) fn status(&self) -> FaceStatus {
        let face = match self {
            Self::Ready(_) => return FaceStatus::Loaded,
            Self::Failed => return FaceStatus::Error,
            Self::Lazy { file, requested } => {
                if !requested.get() {
                    return FaceStatus::Unloaded;
                }
                file
            }
        };
        match face.loaded.get() {
            Some(Some(_)) => FaceStatus::Loaded,
            Some(None) => FaceStatus::Error,
            None if face.waiting.get() => FaceStatus::Loading,
            None => FaceStatus::Unloaded,
        }
    }

    pub(crate) fn resolve(&self) -> Option<Rc<FontFace>> {
        match self {
            Self::Failed => None,
            Self::Ready(face) => Some(face.clone()),
            Self::Lazy {
                file: face,
                requested,
            } => {
                requested.set(true);
                if face.loaded.get().is_none() && !face.waiting.get() {
                    face.poll(false);
                }
                face.taken()
            }
        }
    }

    fn same_source(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Failed, Self::Failed) => true,
            (Self::Ready(left), Self::Ready(right)) => Rc::ptr_eq(left, right),
            (Self::Lazy { file: left, .. }, Self::Lazy { file: right, .. }) => {
                Rc::ptr_eq(left, right)
            }
            _ => false,
        }
    }
}

#[inline]
fn range_contains(ranges: &[(u32, u32)], character: char) -> bool {
    if ranges.is_empty() {
        return true;
    }
    let point = u32::from(character);
    ranges
        .iter()
        .any(|&(first, last)| (first..=last).contains(&point))
}

#[derive(Default)]
pub(crate) struct LoadedFaces(Vec<Rc<LazyWebFace>>);

type PrimaryFace = (Rc<FontFace>, FaceRange);

// the weights, widths and slant a face is used for, all it can draw where none are given
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct FaceRange {
    pub(crate) weights: Option<(u16, u16)>,
    pub(crate) stretch: Option<(u16, u16)>,
    pub(crate) italic: bool,
}

// a face loaded from an @font-face rule, for one family, range of weights and widths, and slant
#[derive(Clone)]
struct WebFace {
    family: String,
    used_for: FaceRange,
    // code point ranges the face is used for, all of them when empty
    ranges: Rc<[(u32, u32)]>,
    source: FaceSource,
}

// the web fonts of a page that is not shown
pub(crate) struct WebFaces(Vec<WebFace>);

impl WebFaces {
    // whether bytes of a face are still on their way
    pub(crate) fn awaited(&self) -> bool {
        (self.0.iter()).any(|web| web.source.status() == FaceStatus::Loading)
    }
}

impl WebFace {
    // how far this face is from a style, by width, then slant, then weight. a width with no
    // face takes the nearest narrower one up to normal and the nearest wider one above it, and
    // only then one from the other side
    fn distance(&self, style: FontStyle) -> (bool, u16, bool, u8, u16) {
        let face = match &self.source {
            FaceSource::Failed => None,
            FaceSource::Ready(face) => Some(face),
            FaceSource::Lazy { file, .. } => file.loaded.get().and_then(|loaded| loaded.as_ref()),
        };
        let weights = self.used_for.weights;
        let (light, heavy) = weights
            .or_else(|| Some(face?.weight_range()))
            .unwrap_or((400, 400));
        let stretch = self.used_for.stretch;
        let (narrow, wide) = stretch
            .or_else(|| Some(face?.stretch_range()))
            .unwrap_or((NORMAL_STRETCH, NORMAL_STRETCH));
        let wider = narrow.saturating_sub(style.stretch);
        let narrower = style.stretch.saturating_sub(wide);
        let other_side = if style.stretch <= NORMAL_STRETCH {
            wider
        } else {
            narrower
        };
        let wanted = style.weight;
        let weight = wanted.clamp(light, heavy);
        let preference = match wanted {
            0..400 => u8::from(weight > wanted),
            400..=500 if weight > 500 => 2,
            _ => u8::from(weight < wanted),
        };
        (
            other_side > 0,
            wider.max(narrower),
            self.used_for.italic != style.italic,
            preference,
            weight.abs_diff(wanted),
        )
    }
}

#[derive(Clone)]
enum StackSource {
    Face(FaceSource),
    Installed {
        source: Rc<dyn FontSource>,
        family: String,
        style: FontStyle,
        face: OnceCell<Option<Rc<FontFace>>>,
    },
}

impl StackSource {
    fn resolve(&self, pending: &mut bool) -> Option<Rc<FontFace>> {
        match self {
            Self::Face(FaceSource::Lazy { file, requested }) if *pending => {
                file.loaded.get()?;
                requested.set(true);
                file.taken()
            }
            Self::Face(face) => {
                let ready = face.resolve();
                if ready.is_none() && face.status() == FaceStatus::Loading {
                    *pending = true;
                }
                ready
            }
            Self::Installed {
                source,
                family,
                style,
                face,
            } => face.get_or_init(|| source.face(family, *style)).clone(),
        }
    }

    fn same_source(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Face(a), Self::Face(b)) => a.same_source(b),
            (Self::Installed { family: a, .. }, Self::Installed { family: b, .. }) => a == b,
            _ => false,
        }
    }
}

// a face in a stack, limited to an @font-face unicode-range when it has one
#[derive(Clone)]
struct StackFace {
    source: StackSource,
    ranges: Rc<[(u32, u32)]>,
    used_for: FaceRange,
}

impl StackFace {
    fn covers(&self, character: char, pending: &mut bool) -> Option<Rc<FontFace>> {
        if !range_contains(&self.ranges, character) {
            return None;
        }
        let face = self.source.resolve(pending)?;
        face.has_glyph(character).then_some(face)
    }

    // whether a character this face may draw is not to be seen until the face is here, none
    // where it is up to the next face
    fn hides(&self, character: char) -> Option<bool> {
        if !range_contains(&self.ranges, character) {
            return None;
        }
        match &self.source {
            StackSource::Face(FaceSource::Lazy { file, .. }) if file.waiting.get() => {
                file.unseen.get().then_some(true)
            }
            // no face is sent for just to draw without it
            _ => self.covers(character, &mut true).map(|_| false),
        }
    }
}

// a face with the synthesis it needs to stand in for the style asked for
#[derive(Clone)]
pub(crate) struct ChosenFace {
    pub(crate) face: Rc<FontFace>,
    pub(crate) synthetic_bold: bool,
    pub(crate) synthetic_italic: bool,
}

impl ChosenFace {
    #[cfg(windows)]
    fn directwrite(
        &self,
    ) -> Option<(windows::Win32::Graphics::DirectWrite::IDWriteFontFace, bool)> {
        let native = (self.synthetic_bold || self.synthetic_italic) && self.face.native_styles();
        let face = self.face.directwrite(
            native && self.synthetic_bold,
            native && self.synthetic_italic,
        )?;
        Some((face, !native && self.synthetic_italic))
    }

    fn fitted_metrics(&self, device_size: f32) -> bool {
        self.face.bitmap_metrics(device_size)
            || (device_size > 0.0 && self.synthetic_bold && self.face.native_styles())
    }

    // a variable face draws at the instance the style picks within what it is used for, and a
    // face is taken to be as bold and as slanted as its @font-face rule says it is
    fn new(face: &Rc<FontFace>, style: FontStyle, used_for: FaceRange) -> Self {
        let face = face.instance(style, used_for);
        Self {
            synthetic_bold: style.weight >= 600
                && face.weight() < 600
                && used_for.weights.is_none_or(|(_, heaviest)| heaviest < 600)
                && style.features.no_synthesis & 1 == 0,
            synthetic_italic: style.italic
                && !face.is_italic()
                && !used_for.italic
                && style.features.no_synthesis & 2 == 0,
            face,
        }
    }
}

type FaceList = Rc<[StackFace]>;

// the face each missing character fell back to, by style
type FallbackCache = HashMap<(char, FontStyle), Option<Rc<FontFace>>>;
// colour glyphs by glyph and the text colour their foreground layers take
type ColorGlyphCache = HashMap<(GlyphKey, [u8; 4]), Option<Rc<ColorGlyph>>>;

// the installed families that stand for the generic ones, each the platform's own when empty
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FontFamilies {
    // for text that names no family
    pub standard: String,
    pub serif: String,
    pub sans_serif: String,
    pub monospace: String,
}

impl FontFamilies {
    fn named(&self, generic: &str) -> Option<&str> {
        let family = match generic {
            "serif" => &self.serif,
            "sans-serif" => &self.sans_serif,
            "monospace" => &self.monospace,
            _ => return None,
        };
        (!family.is_empty()).then_some(family.as_str())
    }

    // as a FontSource is asked for them
    fn lowercase(&self) -> Self {
        Self {
            standard: self.standard.to_lowercase(),
            serif: self.serif.to_lowercase(),
            sans_serif: self.sans_serif.to_lowercase(),
            monospace: self.monospace.to_lowercase(),
        }
    }
}

// what text comes to in a set of faces
#[derive(Default)]
pub(crate) struct FontAnswers {
    // whether any web face loads, asked where there are no system faces
    has_usable_web_face: Cell<Option<bool>>,
    // the faces a stack's families supply, in order
    stacks: RefCell<HashMap<(FontStack, FontStyle), FaceList>>,
    primaries: RefCell<HashMap<(FontStack, FontStyle), Option<ChosenFace>>>,
    fallbacks: RefCell<FallbackCache>,
    shaped: RefCell<HashMap<ShapeKey, Rc<ShapedRun>>>,
}

// text metrics and rasterized glyphs for the whole engine, cached per face and size
pub struct FontSet {
    source: Option<Rc<dyn FontSource>>,
    preferred: RefCell<FontFamilies>,
    web_faces: RefCell<Vec<WebFace>>,
    web_font_fetcher: RefCell<Option<WebFontFetcher>>,
    // none where text waits for its faces
    web_font_sender: RefCell<Option<WebFontSender>>,
    // counts the changes to the web faces, which change what text measures
    web_face_changes: Cell<u64>,
    answers: RefCell<Rc<FontAnswers>>,
    // the answers while there are no web faces, shared by a page and the frames in it
    without_web_faces: RefCell<Rc<FontAnswers>>,
    glyphs: RefCell<HashMap<GlyphKey, Option<Rc<GlyphBitmap>>>>,
    color_glyphs: RefCell<ColorGlyphCache>,
    glyph_bounds: RefCell<HashMap<GlyphKey, Option<[f32; 4]>>>,
}

impl Default for FontSet {
    fn default() -> Self {
        Self::builtin()
    }
}

// blink's list, matched against the first family as the page wrote it
const FAMILIES_WITHOUT_AVERAGE: [&str; 34] = [
    "American Typewriter",
    "Arial Hebrew",
    "Chalkboard",
    "Cochin",
    "Corsiva Hebrew",
    "Courier",
    "Euphemia UCAS",
    "Geneva",
    "Gill Sans",
    "Hei",
    "Helvetica",
    "Hoefler Text",
    "InaiMathi",
    "Kai",
    "Lucida Grande",
    "Marker Felt",
    "Monaco",
    "Mshtakan",
    "New Peninim MT",
    "Osaka",
    "Raanana",
    "STHeiti",
    "Symbol",
    "Times",
    "Apple Braille",
    "Apple LiGothic",
    "Apple LiSung",
    "Apple Symbols",
    "AppleGothic",
    "AppleMyungjo",
    "#GungSeo",
    "#HeadLineA",
    "#PCMyungjo",
    "#PilGi",
];

pub(crate) struct FontMetrics {
    face: Option<Rc<FontFace>>,
    size: f32,
}

impl FontMetrics {
    pub(crate) fn em_box(&self) -> (f32, f32) {
        let round = |n: f32| (n * 64.0).round() / 64.0;
        let size = round(self.size);
        let Some(face) = &self.face else {
            return (size, 0.0);
        };
        // canvas uses the typographic split even when line boxes use windows metrics
        let ratio = face
            .tables
            .get(b"OS/2")
            .and_then(|&(start, len)| {
                if len < 72 {
                    return None;
                }
                let up = f32::from(read_i16(&face.data, start + 68).ok()?);
                let down = f32::from(read_i16(&face.data, start + 70).ok()?);
                if up <= 0.0 || down > 0.0 {
                    return None;
                }
                Some(up / (up - down))
            })
            .unwrap_or_else(|| face.ascent / (face.ascent - face.descent).max(1.0));
        let above = round(self.size * ratio);
        (above, size - above)
    }

    pub(crate) fn ascent(&self) -> f32 {
        let size = self.size;

        match &self.face {
            Some(face) => round_to_device(face.ascent(size)),
            None => size,
        }
    }
    pub(crate) fn descent(&self) -> f32 {
        let size = self.size;

        match &self.face {
            Some(face) => face.descent(size),
            None => size * 0.2,
        }
    }
    pub(crate) fn x_height(&self) -> f32 {
        let size = self.size;

        match &self.face {
            Some(face) => face.x_height(size),
            None => size / 2.0,
        }
    }
    pub(crate) fn cap_height(&self) -> f32 {
        let size = self.size;

        match &self.face {
            Some(face) => face.cap_height(size),
            None => size,
        }
    }
    pub(crate) fn content_height(&self) -> f32 {
        let size = self.size;

        match &self.face {
            Some(face) => round_to_device(face.ascent(size)) + round_to_device(face.descent(size)),
            None => size,
        }
    }
    pub(crate) fn line_height(&self) -> f32 {
        let size = self.size;

        match &self.face {
            Some(face) => face.line_height(size),
            None => size * 1.25,
        }
    }
}

impl FontSet {
    // the bitmap fallback keeps deterministic metrics when no font file is supplied
    pub fn builtin() -> Self {
        Self::answering(Rc::default())
    }

    fn answering(answers: Rc<FontAnswers>) -> Self {
        Self {
            source: None,
            preferred: RefCell::default(),
            web_faces: RefCell::default(),
            web_font_fetcher: RefCell::default(),
            web_font_sender: RefCell::default(),
            web_face_changes: Cell::new(0),
            answers: RefCell::new(answers.clone()),
            without_web_faces: RefCell::new(answers),
            glyphs: RefCell::default(),
            color_glyphs: RefCell::default(),
            glyph_bounds: RefCell::default(),
        }
    }

    pub(crate) fn set_web_font_fetcher(&self, fetcher: Option<WebFontFetcher>) {
        *self.web_font_fetcher.borrow_mut() = fetcher;
    }

    pub(crate) fn web_font_fetcher(&self) -> Option<WebFontFetcher> {
        self.web_font_fetcher.borrow().clone()
    }

    pub(crate) fn set_web_font_sender(&self, sender: Option<WebFontSender>) {
        *self.web_font_sender.borrow_mut() = sender;
    }

    pub(crate) fn web_font_sender(&self) -> Option<WebFontSender> {
        self.web_font_sender.borrow().clone()
    }

    // whether text is not to be seen yet, as the face it is to be set in is on its way
    pub(crate) fn hides(&self, text: &str, stack: FontStack, style: FontStyle) -> bool {
        let Some(until) = UNSEEN_UNTIL.get() else {
            return false;
        };
        if Instant::now() >= until {
            UNSEEN_UNTIL.set(None);
            return false;
        }
        let drawn = text.chars().find(|character| !character.is_whitespace());
        drawn.is_some_and(|character| {
            let faces = self.stack_faces(stack, style);
            let hides = faces.iter().find_map(|face| face.hides(character));
            hides.unwrap_or(false)
        })
    }

    // how long until text that waits for its face unseen is shown in another one
    pub(crate) fn shows_in(&self) -> Option<Duration> {
        let faces = self.web_faces.borrow();
        let waits = faces.iter().filter_map(|web| match &web.source {
            FaceSource::Lazy { file, .. } if file.unseen.get() => {
                let (unseen, _) = file.source.display.patience();
                Some(unseen.saturating_sub(file.asked.get()?.0.elapsed()))
            }
            _ => None,
        });
        waits.min()
    }

    // whether text is set without a face whose bytes are on their way
    pub(crate) fn awaits_web_faces(&self) -> bool {
        self.web_faces
            .borrow()
            .iter()
            .any(|web| web.source.status() == FaceStatus::Loading)
    }

    // takes the faces whose bytes have come, or waits for all of them, and answers whether text
    // has to be set again
    pub(crate) fn settle_web_faces<'a>(
        &self,
        wait: bool,
        other: impl Iterator<Item = &'a FaceSource>,
    ) -> bool {
        let mut settled = false;
        let mut poll = |source: &FaceSource| {
            if let FaceSource::Lazy {
                file: face,
                requested,
            } = source
                && requested.get()
                && face.waiting.get()
            {
                settled |= face.poll(wait);
            }
        };
        for web in self.web_faces.borrow().iter() {
            poll(&web.source);
        }
        other.for_each(poll);
        if settled {
            self.forget_answers();
        }
        settled
    }

    // what was answered with the web faces there were before
    fn forget_answers(&self) {
        self.web_face_changes.set(self.web_face_changes.get() + 1);
        *self.answers.borrow_mut() = if self.web_faces.borrow().is_empty() {
            self.without_web_faces.borrow().clone()
        } else {
            Rc::default()
        };
    }

    // sets text in other families where a page leaves the choice to the browser
    pub(crate) fn prefer(&self, families: &FontFamilies) {
        let families = families.lowercase();
        if *self.preferred.borrow() != families {
            *self.preferred.borrow_mut() = families;
            *self.without_web_faces.borrow_mut() = Rc::default();
            self.forget_answers();
        }
    }

    // stands for the faces there are: another once they change
    pub(crate) fn answers(&self) -> Rc<FontAnswers> {
        self.answers.borrow().clone()
    }

    // answers as it did at an earlier moment until the guard goes, for what was laid out then
    // and is painted once more after another face has come
    pub(crate) fn answer_as(&self, answers: Rc<FontAnswers>, changes: u64) -> Earlier<'_> {
        Earlier {
            fonts: self,
            answers: self.answers.replace(answers),
            changes: self.web_face_changes.replace(changes),
        }
    }

    // the same system faces with no page's web fonts, for a page that runs apart
    pub(crate) fn without_web_faces(&self) -> Self {
        Self {
            source: self.source.clone(),
            preferred: self.preferred.clone(),
            ..Self::answering(self.without_web_faces.borrow().clone())
        }
    }

    pub fn from_source(source: Rc<dyn FontSource>) -> Self {
        Self {
            source: Some(source),
            ..Self::builtin()
        }
    }

    pub fn new(regular: Rc<FontFace>, bold: Option<Rc<FontFace>>) -> Self {
        Self::from_source(Rc::new(SingleFaceSource { regular, bold }))
    }

    pub(crate) fn source(&self) -> Option<Rc<dyn FontSource>> {
        self.source.clone()
    }

    pub(crate) fn web_face_changes(&self) -> u64 {
        self.web_face_changes.get()
    }

    pub fn is_builtin(&self) -> bool {
        if self.source.is_some() {
            return false;
        }
        let answers = self.answers();
        if let Some(has_usable) = answers.has_usable_web_face.get() {
            return !has_usable;
        }
        let faces = self.web_faces.borrow();
        if faces.is_empty() {
            answers.has_usable_web_face.set(Some(false));
            return true;
        }
        if faces
            .iter()
            .any(|web| matches!(web.source, FaceSource::Ready(_)))
        {
            answers.has_usable_web_face.set(Some(true));
            return false;
        }
        // prefer a face covering space so unused unicode-range subsets stay unloaded
        let usable = |web: &WebFace| match &web.source {
            FaceSource::Lazy { file, .. } if file.source.sender.is_some() => {
                file.loaded.get().is_some_and(Option::is_some)
            }
            source => source.resolve().is_some(),
        };
        let has_usable = faces
            .iter()
            .filter(|web| range_contains(&web.ranges, ' '))
            .any(usable)
            || faces
                .iter()
                .filter(|web| !range_contains(&web.ranges, ' '))
                .any(usable);
        answers.has_usable_web_face.set(Some(has_usable));
        !has_usable
    }

    // registers a face from an @font-face rule; it is chosen before installed faces
    pub(crate) fn add_web_face(
        &self,
        family: &str,
        used_for: FaceRange,
        ranges: Vec<(u32, u32)>,
        face: Rc<FontFace>,
    ) {
        self.push_web_face(family, used_for, ranges, FaceSource::Ready(face));
    }

    // registers an @font-face rule whose bytes fetch and parse on first matching glyph
    pub(crate) fn add_lazy_web_face(
        &self,
        family: &str,
        used_for: FaceRange,
        ranges: Vec<(u32, u32)>,
        source: WebFontSource,
        loaded: &LoadedFaces,
    ) {
        // rules that differ only in what they are used for share one face
        let known = {
            let faces = self.web_faces.borrow();
            let named = faces.iter().filter_map(|web| match &web.source {
                FaceSource::Lazy { file, .. } => Some(file),
                FaceSource::Ready(_) | FaceSource::Failed => None,
            });
            loaded
                .0
                .iter()
                .chain(named)
                .find(|face| face.source.key == source.key)
                .cloned()
        };
        let source = known.map_or_else(|| FaceSource::lazy(source), FaceSource::linked);
        self.push_web_face(family, used_for, ranges, source);
    }

    pub(crate) fn push_web_face(
        &self,
        family: &str,
        used_for: FaceRange,
        ranges: Vec<(u32, u32)>,
        source: FaceSource,
    ) {
        self.web_faces.borrow_mut().push(WebFace {
            family: family.to_ascii_lowercase(),
            used_for,
            ranges: ranges.into(),
            source,
        });
        self.forget_answers();
    }

    pub(crate) fn set_script_faces(&self, sheet_count: usize, fonts: &[crate::dom::ScriptFont]) {
        let mut faces = self.web_faces.borrow_mut();
        if faces.len() == sheet_count && fonts.is_empty() {
            return;
        }
        faces.truncate(sheet_count);
        faces.extend(fonts.iter().map(|font| WebFace {
            family: font.family.to_ascii_lowercase(),
            used_for: font.used_for,
            ranges: font.ranges.clone().into(),
            source: font.face.clone(),
        }));
        drop(faces);
        self.forget_answers();
    }

    // a sheet edit keeps outstanding requests tied to this page's sender
    pub(crate) fn clear_web_faces(&self) -> LoadedFaces {
        let faces = self.replace_web_faces(Vec::new());
        let sender = self.web_font_sender.borrow();
        LoadedFaces(
            faces
                .into_iter()
                .filter_map(|web| {
                    let FaceSource::Lazy { file: face, .. } = web.source else {
                        return None;
                    };
                    let pending = face.waiting.get()
                        && sender
                            .as_ref()
                            .zip(face.source.sender.as_ref())
                            .is_some_and(|(a, b)| Rc::ptr_eq(a, b));
                    (pending || matches!(face.loaded.get(), Some(Some(_)))).then_some(face)
                })
                .collect(),
        )
    }

    // the faces of the page shown, to give back once it is shown again after another
    pub(crate) fn web_faces(&self) -> WebFaces {
        WebFaces(self.web_faces.borrow().clone())
    }

    pub(crate) fn set_web_faces(&self, faces: WebFaces) {
        self.replace_web_faces(faces.0);
    }

    fn replace_web_faces(&self, faces: Vec<WebFace>) -> Vec<WebFace> {
        let changes = !faces.is_empty() || !self.web_faces.borrow().is_empty();
        let before = self.web_faces.replace(faces);
        if changes {
            self.forget_answers();
            self.glyphs.borrow_mut().clear();
            self.glyph_bounds.borrow_mut().clear();
            self.color_glyphs.borrow_mut().clear();
        }
        before
    }

    // releases shape and rasterized glyph caches that regenerate on demand
    pub(crate) fn trim_caches(&self) {
        {
            let answers = self.answers();
            let mut stacks = answers.stacks.borrow_mut();
            stacks.clear();
            stacks.shrink_to_fit();
        }
        {
            let answers = self.answers();
            let mut shaped = answers.shaped.borrow_mut();
            shaped.clear();
            shaped.shrink_to_fit();
        }
        {
            let mut glyphs = self.glyphs.borrow_mut();
            glyphs.clear();
            glyphs.shrink_to_fit();
        }
        {
            let mut bounds = self.glyph_bounds.borrow_mut();
            bounds.clear();
            bounds.shrink_to_fit();
        }
        {
            let mut cg = self.color_glyphs.borrow_mut();
            cg.clear();
            cg.shrink_to_fit();
        }
    }

    // the average and the widest character a text field is sized by; blink takes the width of a
    // zero for both where it distrusts the average a font states
    pub(crate) fn field_widths(&self, stack: FontStack, style: FontStyle, size: f32) -> (f32, f32) {
        let average = self.measure("x", stack, size, style);
        let Some(face) = self.primary(stack, style) else {
            return (average, average);
        };
        let zero = self.measure("0", stack, size, style);
        let first = font_stack_names(stack).and_then(|names| names.first().cloned());
        if average > zero * 1.7
            || first.is_some_and(|name| FAMILIES_WITHOUT_AVERAGE.contains(&name.as_str()))
        {
            return (zero, zero);
        }
        (
            average.max(round_to_device(average)),
            round_to_device(face.widest_glyph(drawn_size(size))),
        )
    }

    pub fn measure(&self, text: &str, stack: FontStack, size: f32, style: FontStyle) -> f32 {
        if self.source.is_none()
            && self.web_faces.borrow().is_empty()
            && style.features.capitals == Capitals::Normal
        {
            return text.chars().count() as f32 * builtin_advance(size);
        }
        self.shape(text, stack, size, style, true).width
    }

    // the glyphs a run of text draws as, with ligatures when allowed and kerning, positioned in
    // logical order from the run's start
    pub(crate) fn shape_line(
        &self,
        text: &str,
        stack: FontStack,
        size: f32,
        style: FontStyle,
        options: LineOptions,
    ) -> Rc<ShapedRun> {
        self.shape_line_scaled(
            text,
            stack,
            drawn_size(size),
            style,
            options,
            device_scale(),
        )
    }

    pub(crate) fn shape_line_at_size(
        &self,
        text: &str,
        stack: FontStack,
        size: f32,
        style: FontStyle,
        options: LineOptions,
    ) -> Rc<ShapedRun> {
        self.shape_line_scaled(text, stack, size, style, options, 1.0)
    }

    fn shape_line_scaled(
        &self,
        text: &str,
        stack: FontStack,
        size: f32,
        style: FontStyle,
        options: LineOptions,
        scale_factor: f32,
    ) -> Rc<ShapedRun> {
        let shape = |part: &str| {
            self.shape_scaled(
                part,
                stack,
                size,
                style,
                options.letter_spacing == 0.0,
                scale_factor,
            )
        };
        let bidi = crate::dom::text_has_bidi_trigger(text);
        let split = options.split_words && !bidi && text.contains(' ');
        let spaced = options.letter_spacing != 0.0 || options.word_spacing != 0.0;
        if !bidi && !split && !spaced {
            return shape(text);
        }

        let mut line = ShapedRun::default();
        if bidi {
            let (_, levels) = crate::bidi::resolve_levels(text, Some(u8::from(options.rtl)));
            let mut pieces = Vec::new();
            let mut runs = Vec::new();
            let mut start = 0;
            let mut bytes = 0;
            while start < levels.len() {
                let level = levels[start];
                let rtl = level % 2 == 1;
                let mut end = start + 1;
                while end < levels.len() && levels[end] == level {
                    end += 1;
                }
                let count = end - start;
                let byte_end = text[bytes..]
                    .char_indices()
                    .nth(count)
                    .map_or(text.len(), |(i, _)| bytes + i);
                let part = &text[bytes..byte_end];
                let mirrored;
                let logical = if rtl {
                    mirrored = part.chars().map(crate::bidi::mirrored).collect::<String>();
                    &mirrored
                } else {
                    part
                };
                let run = shape(logical);
                let first = line.glyphs.len();
                let previous = line.width;
                line.extend(&run, start);
                if spaced {
                    line.add_spacing(first, start, part, options);
                }
                runs.push(level);
                pieces.push((first..line.glyphs.len(), previous, line.width - previous));
                bytes = byte_end;
                start = end;
            }
            let mut x = 0.0;
            for i in crate::bidi::visual_order(&runs) {
                let (range, left, width) = &pieces[i];
                let rtl = runs[i] % 2 == 1;
                for g in &mut line.glyphs[range.clone()] {
                    g.rtl = rtl;
                    let local = g.x - left;
                    g.x = x + if rtl {
                        width - local - g.advance
                    } else {
                        local
                    };
                }
                x += width;
            }
        } else {
            if split {
                let space = shape(" ");
                let mut start = 0;
                let mut first = 0;
                for (end, _) in text.match_indices(' ') {
                    if end > start {
                        let part = &text[start..end];
                        line.extend(&shape(part), first);
                        first += part.chars().count();
                    }
                    line.extend(&space, first);
                    first += 1;
                    start = end + 1;
                }
                if start < text.len() {
                    line.extend(&shape(&text[start..]), first);
                }
            } else {
                line.extend(&shape(text), 0);
            }
            if spaced {
                line.add_spacing(0, 0, text, options);
            }
        }
        Rc::new(line)
    }

    pub(crate) fn shape(
        &self,
        text: &str,
        stack: FontStack,
        size: f32,
        style: FontStyle,
        ligatures: bool,
    ) -> Rc<ShapedRun> {
        self.shape_scaled(
            text,
            stack,
            drawn_size(size),
            style,
            ligatures,
            device_scale(),
        )
    }

    pub(crate) fn shape_at_size(
        &self,
        text: &str,
        stack: FontStack,
        size: f32,
        style: FontStyle,
        ligatures: bool,
    ) -> Rc<ShapedRun> {
        self.shape_scaled(text, stack, size, style, ligatures, 1.0)
    }

    fn shape_scaled(
        &self,
        text: &str,
        stack: FontStack,
        size: f32,
        style: FontStyle,
        ligatures: bool,
        scale_factor: f32,
    ) -> Rc<ShapedRun> {
        let key = (
            text.to_string(),
            stack,
            size.to_bits(),
            scale_factor.to_bits(),
            style,
            ligatures,
        );
        if let Some(cached) = self.answers.borrow().shaped.borrow().get(&key) {
            return cached.clone();
        }
        if style.features.capitals != Capitals::Normal && style.features.no_synthesis & 0b100 == 0 {
            let run = self.shape_capitals(text, stack, size, style, ligatures, scale_factor);
            return self.keep_shaped(key, run);
        }
        let characters = text.chars().collect::<Vec<_>>();
        let features = if style.features.has_no_overrides(ligatures) {
            Vec::new()
        } else {
            style.features.overrides(ligatures)
        };
        let mut stack_faces: Option<FaceList> = None;
        let mut previous: Option<(usize, FaceRange, ChosenFace)> = None;
        let mut choose = |base: &Rc<FontFace>, used_for: FaceRange| {
            if let Some((id, range, chosen)) = &previous
                && *id == base.cache_id
                && *range == used_for
            {
                return chosen.clone();
            }
            let chosen = ChosenFace::new(base, style, used_for);
            previous = Some((base.cache_id, used_for, chosen.clone()));
            chosen
        };
        let mut faces: Vec<Option<ChosenFace>> = Vec::with_capacity(characters.len());
        for (index, &character) in characters.iter().enumerate() {
            // what goes on with a sequence stays in the run of the character it follows, so the
            // face sees all of it
            let before = index.checked_sub(1).map(|index| characters[index]);
            let face = if before.is_some_and(|it| crate::color_glyph::goes_on(it, character)) {
                faces[index - 1].clone()
            } else {
                let presentation = characters.get(index + 1).copied();
                let emoji = presentation != Some('\u{FE0E}')
                    && (presentation == Some('\u{FE0F}')
                        || crate::color_glyph::prefers_emoji(character));
                emoji
                    .then(|| self.emoji_face(character, style))
                    .flatten()
                    .or_else(|| {
                        let list =
                            stack_faces.get_or_insert_with(|| self.stack_faces(stack, style));
                        self.face_for_in_stack(character, stack, style, list, &mut choose)
                    })
            };
            faces.push(face);
        }
        let mut glyphs = Vec::with_capacity(characters.len());
        let mut offsets = Vec::new();
        let mut x = 0.0;
        let mut start = 0;
        while start < characters.len() {
            let chosen = faces[start].clone();
            // a run of characters the same face draws shapes together
            let mut end = start + 1;
            while end < characters.len() {
                let next = &faces[end];
                let same = match (&chosen, next) {
                    (Some(left), Some(right)) => {
                        Rc::ptr_eq(&left.face, &right.face)
                            && left.synthetic_bold == right.synthetic_bold
                            && left.synthetic_italic == right.synthetic_italic
                    }
                    (None, None) => true,
                    _ => false,
                };
                if !same {
                    break;
                }
                end += 1;
            }
            match chosen {
                Some(chosen) => {
                    let scale = size / chosen.face.units_per_em();
                    // variation selectors only choose the face and take no room
                    let run_chars = &characters[start..end];
                    let mut origins = Vec::new();
                    let filtered;
                    let visible = if run_chars
                        .iter()
                        .copied()
                        .any(crate::color_glyph::is_variation_selector)
                    {
                        filtered = run_chars
                            .iter()
                            .enumerate()
                            .filter_map(|(i, &ch)| {
                                if crate::color_glyph::is_variation_selector(ch) {
                                    return None;
                                }
                                origins.push(i);
                                Some(ch)
                            })
                            .collect::<Vec<_>>();
                        filtered.as_slice()
                    } else {
                        run_chars
                    };
                    let combined;
                    let set = if chosen.face.features == FontFeatureSettings::default()
                        && features.is_empty()
                    {
                        &[][..]
                    } else {
                        let mut tags = chosen.face.features.tags();
                        tags.extend_from_slice(&features);
                        combined = tags;
                        combined.as_slice()
                    };
                    let positions = crate::shaping::Shaper::new(&chosen.face).shape(visible, set);
                    #[cfg(windows)]
                    let positions = if chosen.fitted_metrics(size * scale_factor)
                        && let Some((face, _)) = chosen.directwrite()
                    {
                        let mut positioned = positions;
                        crate::dwrite::fitted_advances(
                            &chosen.face,
                            &face,
                            size,
                            scale_factor,
                            chosen.face.bitmap_metrics(size * scale_factor),
                            &mut positioned,
                        );
                        positioned
                    } else {
                        positions
                    };
                    for shaped in positions {
                        let advance = shaped.advance * scale;
                        if shaped.offset != 0.0
                            || shaped.rtl_offset != 0.0
                            || shaped.y_offset != 0.0
                        {
                            offsets.resize(glyphs.len(), [0.0; 3]);
                            offsets.push([
                                shaped.offset * scale,
                                shaped.rtl_offset * scale,
                                shaped.y_offset * scale,
                            ]);
                        }
                        glyphs.push(RunGlyph {
                            cluster: (start
                                + origins
                                    .get(shaped.cluster)
                                    .copied()
                                    .unwrap_or(shaped.cluster))
                                as u32,
                            rtl: false,
                            face: Some(chosen.clone()),
                            glyph: shaped.glyph,
                            x,
                            advance,
                            scale: 1.0,
                        });
                        x += advance;
                    }
                }
                None => {
                    for (offset, &ch) in characters[start..end].iter().enumerate() {
                        if crate::color_glyph::is_variation_selector(ch) {
                            continue;
                        }
                        glyphs.push(RunGlyph {
                            cluster: (start + offset) as u32,
                            rtl: false,
                            face: None,
                            glyph: 0,
                            x,
                            advance: builtin_advance(size),
                            scale: 1.0,
                        });
                        x += builtin_advance(size);
                    }
                }
            }
            start = end;
        }
        let run = ShapedRun {
            glyphs,
            width: x,
            offsets,
        };
        self.keep_shaped(key, run)
    }

    fn keep_shaped(&self, key: ShapeKey, run: ShapedRun) -> Rc<ShapedRun> {
        let run = Rc::new(run);
        let answers = self.answers();
        let mut shaped = answers.shaped.borrow_mut();
        if shaped.len() >= MAX_SHAPED_RUNS {
            shaped.clear();
        }
        shaped.insert(key, run.clone());
        run
    }

    // small capitals are the capital letters drawn at seven tenths of the size, as blink
    // synthesizes them
    fn shape_capitals(
        &self,
        text: &str,
        stack: FontStack,
        size: f32,
        style: FontStyle,
        ligatures: bool,
        scale_factor: f32,
    ) -> ShapedRun {
        const SMALL: f32 = 0.7;
        let all = style.features.capitals == Capitals::AllSmall;
        let style = FontStyle {
            features: FontFeatures {
                capitals: Capitals::Normal,
                ..style.features
            },
            ..style
        };
        let small = |c: char| c.is_lowercase() || all && !c.is_whitespace();
        let characters = text.chars().collect::<Vec<_>>();
        let mut line = ShapedRun::default();
        let mut start = 0;
        for part in characters.chunk_by(|left, right| small(*left) == small(*right)) {
            let is_small = small(part[0]);
            let mut origins = Vec::with_capacity(part.len());
            let mut drawn = String::with_capacity(part.len());
            for (index, &character) in part.iter().enumerate() {
                let before = origins.len();
                if is_small {
                    drawn.extend(character.to_uppercase());
                    origins.resize(before + character.to_uppercase().count(), start + index);
                } else {
                    drawn.push(character);
                    origins.push(start + index);
                }
            }
            let scale = if is_small { SMALL } else { 1.0 };
            let run =
                self.shape_scaled(&drawn, stack, size * scale, style, ligatures, scale_factor);
            let first = line.glyphs.len();
            line.extend(&run, 0);
            for glyph in &mut line.glyphs[first..] {
                glyph.cluster = origins[glyph.cluster as usize] as u32;
                glyph.scale = scale;
            }
            start += part.len();
        }
        line
    }

    // width and glyph count matching shape() without allocating run buffers on plain ascii
    pub(crate) fn measure_width(
        &self,
        text: &str,
        stack: FontStack,
        size: f32,
        style: FontStyle,
        ligatures: bool,
    ) -> (f32, usize) {
        if style.features.has_no_overrides(ligatures)
            && text.bytes().all(|b| (0x20..=0x7E).contains(&b))
        {
            let faces = self.stack_faces(stack, style);
            if let Some(entry) = faces.first()
                && text
                    .bytes()
                    .all(|b| range_contains(&entry.ranges, b as char))
                && let Some(base) = entry.source.resolve(&mut false)
            {
                let face = base.instance(style, entry.used_for);
                if face.features == FontFeatureSettings::default()
                    && !face.bitmap_metrics(drawn_size(size) * device_scale())
                    && !(style.weight >= 600 && face.weight() < 600 && face.native_styles())
                {
                    let metrics = face.ascii_metrics();
                    if metrics.plain && text.bytes().all(|b| metrics.glyphs[usize::from(b)] != 0) {
                        let scale = drawn_size(size) / face.units_per_em();
                        let mut x = 0.0_f32;
                        for &b in text.as_bytes() {
                            x += metrics.advances[usize::from(b)] * scale;
                        }
                        return (x, text.len());
                    }
                }
            }
        }
        let run = self.shape(text, stack, size, style, ligatures);
        (run.width, run.glyphs.len())
    }

    pub fn advance(&self, character: char, stack: FontStack, size: f32, style: FontStyle) -> f32 {
        match self.face_for(character, stack, style) {
            Some(chosen) if chosen.fitted_metrics(drawn_size(size) * device_scale()) => {
                self.measure(character.encode_utf8(&mut [0u8; 4]), stack, size, style)
            }
            Some(chosen) => chosen
                .face
                .advance(chosen.face.glyph_for(character), drawn_size(size)),
            None => builtin_advance(size),
        }
    }

    // the primary face's ascent in whole device pixels, as blink rounds it for html text
    pub(crate) fn metrics(&self, stack: FontStack, size: f32, style: FontStyle) -> FontMetrics {
        let face = self.primary(stack, style);
        let size = if face.is_some() {
            drawn_size(size)
        } else {
            size
        };
        FontMetrics { face, size }
    }

    // how the faces measure that text is drawn with besides the first of its list
    pub(crate) fn other_metrics(
        &self,
        text: &str,
        stack: FontStack,
        size: f32,
        style: FontStyle,
        ligatures: bool,
    ) -> Vec<FontMetrics> {
        let Some(primary) = self.primary(stack, style) else {
            return Vec::new();
        };
        let glyphs = &primary.ascii_metrics().glyphs;
        let drawn = |byte: u8| {
            glyphs
                .get(usize::from(byte))
                .is_some_and(|glyph| *glyph != 0)
        };
        if text.bytes().all(drawn) {
            return Vec::new();
        }
        let run = self.shape(text, stack, size, style, ligatures);
        let mut faces: Vec<Rc<FontFace>> = vec![primary];
        for chosen in run.glyphs.iter().filter_map(|glyph| glyph.face.as_ref()) {
            if !faces.iter().any(|face| Rc::ptr_eq(face, &chosen.face)) {
                faces.push(chosen.face.clone());
            }
        }
        let size = drawn_size(size);
        let metrics = |face| FontMetrics {
            face: Some(face),
            size,
        };
        faces.into_iter().skip(1).map(metrics).collect()
    }

    pub fn ascent(&self, stack: FontStack, size: f32) -> f32 {
        self.metrics(stack, size, FontStyle::NORMAL).ascent()
    }

    pub fn descent(&self, stack: FontStack, size: f32) -> f32 {
        self.metrics(stack, size, FontStyle::NORMAL).descent()
    }

    pub fn x_height(&self, stack: FontStack, size: f32) -> f32 {
        self.metrics(stack, size, FontStyle::NORMAL).x_height()
    }

    pub fn cap_height(&self, stack: FontStack, size: f32) -> f32 {
        self.metrics(stack, size, FontStyle::NORMAL).cap_height()
    }

    pub fn content_height(&self, stack: FontStack, size: f32) -> f32 {
        self.metrics(stack, size, FontStyle::NORMAL)
            .content_height()
    }

    pub fn line_height(&self, stack: FontStack, size: f32) -> f32 {
        self.metrics(stack, size, FontStyle::NORMAL).line_height()
    }

    pub fn glyph(
        &self,
        character: char,
        stack: FontStack,
        size: f32,
        style: FontStyle,
    ) -> Option<Rc<GlyphBitmap>> {
        let chosen = self.face_for(character, stack, style)?;
        self.glyph_bitmap(&chosen, chosen.face.glyph_for(character), size, 0.0, 0.0)
    }

    // a glyph rasterized at a size, at a pen position's fraction of a pixel (to a quarter),
    // filled, or stroked along its outline when the stroke width is above zero
    pub(crate) fn glyph_bitmap(
        &self,
        chosen: &ChosenFace,
        glyph: u16,
        size: f32,
        subpixel: f32,
        stroke: f32,
    ) -> Option<Rc<GlyphBitmap>> {
        // bound pixels per em before fixed-point hinting and curve subdivision
        let drawn = size * chosen.face.size_adjust;
        if !(0.0..=f32::from(u16::MAX)).contains(&drawn) {
            return None;
        }
        let quarter = (((subpixel - subpixel.floor()) * 4.0).round() as u8) % 4;
        let key = GlyphKey {
            face: chosen.face.cache_id,
            glyph,
            size: size.to_bits(),
            synthetic_bold: chosen.synthetic_bold,
            synthetic_italic: chosen.synthetic_italic,
            quarter,
            system: false,
            stroke: stroke.to_bits(),
        };
        if let Some(cached) = self.glyphs.borrow().get(&key) {
            return cached.clone();
        }
        let bitmap = chosen
            .face
            .outline(glyph)
            .and_then(|outline| {
                // linux text takes freetype's light hinting as skia asks for it, so its heights
                // sit on the pixel grid as chromium's do
                let hinted = (cfg!(not(windows)) && stroke <= 0.0)
                    .then(|| chosen.face.autohint()?.hint(glyph, &outline, drawn))
                    .flatten();
                let (outline, scale) = match hinted {
                    Some(hinted) => (hinted, 1.0),
                    None => (outline, size / chosen.face.units_per_em()),
                };
                let outline = if chosen.synthetic_italic {
                    oblique(outline)
                } else {
                    outline
                };
                let subpixel = f32::from(quarter) / 4.0;
                if stroke > 0.0 {
                    rasterize_stroke(&outline, scale, subpixel, stroke)
                } else if chosen.synthetic_bold {
                    let growth = bold_growth(drawn);
                    rasterize_bold(&outline, scale, subpixel, growth)
                } else {
                    rasterize(&outline, scale, subpixel)
                }
            })
            .map(Rc::new);
        self.glyphs.borrow_mut().insert(key, bitmap.clone());
        bitmap
    }

    // a glyph as the page's text draws it: on windows a filled glyph comes from directwrite
    // with its subpixel coverage, as chromium draws it; synthetic bold is a stroked outline
    // there, so it stays with our rasterizer like strokes do
    pub(crate) fn glyph_ink(&self, chosen: &ChosenFace, glyph: u16, size: f32) -> Option<[f32; 4]> {
        let drawn = size * chosen.face.size_adjust;
        if !(0.0..=f32::from(u16::MAX)).contains(&drawn) {
            return None;
        }
        let key = GlyphKey {
            face: chosen.face.cache_id,
            glyph,
            size: size.to_bits(),
            synthetic_bold: chosen.synthetic_bold,
            synthetic_italic: chosen.synthetic_italic,
            quarter: 0,
            system: cfg!(windows)
                && (!chosen.synthetic_bold || chosen.face.native_styles())
                && drawn <= 256.0,
            stroke: 0,
        };
        if let Some(bounds) = self.glyph_bounds.borrow().get(&key) {
            return *bounds;
        }
        let bounds = (|| {
            #[cfg(windows)]
            if key.system {
                if let Some(cached) = self.glyphs.borrow().get(&key) {
                    return cached.as_ref().map(|bitmap| {
                        let (x, y) = (bitmap.left as f32, bitmap.top as f32);
                        [x, y, x + bitmap.width as f32, y + bitmap.height as f32]
                    });
                }
                if let Some((dwrite, oblique)) = chosen.directwrite() {
                    return crate::dwrite::ink_bounds(&chosen.face, &dwrite, glyph, drawn, oblique);
                }
            }
            let edges = glyph_edges(&chosen.face, glyph, size);
            let slant = if chosen.synthetic_italic { 0.2 } else { 0.0 };
            let mut points = edges
                .iter()
                .flat_map(|&(a, b)| [a, b])
                .map(|(x, y)| (x - y * slant, y));
            let (x, y) = points.next()?;
            let [l, t, r, b] = points.fold([x, y, x, y], |[l, t, r, b], (x, y)| {
                [l.min(x), t.min(y), r.max(x), b.max(y)]
            });
            let spread = if chosen.synthetic_bold {
                bold_growth(drawn)
            } else {
                0.0
            };
            Some([
                (l - spread).floor(),
                (t - spread).floor(),
                (r + spread).ceil(),
                (b + spread).ceil(),
            ])
        })();
        let mut cache = self.glyph_bounds.borrow_mut();
        if cache.len() >= 16384 {
            cache.clear();
        }
        cache.insert(key, bounds);
        bounds
    }

    pub(crate) fn text_glyph(
        &self,
        chosen: &ChosenFace,
        glyph: u16,
        size: f32,
        subpixel: f32,
        stroke: f32,
    ) -> Option<Rc<GlyphBitmap>> {
        #[cfg(windows)]
        let drawn = size * chosen.face.size_adjust;
        #[cfg(windows)]
        if stroke <= 0.0
            && (!chosen.synthetic_bold || chosen.face.native_styles())
            && drawn <= 256.0
        {
            let quarter = (((subpixel - subpixel.floor()) * 4.0).round() as u8) % 4;
            let key = GlyphKey {
                face: chosen.face.cache_id,
                glyph,
                size: size.to_bits(),
                synthetic_bold: chosen.synthetic_bold,
                synthetic_italic: chosen.synthetic_italic,
                quarter,
                system: true,
                stroke: 0,
            };
            if let Some(cached) = self.glyphs.borrow().get(&key) {
                return cached.clone();
            }
            if let Some((dwrite, oblique)) = chosen.directwrite() {
                let bitmap = crate::dwrite::glyph(
                    &chosen.face,
                    &dwrite,
                    glyph,
                    drawn,
                    f32::from(quarter) / 4.0,
                    oblique,
                )
                .map(Rc::new);
                self.glyphs.borrow_mut().insert(key, bitmap.clone());
                return bitmap;
            }
        }
        self.glyph_bitmap(chosen, glyph, size, subpixel, stroke)
    }

    // a glyph in its font's own colours, for faces with COLR layers or CBDT bitmaps
    pub(crate) fn color_glyph(
        &self,
        chosen: &ChosenFace,
        glyph: u16,
        size: f32,
        subpixel: f32,
        foreground: crate::css::Color,
    ) -> Option<Rc<ColorGlyph>> {
        if !crate::color_glyph::has_color(&chosen.face) {
            return None;
        }
        let quarter = (((subpixel - subpixel.floor()) * 4.0).round() as u8) % 4;
        let key = GlyphKey {
            face: chosen.face.cache_id,
            glyph,
            size: size.to_bits(),
            synthetic_bold: false,
            synthetic_italic: false,
            quarter,
            system: false,
            stroke: 0,
        };
        let color = [
            foreground.red,
            foreground.green,
            foreground.blue,
            foreground.alpha,
        ];
        if let Some(cached) = self.color_glyphs.borrow().get(&(key, color)) {
            return cached.clone();
        }
        let rendered = crate::color_glyph::render(
            &chosen.face,
            glyph,
            size,
            f32::from(quarter) / 4.0,
            foreground,
        )
        .map(Rc::new);
        self.color_glyphs
            .borrow_mut()
            .insert((key, color), rendered.clone());
        rendered
    }

    // the face that draws a character: the first family in the stack that has it, then an
    // installed face that does, then the first family anyway
    fn face_for_in_stack(
        &self,
        character: char,
        stack: FontStack,
        style: FontStyle,
        faces: &[StackFace],
        choose: impl FnOnce(&Rc<FontFace>, FaceRange) -> ChosenFace,
    ) -> Option<ChosenFace> {
        // a pending face may cover this glyph, so only try ready fallbacks until it settles
        let mut pending = false;
        for entry in faces {
            if let Some(face) = entry.covers(character, &mut pending) {
                return Some(choose(&face, entry.used_for));
            }
        }
        if (!character.is_whitespace() || character == '\u{1680}')
            && !character.is_control()
            && let Some(face) = self.fallback(character, style)
        {
            return Some(choose(&face, FaceRange::default()));
        }
        self.primary_entry(stack, style, faces)
    }

    pub(crate) fn face_for(
        &self,
        character: char,
        stack: FontStack,
        style: FontStyle,
    ) -> Option<ChosenFace> {
        let faces = self.stack_faces(stack, style);
        self.face_for_in_stack(character, stack, style, &faces, |face, used_for| {
            ChosenFace::new(face, style, used_for)
        })
    }

    fn emoji_face(&self, character: char, style: FontStyle) -> Option<ChosenFace> {
        let face = self.source.as_ref()?.emoji(style)?;
        face.has_glyph(character)
            .then(|| ChosenFace::new(&face, FontStyle::NORMAL, FaceRange::default()))
    }

    fn primary(&self, stack: FontStack, style: FontStyle) -> Option<Rc<FontFace>> {
        if let Some(cached) = self
            .answers
            .borrow()
            .primaries
            .borrow()
            .get(&(stack, style))
        {
            return cached.as_ref().map(|chosen| chosen.face.clone());
        }
        let faces = self.stack_faces(stack, style);
        self.primary_entry(stack, style, &faces)
            .map(|chosen| chosen.face)
    }

    fn primary_entry(
        &self,
        stack: FontStack,
        style: FontStyle,
        faces: &[StackFace],
    ) -> Option<ChosenFace> {
        if let Some(cached) = self
            .answers
            .borrow()
            .primaries
            .borrow()
            .get(&(stack, style))
        {
            return cached.clone();
        }
        let entry = self
            .primary_from(faces)
            .map(|(face, used_for)| ChosenFace::new(&face, style, used_for));
        self.answers()
            .primaries
            .borrow_mut()
            .insert((stack, style), entry.clone());
        entry
    }

    fn primary_from(&self, faces: &[StackFace]) -> Option<PrimaryFace> {
        // prefer the first available face covering space so unused unicode-range subsets do not
        // load solely to answer line metrics
        let mut pending = false;
        for matches in [true, false] {
            for entry in faces {
                if range_contains(&entry.ranges, ' ') == matches
                    && let Some(face) = entry.source.resolve(&mut pending)
                {
                    return Some((face, entry.used_for));
                }
            }
        }
        None
    }

    fn fallback(&self, character: char, style: FontStyle) -> Option<Rc<FontFace>> {
        if let Some(cached) = self
            .answers
            .borrow()
            .fallbacks
            .borrow()
            .get(&(character, style))
        {
            return cached.clone();
        }
        let face = self.source.as_ref()?.fallback(character, style);
        self.answers()
            .fallbacks
            .borrow_mut()
            .insert((character, style), face.clone());
        face
    }

    fn stack_faces(&self, stack: FontStack, style: FontStyle) -> FaceList {
        let style = FontStyle {
            variations: FontVariations::default(),
            optical_size: 0,
            features: FontFeatures::default(),
            ..style
        };
        if let Some(cached) = self.answers.borrow().stacks.borrow().get(&(stack, style)) {
            return cached.clone();
        }
        let mut faces: Vec<StackFace> = Vec::new();
        let families = font_stack_families(stack);
        let push = |faces: &mut Vec<StackFace>, entry: StackFace| {
            if !faces.iter().any(|known| {
                known.source.same_source(&entry.source) && known.ranges == entry.ranges
            }) {
                faces.push(entry);
            }
        };
        let names = font_stack_names(stack);
        let requested = families
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .zip(names.as_deref().unwrap_or(&[]))
            .map(|(family, name)| (family.as_str(), name.as_str()));
        let preferred = self.preferred.borrow();
        let standard = match preferred.standard.as_str() {
            "" => "serif",
            standard => standard,
        };
        // a stack that names nothing installed ends at the standard font, a serif
        for (family, name) in requested.chain([(standard, standard), ("serif", "serif")]) {
            let generic = GENERIC_FAMILIES.contains(&family);
            if generic
                && !name.starts_with('"')
                && let Some(chosen) = preferred.named(family)
                && let Some(face) = self.source.as_ref().and_then(|it| it.face(chosen, style))
            {
                push(
                    &mut faces,
                    StackFace {
                        source: StackSource::Face(FaceSource::Ready(face)),
                        ranges: Rc::from([]),
                        used_for: FaceRange::default(),
                    },
                );
            }
            // a quoted generic is a literal family name, never the platform's generic
            if !generic || name.starts_with('"') {
                let web = self.web_faces_for(family, style);
                // a web family shadows the installed name even when its resource fails
                if generic || !web.is_empty() {
                    for entry in web {
                        push(&mut faces, entry);
                    }
                    continue;
                }
            }
            if let Some(source) = &self.source {
                // skip missing leaders so the first usable face keeps the ascii fast path
                let source = if faces.is_empty() {
                    let Some(face) = source.face(family, style) else {
                        continue;
                    };
                    StackSource::Face(FaceSource::Ready(face))
                } else {
                    StackSource::Installed {
                        source: source.clone(),
                        family: family.to_owned(),
                        style,
                        face: OnceCell::new(),
                    }
                };
                push(
                    &mut faces,
                    StackFace {
                        source,
                        ranges: Rc::from([]),
                        used_for: FaceRange::default(),
                    },
                );
            }
        }
        let faces: FaceList = faces.into();
        self.answers()
            .stacks
            .borrow_mut()
            .insert((stack, style), faces.clone());
        faces
    }

    pub(crate) fn sheet_face(&self, index: usize) -> Option<FaceSource> {
        self.web_faces
            .borrow()
            .get(index)
            .map(|web| web.source.clone())
    }

    // the places of the web faces that set a text in a style: of a family's faces nearest to
    // it, those used for any of the characters
    pub(crate) fn faces_for_text(&self, family: &str, style: FontStyle, text: &str) -> Vec<usize> {
        let faces = self.web_faces.borrow();
        matching_faces(&faces, family, style)
            .filter(|(_, web)| text.chars().any(|c| range_contains(&web.ranges, c)))
            .map(|(index, _)| index)
            .collect()
    }

    fn web_faces_for(&self, family: &str, style: FontStyle) -> Vec<StackFace> {
        let faces = self.web_faces.borrow();
        matching_faces(&faces, family, style)
            .rev()
            .map(|(_, web)| web)
            .map(|web| StackFace {
                source: StackSource::Face(web.source.clone()),
                ranges: web.ranges.clone(),
                used_for: web.used_for,
            })
            .collect()
    }
}

// slants an outline as a synthetic italic does, about a fifth of the height
fn matching_faces<'a>(
    faces: &'a [WebFace],
    family: &'a str,
    style: FontStyle,
) -> impl DoubleEndedIterator<Item = (usize, &'a WebFace)> {
    let named = faces
        .iter()
        .enumerate()
        .filter(move |(_, web)| web.family == family);
    let selected = named
        .clone()
        .min_by_key(|(_, web)| web.distance(style))
        .map(|(_, web)| web.used_for);
    named.filter(move |(_, web)| Some(web.used_for) == selected)
}

fn oblique(mut outline: Outline) -> Outline {
    for contour in &mut outline.contours {
        for point in contour {
            point.x += point.y * 0.2;
        }
    }
    outline
}

pub fn builtin_advance(size: f32) -> f32 {
    (size / 9.0).round().max(1.0) * 6.0
}

thread_local! {
    static ACTIVE_FONTS: RefCell<Option<Rc<FontSet>>> = const { RefCell::new(None) };
    static DEVICE_SCALE: Cell<f32> = const { Cell::new(1.0) };
}

pub(crate) struct Earlier<'a> {
    fonts: &'a FontSet,
    answers: Rc<FontAnswers>,
    changes: u64,
}

impl Drop for Earlier<'_> {
    fn drop(&mut self) {
        self.fonts.answers.replace(self.answers.clone());
        self.fonts.web_face_changes.set(self.changes);
    }
}

pub(crate) struct ActiveFonts {
    previous: Option<Rc<FontSet>>,
    previous_scale: f32,
}

impl Drop for ActiveFonts {
    fn drop(&mut self) {
        ACTIVE_FONTS.with(|active| *active.borrow_mut() = self.previous.take());
        DEVICE_SCALE.set(self.previous_scale);
    }
}

// layout and paint read the font set and device scale of the pass they run in, per engine
// thread
pub(crate) fn use_fonts(fonts: Rc<FontSet>, scale: f32) -> ActiveFonts {
    let previous = ACTIVE_FONTS.with(|active| active.borrow_mut().replace(fonts));
    ActiveFonts {
        previous,
        previous_scale: DEVICE_SCALE.replace(scale),
    }
}

// blink lays out in device pixels, so what it rounds to whole pixels or layout units rounds
// at the scale of the pass
pub(crate) fn device_scale() -> f32 {
    DEVICE_SCALE.get()
}

pub(crate) fn round_to_device(length: f32) -> f32 {
    let scale = device_scale();
    (length * scale).round() / scale
}

// blink draws and measures text at its size cut to a hundredth of a device pixel
fn drawn_size(size: f32) -> f32 {
    let scale = device_scale();
    pixel_size(size * scale) / scale
}

pub(crate) fn pixel_size(device: f32) -> f32 {
    (device * 100.0).trunc() / 100.0
}

pub(crate) fn clear_active_fonts() {
    let _ = ACTIVE_FONTS.try_with(|active| {
        *active.borrow_mut() = None;
    });
}

pub(crate) fn active_fonts() -> Rc<FontSet> {
    ACTIVE_FONTS.with(|active| {
        let mut active = active.borrow_mut();
        active
            .get_or_insert_with(|| Rc::new(FontSet::builtin()))
            .clone()
    })
}

fn read_table_directory(data: &[u8]) -> Result<BTreeMap<[u8; 4], (usize, usize)>, String> {
    let version = read_u32(data, 0).ok_or("font file is too short")?;
    let offset = match version {
        0x0001_0000 | 0x7472_7565 => 0,
        0x7474_6366 => read_u32(data, 12).ok_or("font collection has no first face")? as usize,
        0x4f54_544f => 0,
        other => return Err(format!("unsupported font format {other:#x}")),
    };
    let table_count = read_u16(data, offset + 4).map_err(|error| error.to_string())?;
    let mut tables = BTreeMap::new();
    for index in 0..usize::from(table_count) {
        let record = offset + 12 + index * 16;
        let tag = data
            .get(record..record + 4)
            .ok_or("font table directory is truncated")?;
        let start = read_u32(data, record + 8).ok_or("font table has no offset")? as usize;
        let length = read_u32(data, record + 12).ok_or("font table has no length")? as usize;
        let end = start.checked_add(length).ok_or("font table overflows")?;
        if end > data.len() {
            continue;
        }
        tables.insert([tag[0], tag[1], tag[2], tag[3]], (start, end));
    }
    Ok(tables)
}

fn read_character_map(data: &[u8], cmap: usize) -> Result<BTreeMap<u32, u16>, String> {
    let table_count = read_u16(data, cmap + 2).map_err(|error| error.to_string())?;
    let mut best: Option<(u8, usize)> = None;
    for index in 0..usize::from(table_count) {
        let record = cmap + 4 + index * 8;
        let platform = read_u16(data, record).map_err(|error| error.to_string())?;
        let encoding = read_u16(data, record + 2).map_err(|error| error.to_string())?;
        let offset = read_u32(data, record + 4).ok_or("cmap record has no offset")? as usize;
        let rank = match (platform, encoding) {
            (3, 10) | (0, 4) | (0, 6) => 3,
            (3, 1) | (0, 3) => 2,
            (0, 0) | (0, 1) | (0, 2) | (3, 0) => 1,
            _ => continue,
        };
        if best.is_none_or(|(current, _)| rank > current) {
            best = Some((rank, cmap + offset));
        }
    }
    let (_, subtable) = best.ok_or("cmap has no supported subtable")?;
    match read_u16(data, subtable).map_err(|error| error.to_string())? {
        4 => read_character_map_format4(data, subtable),
        12 => read_character_map_format12(data, subtable),
        6 => read_character_map_format6(data, subtable),
        other => Err(format!("unsupported cmap format {other}")),
    }
}

// how many codes the segments or groups of a map may cover in all: every one there is, which
// only ones that overlap could pass
const MOST_CODES: usize = 0x11_0000;

fn read_character_map_format4(data: &[u8], subtable: usize) -> Result<BTreeMap<u32, u16>, String> {
    let segment_bytes = read_u16(data, subtable + 6).map_err(|error| error.to_string())?;
    let segments = usize::from(segment_bytes / 2);
    let ends = subtable + 14;
    let starts = ends + segments * 2 + 2;
    let deltas = starts + segments * 2;
    let ranges = deltas + segments * 2;
    let mut characters = BTreeMap::new();
    let mut codes = 0;
    for segment in 0..segments {
        let end = read_u16(data, ends + segment * 2).map_err(|error| error.to_string())?;
        let start = read_u16(data, starts + segment * 2).map_err(|error| error.to_string())?;
        if start > end {
            continue;
        }
        codes += usize::from(end - start) + 1;
        if codes > MOST_CODES {
            return Err("cmap segments overlap".to_string());
        }
        let delta = read_u16(data, deltas + segment * 2).map_err(|error| error.to_string())?;
        let range_offset_position = ranges + segment * 2;
        let range_offset =
            read_u16(data, range_offset_position).map_err(|error| error.to_string())?;
        for code in start..=end {
            if code == 0xffff {
                continue;
            }
            let glyph = if range_offset == 0 {
                code.wrapping_add(delta)
            } else {
                let index = range_offset_position
                    + usize::from(range_offset)
                    + usize::from(code - start) * 2;
                let glyph = read_u16(data, index).unwrap_or(0);
                if glyph == 0 {
                    continue;
                }
                glyph.wrapping_add(delta)
            };
            if glyph != 0 {
                characters.insert(u32::from(code), glyph);
            }
        }
    }
    Ok(characters)
}

fn read_character_map_format6(data: &[u8], subtable: usize) -> Result<BTreeMap<u32, u16>, String> {
    let first = read_u16(data, subtable + 6).map_err(|error| error.to_string())?;
    let count = read_u16(data, subtable + 8).map_err(|error| error.to_string())?;
    let mut characters = BTreeMap::new();
    for index in 0..count {
        let glyph = read_u16(data, subtable + 10 + usize::from(index) * 2)
            .map_err(|error| error.to_string())?;
        if glyph != 0 {
            characters.insert(u32::from(first) + u32::from(index), glyph);
        }
    }
    Ok(characters)
}

fn read_character_map_format12(data: &[u8], subtable: usize) -> Result<BTreeMap<u32, u16>, String> {
    let groups = read_u32(data, subtable + 12).ok_or("cmap format 12 has no group count")?;
    let mut characters = BTreeMap::new();
    let mut codes = 0;
    for index in 0..groups as usize {
        let group = subtable + 16 + index * 12;
        let start = read_u32(data, group).ok_or("cmap group has no start")?;
        let end = read_u32(data, group + 4).ok_or("cmap group has no end")?;
        let glyph = read_u32(data, group + 8).ok_or("cmap group has no glyph")?;
        if end < start || end - start > 0x10_000 {
            continue;
        }
        codes += (end - start) as usize + 1;
        if codes > MOST_CODES {
            return Err("cmap groups overlap".to_string());
        }
        for code in start..=end {
            let mapped = glyph.saturating_add(code - start);
            if mapped <= u32::from(u16::MAX) && mapped != 0 {
                characters.insert(code, mapped as u16);
            }
        }
    }
    Ok(characters)
}

fn read_u16(data: &[u8], offset: usize) -> Result<u16, String> {
    data.get(offset..offset + 2)
        .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
        .ok_or_else(|| format!("font read past end at {offset}"))
}

fn read_i16(data: &[u8], offset: usize) -> Result<i16, String> {
    read_u16(data, offset).map(|value| value as i16)
}

fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    data.get(offset..offset + 4)
        .map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_f2dot14(data: &[u8], offset: usize) -> Result<f32, String> {
    read_i16(data, offset).map(|value| f32::from(value) / 16384.0)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn coverage_grids_fill_between_far_edges_and_leave_nothing_for_the_next() {
        let square = |left: f32, right: f32| {
            let corners = [(left, 0.0), (right, 0.0), (right, 2.0), (left, 2.0)];
            let mut edges = Vec::new();
            push_polygon(&mut edges, &corners);
            edges
        };
        let wide = coverage_grid(&square(1.5, 200.25), (0.0, 0.0), 300, 3, false);
        let mut row = vec![0; 300];
        row[1] = 128;
        row[2..200].fill(255);
        row[200] = 64;
        assert_eq!(wide[..300], row);
        assert_eq!(wide[300..600], row);
        assert_eq!(wide[600..], [0; 300]);
        assert_eq!(
            coverage_grid(&square(130.0, 131.0), (0.0, 0.0), 140, 1, false),
            [vec![0; 130], vec![255], vec![0; 9]].concat()
        );
        assert_eq!(coverage_grid(&[], (0.0, 0.0), 300, 3, false), [0; 900]);
    }

    #[test]
    fn whole_numbers_come_out_as_the_library_rounds_them() {
        for step in -40_000..40_000 {
            let value = step as f32 / 64.0;
            assert_eq!(floor(value), value.floor());
            assert_eq!(nearest(value.abs()), value.abs().round() as u32);
        }
        for value in [8_388_607.5, 8_388_609.0, -8_388_607.5, 1e20, -1e20] {
            assert_eq!(floor(value), value.floor());
        }
        assert_eq!(nearest(0.49999997), 0);
    }

    #[test]
    fn coverage_grids_keep_edges_left_of_the_grid_and_fold_even_odd() {
        let mut square = Vec::new();
        push_polygon(
            &mut square,
            &[(-2.0, 0.0), (2.0, 0.0), (2.0, 2.0), (-2.0, 2.0)],
        );
        assert_eq!(
            coverage_grid(&square, (0.0, 0.0), 4, 2, false),
            [255, 255, 0, 0, 255, 255, 0, 0]
        );
        let mut nested = Vec::new();
        push_polygon(
            &mut nested,
            &[(0.0, 0.0), (3.0, 0.0), (3.0, 1.0), (0.0, 1.0)],
        );
        push_polygon(
            &mut nested,
            &[(1.0, 0.0), (2.0, 0.0), (2.0, 1.0), (1.0, 1.0)],
        );
        assert_eq!(
            coverage_grid(&nested, (0.0, 0.0), 3, 1, true),
            [255, 0, 255]
        );
        assert_eq!(
            coverage_grid(&nested, (0.0, 0.0), 3, 1, false),
            [255, 255, 255]
        );
    }

    // a one-glyph font built in memory, so the parser is tested without a font file
    fn synthetic_font() -> Vec<u8> {
        synthetic_font_with(Vec::new())
    }

    pub(crate) fn synthetic_font_with(extra: Vec<(&[u8; 4], Vec<u8>)>) -> Vec<u8> {
        let head = {
            let mut table = vec![0_u8; 54];
            table[18..20].copy_from_slice(&1000_u16.to_be_bytes());
            table[50..52].copy_from_slice(&0_u16.to_be_bytes());
            table
        };
        let hhea = {
            let mut table = vec![0_u8; 36];
            table[4..6].copy_from_slice(&800_i16.to_be_bytes());
            table[6..8].copy_from_slice(&(-200_i16).to_be_bytes());
            table[8..10].copy_from_slice(&100_i16.to_be_bytes());
            table[34..36].copy_from_slice(&2_u16.to_be_bytes());
            table
        };
        let maxp = {
            let mut table = vec![0_u8; 32];
            table[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
            table[4..6].copy_from_slice(&2_u16.to_be_bytes());
            table
        };
        let hmtx = {
            let mut table = Vec::new();
            table.extend_from_slice(&500_u16.to_be_bytes());
            table.extend_from_slice(&0_i16.to_be_bytes());
            table.extend_from_slice(&600_u16.to_be_bytes());
            table.extend_from_slice(&0_i16.to_be_bytes());
            table
        };
        // glyph 1 is a filled square from (100,0) to (600,700)
        let square = {
            let mut glyph = Vec::new();
            glyph.extend_from_slice(&1_i16.to_be_bytes());
            glyph.extend_from_slice(&100_i16.to_be_bytes());
            glyph.extend_from_slice(&0_i16.to_be_bytes());
            glyph.extend_from_slice(&600_i16.to_be_bytes());
            glyph.extend_from_slice(&700_i16.to_be_bytes());
            glyph.extend_from_slice(&3_u16.to_be_bytes());
            glyph.extend_from_slice(&0_u16.to_be_bytes());
            glyph.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
            for delta in [100_i16, 500, 0, -500] {
                glyph.extend_from_slice(&delta.to_be_bytes());
            }
            for delta in [0_i16, 0, 700, 0] {
                glyph.extend_from_slice(&delta.to_be_bytes());
            }
            glyph
        };
        let glyf = square.clone();
        let loca = {
            let mut table = Vec::new();
            table.extend_from_slice(&0_u16.to_be_bytes());
            table.extend_from_slice(&0_u16.to_be_bytes());
            table.extend_from_slice(&((glyf.len() / 2) as u16).to_be_bytes());
            table
        };
        let cmap = {
            let mut table = Vec::new();
            table.extend_from_slice(&0_u16.to_be_bytes());
            table.extend_from_slice(&1_u16.to_be_bytes());
            table.extend_from_slice(&3_u16.to_be_bytes());
            table.extend_from_slice(&1_u16.to_be_bytes());
            table.extend_from_slice(&12_u32.to_be_bytes());
            let mut subtable = Vec::new();
            subtable.extend_from_slice(&6_u16.to_be_bytes());
            subtable.extend_from_slice(&12_u16.to_be_bytes());
            subtable.extend_from_slice(&0_u16.to_be_bytes());
            subtable.extend_from_slice(&u16::from(b'A').to_be_bytes());
            subtable.extend_from_slice(&1_u16.to_be_bytes());
            subtable.extend_from_slice(&1_u16.to_be_bytes());
            table.extend_from_slice(&subtable);
            table
        };

        let mut tables: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"cmap", cmap),
            (b"glyf", glyf),
            (b"head", head),
            (b"hhea", hhea),
            (b"hmtx", hmtx),
            (b"loca", loca),
            (b"maxp", maxp),
        ];
        tables.retain(|(tag, _)| extra.iter().all(|(other, _)| other != tag));
        tables.extend(extra);
        let mut file = Vec::new();
        file.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        file.extend_from_slice(&(tables.len() as u16).to_be_bytes());
        file.extend_from_slice(&[0; 6]);
        let mut offset = 12 + tables.len() * 16;
        let mut directory = Vec::new();
        let mut bodies = Vec::new();
        for (tag, body) in &tables {
            directory.extend_from_slice(*tag);
            directory.extend_from_slice(&0_u32.to_be_bytes());
            directory.extend_from_slice(&(offset as u32).to_be_bytes());
            directory.extend_from_slice(&(body.len() as u32).to_be_bytes());
            offset += body.len();
            bodies.extend_from_slice(body);
        }
        file.extend_from_slice(&directory);
        file.extend_from_slice(&bodies);
        file
    }

    #[test]
    fn parses_metrics_character_map_and_outlines() {
        let face = FontFace::parse(synthetic_font()).expect("synthetic font should parse");
        assert_eq!(face.units_per_em(), 1000.0);
        assert_eq!(face.ascent(100.0), 80.0);
        assert_eq!(face.descent(100.0), 20.0);
        assert_eq!(face.line_height(100.0), 110.0);
        let glyph = face.glyph_for('A');
        assert_eq!(glyph, 1);
        assert_eq!(face.glyph_for('B'), 0);
        assert_eq!(face.advance(glyph, 1000.0), 600.0);
        let outline = face.outline(glyph).expect("glyph should have an outline");
        assert_eq!(outline.contours.len(), 1);
        assert_eq!(outline.contours[0].len(), 4);
        assert_eq!(
            (outline.contours[0][0].x, outline.contours[0][0].y),
            (100.0, 0.0)
        );
        assert!(outline.contours[0].iter().all(|point| point.on_curve));
    }

    fn font_with_map(subtable: Vec<u8>) -> Result<FontFace, String> {
        let mut cmap = [0_u16, 1, 3, 10].map(u16::to_be_bytes).concat();
        cmap.extend(12_u32.to_be_bytes());
        cmap.extend(subtable);
        FontFace::parse(synthetic_font_with(vec![(b"cmap", cmap)]))
    }

    #[test]
    fn a_character_map_covers_no_more_than_every_code() {
        let groups = |count: u32, start: &dyn Fn(u32) -> u32| {
            let mut subtable = [12_u16, 0].map(u16::to_be_bytes).concat();
            subtable.extend([0, 0, count].map(u32::to_be_bytes).concat());
            for index in 0..count {
                let start = start(index);
                subtable.extend([start, start + 0xffff, 1].map(u32::to_be_bytes).concat());
            }
            subtable
        };
        let whole = font_with_map(groups(17, &|index| index << 16)).expect("a whole map");
        assert_eq!(whole.glyph_for('A'), 66);
        assert!(font_with_map(groups(1500, &|_| 0)).is_err());

        let segments = |count: u16| {
            let mut subtable = [4_u16, 0, 0, count * 2, 0, 0, 0]
                .map(u16::to_be_bytes)
                .concat();
            for value in [0xfffe_u16, 0, 0, 0] {
                subtable.extend(value.to_be_bytes().repeat(usize::from(count)));
                if value == 0xfffe {
                    subtable.extend([0, 0]);
                }
            }
            subtable
        };
        assert_eq!(
            font_with_map(segments(1)).expect("a map").glyph_for('A'),
            65
        );
        assert!(font_with_map(segments(32_767)).is_err());

        let past_the_end = [6_u16, 14, 0, 0xffff, 2, 1, 1]
            .map(u16::to_be_bytes)
            .concat();
        assert!(font_with_map(past_the_end).is_ok());
    }

    #[test]
    fn measuring_ink_does_not_allocate_a_texture() {
        let fonts = FontSet::builtin();
        let face = ChosenFace {
            face: Rc::new(fixture("ceri-test.ttf")),
            synthetic_bold: false,
            synthetic_italic: false,
        };
        let glyph = face.face.glyph_for('A');
        let ink = fonts.glyph_ink(&face, glyph, 24.0).unwrap();
        assert!(ink[0] < ink[2] && ink[1] < ink[3]);
        assert!(fonts.glyphs.borrow().is_empty());
        assert_eq!(fonts.glyph_ink(&face, glyph, 24.0), Some(ink));
        assert_eq!(fonts.glyph_bounds.borrow().len(), 1);
        assert!(fonts.glyph_ink(&face, glyph, f32::INFINITY).is_none());
        fonts.trim_caches();
        assert!(fonts.glyph_bounds.borrow().is_empty());
    }

    #[test]
    fn glyph_cache_distinguishes_faces_at_the_same_address() {
        let fonts = FontSet::builtin();
        let mut chosen = ChosenFace {
            face: Rc::new(fixture("ceri-test.ttf")),
            synthetic_bold: false,
            synthetic_italic: false,
        };
        let draw = |face: &ChosenFace| {
            let glyph = face.face.glyph_for('A');
            fonts.glyph_bitmap(face, glyph, 24.0, 0.0, 0.0).unwrap()
        };
        let first = draw(&chosen);
        *Rc::get_mut(&mut chosen.face).unwrap() = fixture("ceri-test.ttf").adjusted(FaceAdjust {
            size: Some(2.0),
            ..FaceAdjust::default()
        });
        let second = draw(&chosen);
        assert!(second.height > first.height);
        assert!(Rc::ptr_eq(&second, &draw(&chosen)));
    }

    #[test]
    fn glyphs_too_large_to_draw_are_left_out() {
        let adjust = |size: f32| {
            let adjust = FaceAdjust {
                size: Some(size),
                ..FaceAdjust::default()
            };
            Rc::new(fixture("ceri-test.ttf").adjusted(adjust))
        };
        let fonts = FontSet::builtin();
        for (size, drawn) in [(1.0, true), (10_000.0, false), (1.0e30, false)] {
            let chosen = ChosenFace {
                face: adjust(size),
                synthetic_bold: false,
                synthetic_italic: false,
            };
            let glyph = chosen.face.glyph_for('A');
            let bitmap = fonts.text_glyph(&chosen, glyph, 200.0, 0.0, 0.0);
            assert_eq!(bitmap.is_some(), drawn, "size-adjust {size}");
        }
    }

    #[test]
    fn rasterizes_a_square_glyph_with_antialiased_edges() {
        let face = FontFace::parse(synthetic_font()).expect("synthetic font should parse");
        let outline = face
            .outline(face.glyph_for('A'))
            .expect("glyph should have an outline");
        let bitmap = rasterize(&outline, 20.0 / 1000.0, 0.0).expect("glyph should rasterize");
        assert_eq!((bitmap.width, bitmap.height), (11, 15));
        let interior = bitmap.coverage[7 * bitmap.width + 5];
        assert!(interior > 240, "glyph interior should be solid: {interior}");
        let outside = bitmap.coverage[bitmap.width - 1];
        assert_eq!(outside, 0, "pixels past the outline should stay empty");
    }

    #[test]
    fn strokes_a_glyph_along_its_outline_and_leaves_the_inside_empty() {
        let face = FontFace::parse(synthetic_font()).expect("synthetic font should parse");
        let outline = face
            .outline(face.glyph_for('A'))
            .expect("glyph should have an outline");
        let filled = rasterize(&outline, 20.0 / 1000.0, 0.0).expect("glyph should rasterize");
        let stroked =
            rasterize_stroke(&outline, 20.0 / 1000.0, 0.0, 2.0).expect("glyph should stroke");
        // a two pixel stroke reaches one pixel past the outline on every side
        assert_eq!(
            (stroked.left, stroked.top),
            (filled.left - 1, filled.top - 1)
        );
        let at = |x: i32, y: i32| {
            stroked.coverage
                [(y - stroked.top) as usize * stroked.width + (x - stroked.left) as usize]
        };
        let middle = filled.top + filled.height as i32 / 2;
        assert_eq!(at(filled.left + 5, middle), 0, "the inside stays empty");
        assert!(at(filled.left, middle) > 240, "the left edge is solid");
    }

    // the synthetic font with a wght axis from 100 to 900, default 400, whose heaviest end
    // moves the square's lower right corner 100 units right, its upper left corner 50 units
    // up, and the advance phantom point 100 units right; with an HVAR table the advance grows
    // by 50 instead, and a kern of -100 between two squares, which GDEF's copy of the same
    // variation store moves by 50 too
    fn synthetic_variable_font(hvar: bool) -> Vec<u8> {
        synthetic_axis_font(b"wght", [100, 400, 900], hvar)
    }

    fn synthetic_axis_font(tag: &[u8; 4], range: [i32; 3], hvar: bool) -> Vec<u8> {
        let mut fvar = Vec::new();
        for value in [1_u16, 0, 16, 2, 1, 20, 0, 8] {
            fvar.extend_from_slice(&value.to_be_bytes());
        }
        fvar.extend_from_slice(tag);
        for value in range {
            fvar.extend_from_slice(&(value << 16).to_be_bytes());
        }
        fvar.extend_from_slice(&[0, 0, 1, 0]);
        // points 1, 3 and phantom 5; point 3 is touched with no x delta, so IUP moves point 2
        // with point 1 and leaves point 0
        let serialized = [3, 0x02, 1, 2, 2, 0x02, 100, 0, 100, 0x02, 0, 50, 0];
        let mut glyph = Vec::new();
        for value in [1_u16, 10, serialized.len() as u16, 0xA000, 0x4000] {
            glyph.extend_from_slice(&value.to_be_bytes());
        }
        glyph.extend_from_slice(&serialized);
        glyph.push(0);
        let mut gvar = Vec::new();
        gvar.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        for value in [1_u16, 0] {
            gvar.extend_from_slice(&value.to_be_bytes());
        }
        gvar.extend_from_slice(&26_u32.to_be_bytes());
        for value in [2_u16, 0] {
            gvar.extend_from_slice(&value.to_be_bytes());
        }
        gvar.extend_from_slice(&26_u32.to_be_bytes());
        for value in [0_u16, 0, glyph.len() as u16 / 2] {
            gvar.extend_from_slice(&value.to_be_bytes());
        }
        gvar.extend_from_slice(&glyph);
        let mut extra: Vec<(&[u8; 4], Vec<u8>)> = vec![(b"fvar", fvar), (b"gvar", gvar)];
        if hvar {
            let mut store = Vec::new();
            store.extend_from_slice(&1_u16.to_be_bytes());
            store.extend_from_slice(&12_u32.to_be_bytes());
            store.extend_from_slice(&1_u16.to_be_bytes());
            store.extend_from_slice(&22_u32.to_be_bytes());
            for value in [1_u16, 1, 0, 0x4000, 0x4000, 2, 0, 1, 0] {
                store.extend_from_slice(&value.to_be_bytes());
            }
            store.extend_from_slice(&[0, 50]);
            let mut table = Vec::new();
            table.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
            for value in [20_u32, 0, 0, 0] {
                table.extend_from_slice(&value.to_be_bytes());
            }
            table.extend_from_slice(&store);
            extra.push((b"HVAR", table));
            let mut metrics = Vec::new();
            for value in [1_u16, 0, 0, 8, 2, 28] {
                metrics.extend_from_slice(&value.to_be_bytes());
            }
            for tag in [b"cpht", b"xhgt"] {
                metrics.extend_from_slice(tag);
                metrics.extend_from_slice(&1_u32.to_be_bytes());
            }
            metrics.extend_from_slice(&store);
            extra.push((b"MVAR", metrics));
            let mut gdef = Vec::new();
            for value in [1_u16, 3, 0, 0, 0, 0, 0] {
                gdef.extend_from_slice(&value.to_be_bytes());
            }
            gdef.extend_from_slice(&18_u32.to_be_bytes());
            gdef.extend_from_slice(&store);
            extra.push((b"GDEF", gdef));
            extra.push((b"GPOS", square_kern(true)));
        }
        synthetic_font_with(extra)
    }

    // a kern feature whose one pair lookup kerns the square against itself by -100, varied
    // through a device table at the end when the font varies
    fn square_kern(varied: bool) -> Vec<u8> {
        let mut gpos = Vec::new();
        gpos.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        for value in [10_u16, 30, 44, 1] {
            gpos.extend_from_slice(&value.to_be_bytes());
        }
        gpos.extend_from_slice(b"DFLT");
        for value in [8_u16, 4, 0, 0, 0xFFFF, 1, 0, 1] {
            gpos.extend_from_slice(&value.to_be_bytes());
        }
        gpos.extend_from_slice(b"kern");
        for value in [8_u16, 0, 1, 0, 1, 4, 2, 0, 1, 8] {
            gpos.extend_from_slice(&value.to_be_bytes());
        }
        let kern = (-100_i16) as u16;
        let pair: &[u16] = if varied {
            &[
                1, 20, 0x0044, 0, 1, 12, 1, 1, kern, 26, 1, 1, 1, 0, 1, 0x8000,
            ]
        } else {
            &[1, 18, 0x0004, 0, 1, 12, 1, 1, kern, 1, 1, 1]
        };
        for value in pair {
            gpos.extend_from_slice(&value.to_be_bytes());
        }
        gpos
    }

    // the synthetic font with its square drawn for the space too, kerned against itself, so
    // a space kerns against the letters on either side of it
    pub(crate) fn space_kerning_font() -> Vec<u8> {
        let mut drawn = [0; 34];
        drawn[0] = 1;
        drawn[33] = 1;
        squares_font(drawn, (b"GPOS", square_kern(false)))
    }

    // squares for everything up to the A, and the narrower missing glyph for each that stands
    // between two others
    pub(crate) fn contextual_font() -> Vec<u8> {
        let mut gsub = Vec::new();
        gsub.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        for value in [10_u16, 30, 44, 1] {
            gsub.extend_from_slice(&value.to_be_bytes());
        }
        gsub.extend_from_slice(b"DFLT");
        for value in [8_u16, 4, 0, 0, 0xFFFF, 1, 0, 1] {
            gsub.extend_from_slice(&value.to_be_bytes());
        }
        gsub.extend_from_slice(b"calt");
        let lookups = [8_u16, 0, 1, 0, 2, 6, 40];
        let chained = [6_u16, 0, 1, 8, 3, 1, 20, 1, 20, 1, 20, 1, 0, 1, 1, 1, 1];
        let narrower = [1_u16, 0, 1, 8, 1, 6, (-1_i16) as u16, 1, 1, 1];
        for value in lookups.iter().chain(&chained).chain(&narrower) {
            gsub.extend_from_slice(&value.to_be_bytes());
        }
        squares_font([1; 34], (b"GSUB", gsub))
    }

    // the glyphs for the characters from the space to the A
    fn squares_font(drawn: [u16; 34], layout: (&[u8; 4], Vec<u8>)) -> Vec<u8> {
        let mut cmap = Vec::new();
        for value in [0_u16, 1, 3, 1] {
            cmap.extend_from_slice(&value.to_be_bytes());
        }
        cmap.extend_from_slice(&12_u32.to_be_bytes());
        for value in [6_u16, 78, 0, 0x20, 34].iter().chain(&drawn) {
            cmap.extend_from_slice(&value.to_be_bytes());
        }
        synthetic_font_with(vec![(b"cmap", cmap), layout])
    }

    fn weight(weight: u16) -> FontStyle {
        FontStyle {
            weight,
            ..FontStyle::NORMAL
        }
    }

    fn weights(low: u16, high: u16) -> FaceRange {
        FaceRange {
            weights: Some((low, high)),
            stretch: None,
            italic: false,
        }
    }

    #[test]
    fn variable_metrics_follow_the_primary_instance_and_the_declared_range() {
        let fonts = FontSet::builtin();
        let face = Rc::new(FontFace::parse(synthetic_variable_font(true)).unwrap());
        fonts.add_web_face("Ranged", weights(400, 650), Vec::new(), face.clone());
        let stack = intern_font_stack("Ranged");
        for (requested, delta) in [(400, 0.0), (550, 15.0), (900, 25.0), (400, 0.0)] {
            let metrics = fonts.metrics(stack, 1000.0, weight(requested));
            assert_eq!(metrics.x_height(), face.x_height(1000.0) + delta);
            assert_eq!(metrics.cap_height(), face.cap_height(1000.0) + delta);
        }
    }

    #[test]
    fn variable_instances_move_points_and_advances_with_gvar() {
        let face = Rc::new(FontFace::parse(synthetic_variable_font(false)).expect("font"));
        assert_eq!(face.weight_range(), (100, 900));
        let heaviest = face.instance(weight(900), weights(100, 900));
        assert!(!Rc::ptr_eq(&heaviest, &face));
        assert!(Rc::ptr_eq(
            &heaviest,
            &face.instance(weight(900), weights(100, 900))
        ));
        assert!(Rc::ptr_eq(
            &face.instance(weight(400), weights(100, 900)),
            &face
        ));
        assert_eq!(heaviest.weight(), 900);
        let corners = |face: &FontFace| {
            face.outline(1).expect("outline").contours[0]
                .iter()
                .map(|point| (point.x, point.y))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            corners(&face),
            vec![(100.0, 0.0), (600.0, 0.0), (600.0, 700.0), (100.0, 700.0)]
        );
        assert_eq!(
            corners(&heaviest),
            vec![(100.0, 0.0), (700.0, 0.0), (700.0, 750.0), (100.0, 750.0)]
        );
        assert_eq!(heaviest.advance(1, 1000.0), 700.0);
        let middle = face.instance(weight(650), weights(100, 900));
        assert_eq!(middle.advance(1, 1000.0), 650.0);
        assert_eq!(corners(&middle)[2], (650.0, 725.0));

        let hvar = Rc::new(FontFace::parse(synthetic_variable_font(true)).expect("font"));
        assert_eq!(
            hvar.instance(weight(900), weights(100, 900))
                .advance(1, 1000.0),
            650.0
        );
        let kerned = |face: &FontFace| {
            crate::shaping::Shaper::new(face)
                .shape(&['A', 'A'], &[])
                .iter()
                .map(|glyph| glyph.advance)
                .collect::<Vec<_>>()
        };
        assert_eq!(kerned(&hvar), vec![500.0, 600.0]);
        assert_eq!(
            kerned(&hvar.instance(weight(900), weights(100, 900))),
            vec![600.0, 650.0]
        );
    }

    #[test]
    fn frames_share_what_is_known_of_text_while_they_have_no_web_faces() {
        let page = FontSet::new(Rc::new(fixture("ceri-test.ttf")), None);
        let frame = page.without_web_faces();
        let stack = FontStack::default();
        let shape = |fonts: &FontSet| fonts.shape("AB", stack, 10.0, FontStyle::NORMAL, true);
        let known = shape(&page);
        assert!(Rc::ptr_eq(&known, &shape(&frame)));
        let face = Rc::new(fixture("ceri-features.ttf"));
        frame.add_web_face("Own", FaceRange::default(), Vec::new(), face);
        assert!(!Rc::ptr_eq(&known, &shape(&frame)));
        assert!(Rc::ptr_eq(&known, &shape(&page)));
        frame.clear_web_faces();
        assert!(Rc::ptr_eq(&known, &shape(&frame)));
    }

    #[test]
    fn font_weight_picks_the_wght_axis_within_the_font_face_range() {
        let fonts = FontSet::new(
            Rc::new(FontFace::parse(synthetic_font()).expect("font")),
            None,
        );
        let variable = || Rc::new(FontFace::parse(synthetic_variable_font(false)).expect("font"));
        fonts.add_web_face("Ranged", weights(400, 650), Vec::new(), variable());
        fonts.add_web_face("Open", FaceRange::default(), Vec::new(), variable());
        let ranged = intern_font_stack("Ranged");
        let open = intern_font_stack("Open");
        // 900 clamps to 650, halfway up the axis, and draws without synthetic bold
        assert_eq!(fonts.measure("A", ranged, 1000.0, weight(900)), 650.0);
        assert_eq!(fonts.measure("A", ranged, 1000.0, weight(300)), 600.0);
        // without a font-weight descriptor the rule covers the whole axis
        assert_eq!(fonts.measure("A", open, 1000.0, weight(900)), 700.0);
        let settings = FontStyle {
            variations: parse_font_variations("\"wght\" 650").expect("settings"),
            ..FontStyle::NORMAL
        };
        assert_eq!(fonts.measure("A", open, 1000.0, settings), 650.0);

        let chosen = ChosenFace::new(&variable(), weight(900), weights(100, 900));
        assert!(!chosen.synthetic_bold);
        let ranged_light = ChosenFace::new(&variable(), weight(900), weights(100, 500));
        assert!(ranged_light.synthetic_bold);
    }

    #[test]
    fn a_face_is_as_bold_and_slanted_as_its_rule_says() {
        let italic = FontStyle {
            italic: true,
            ..weight(700)
        };
        let synthetic = |used_for| {
            let chosen = ChosenFace::new(&Rc::new(fixture("ceri-test.ttf")), italic, used_for);
            (chosen.synthetic_bold, chosen.synthetic_italic)
        };
        assert_eq!(synthetic(FaceRange::default()), (true, true));
        assert_eq!(synthetic(weights(100, 1000)), (false, true));
        assert_eq!(synthetic(weights(600, 600)), (false, true));
        assert_eq!(synthetic(weights(100, 550)), (true, true));
        let slanted = FaceRange {
            italic: true,
            ..FaceRange::default()
        };
        assert_eq!(synthetic(slanted), (true, false));
        let unsynthesized = FontStyle {
            features: FontFeatures {
                no_synthesis: parse_font_synthesis("small-caps").expect("synthesis"),
                ..FontFeatures::default()
            },
            ..italic
        };
        let chosen = ChosenFace::new(
            &Rc::new(fixture("ceri-test.ttf")),
            unsynthesized,
            FaceRange::default(),
        );
        assert_eq!(
            (chosen.synthetic_bold, chosen.synthetic_italic),
            (false, false)
        );
        assert_eq!(parse_font_synthesis("style  weight"), Some(0b100));
        assert_eq!(parse_font_synthesis("weight weight"), None);
        assert_eq!(parse_font_synthesis("position"), None);
    }

    #[test]
    fn font_stretch_picks_the_wdth_axis_and_the_nearest_face() {
        let fonts = FontSet::new(
            Rc::new(FontFace::parse(synthetic_font()).expect("font")),
            None,
        );
        let add = |family, stretch, font| {
            let used_for = FaceRange {
                weights: None,
                stretch,
                italic: false,
            };
            let face = Rc::new(FontFace::parse(font).expect("font"));
            fonts.add_web_face(family, used_for, Vec::new(), face);
        };
        let axis = || synthetic_axis_font(b"wdth", [75, 100, 125], false);
        let width = |family, stretch| {
            let style = FontStyle {
                stretch,
                ..FontStyle::NORMAL
            };
            fonts.measure("A", intern_font_stack(family), 1000.0, style)
        };
        add("Open", None, axis());
        assert_eq!(width("Open", 10_000), 600.0);
        assert_eq!(width("Open", 11_250), 650.0);
        assert_eq!(width("Open", 20_000), 700.0);
        add("Ranged", Some((10_000, 11_250)), axis());
        assert_eq!(width("Ranged", 12_500), 650.0);
        // the plain face is 600 wide, the axis at 125% 700
        add("Pair", Some((7_500, 7_500)), synthetic_font());
        add("Pair", Some((12_500, 12_500)), axis());
        assert_eq!(width("Pair", 10_000), 600.0);
        assert_eq!(width("Pair", 10_500), 700.0);
        assert_eq!(width("Pair", 5_000), 600.0);
    }

    #[test]
    fn font_variation_settings_parse_quoted_tags_and_numbers() {
        assert_eq!(
            parse_font_variations("normal"),
            Some(FontVariations::default())
        );
        let settings = parse_font_variations("'wght' 450, \"opsz\" 12.5").expect("settings");
        assert_eq!(
            parse_font_variations("\"wght\" 450,'opsz' 12.5"),
            Some(settings)
        );
        assert_eq!(
            font_variation_values(settings).to_vec(),
            vec![(*b"wght", 450.0), (*b"opsz", 12.5)]
        );
        assert_eq!(parse_font_variations("\"wg\" 1"), None);
        assert_eq!(parse_font_variations("\"wght\""), None);
        assert_eq!(parse_font_variations("wght 400"), None);
    }

    fn fixture(name: &str) -> FontFace {
        let path = format!("{}/tests/fixtures/fonts/{name}", env!("CARGO_MANIFEST_DIR"));
        FontFace::parse(std::fs::read(&path).expect("fixture font should exist"))
            .unwrap_or_else(|error| panic!("{name} should parse: {error}"))
    }

    #[test]
    fn curves_split_into_the_steps_freetype_draws() {
        let steps = |control: (f32, f32)| {
            let mut segments = Vec::new();
            flatten_quadratic((0.0, 0.0), control, (20.0, 0.0), &mut segments);
            segments.len()
        };
        assert_eq!(steps((10.0, 0.1)), 1);
        assert_eq!(steps((10.0, 10.0)), 16);
        assert_eq!(steps((10.0, 2.0)), 4);
    }

    #[test]
    fn autohinting_lifts_ascenders_onto_the_pixel_grid() {
        let face = fixture("ceri-test.ttf");
        let glyph = face.glyph_for('f');
        let outline = face.outline(glyph).expect("f should have an outline");
        let top = |outline: &Outline| {
            outline
                .contours
                .iter()
                .flatten()
                .fold(f32::MIN, |top, point| top.max(point.y))
        };
        let metrics = face
            .autohint()
            .expect("the fixture should have a blue zone");
        for size in [11.0, 13.0, 15.5, 27.0] {
            let hinted = metrics.hint(glyph, &outline, size).expect("f is latin");
            assert_eq!(top(&hinted).fract(), 0.0, "{size}px");
            assert!(
                (top(&hinted) - top(&outline) * size / face.units_per_em()).abs() < 1.0,
                "{size}px"
            );
        }
    }

    #[test]
    fn a_pen_left_of_zero_rasterizes_at_its_own_quarter_pixel() {
        let fonts = FontSet::new(Rc::new(fixture("ceri-test.ttf")), None);
        let chosen = fonts
            .face_for('A', intern_font_stack("Ceri Test"), FontStyle::NORMAL)
            .expect("the fixture covers A");
        let glyph = chosen.face.glyph_for('A');
        let bitmap = |x| {
            fonts
                .glyph_bitmap(&chosen, glyph, 20.0, x, 0.0)
                .expect("A rasterizes")
        };
        assert!(Rc::ptr_eq(&bitmap(2.25), &bitmap(-0.75)));
        assert!(!Rc::ptr_eq(&bitmap(2.25), &bitmap(2.5)));
    }

    #[test]
    fn synthetic_bold_thickens_glyphs_but_keeps_their_advances() {
        let fonts = FontSet::new(Rc::new(fixture("ceri-test.ttf")), None);
        let stack = intern_font_stack("Ceri Test");
        let bold = fonts.face_for('A', stack, weight(700)).expect("A");
        assert!(bold.synthetic_bold);
        assert_eq!(
            fonts.measure("AA", stack, 20.0, weight(700)),
            fonts.measure("AA", stack, 20.0, FontStyle::NORMAL)
        );
        assert_eq!(
            fonts.advance('A', stack, 20.0, weight(700)),
            fonts.advance('A', stack, 20.0, FontStyle::NORMAL)
        );
        let regular = fonts.face_for('A', stack, FontStyle::NORMAL).expect("A");
        let glyph = regular.face.glyph_for('A');
        let thick = fonts
            .glyph_bitmap(&bold, glyph, 20.0, 0.0, 0.0)
            .expect("bold A");
        let thin = fonts
            .glyph_bitmap(&regular, glyph, 20.0, 0.0, 0.0)
            .expect("A");
        // every edge moves out by 0.37 of a pixel, so a pixel row or column joins on each side
        assert_eq!((thick.left, thick.top), (thin.left - 1, thin.top - 1));
        assert_eq!(
            (thick.width, thick.height),
            (thin.width + 2, thin.height + 2)
        );
        let edge = thick.coverage[thick.width * 5];
        assert!((90..=100).contains(&edge), "{edge}");
    }

    #[test]
    fn truetype_cff_woff_and_woff2_files_give_the_same_glyphs() {
        let faces = [
            "ceri-test.ttf",
            "ceri-test.otf",
            "ceri-test.woff",
            "ceri-test.woff2",
        ]
        .map(fixture);
        for face in &faces {
            assert_eq!(face.units_per_em(), 1000.0);
            assert_eq!(face.weight(), 400);
            assert!(face.has_glyph('A') && !face.has_glyph('Z'));
            assert_eq!(face.advance(face.glyph_for('A'), 1000.0), 600.0);
            let bitmap = rasterize(
                &face.outline(face.glyph_for('A')).expect("A has an outline"),
                0.05,
                0.0,
            )
            .expect("A rasterizes");
            // the left stem of the A is solid
            let row = bitmap.height / 2;
            assert!(bitmap.coverage[row * bitmap.width + 1] > 200);
        }
    }

    #[test]
    fn a_font_face_rules_features_give_way_to_the_texts_own() {
        let width = |face: &str, text: &str| {
            let parsed = |value| parse_feature_settings(value).expect("settings");
            let adjust = FaceAdjust {
                features: parsed(face),
                ..FaceAdjust::default()
            };
            let font = FontFace::parse(space_kerning_font())
                .expect("font")
                .adjusted(adjust);
            let mut style = FontStyle::NORMAL;
            style.features.settings = parsed(text);
            FontSet::new(Rc::new(font), None).measure("AA", FontStack::default(), 10.0, style)
        };
        assert_eq!(width("normal", "normal"), 11.0);
        assert_eq!(width("'kern' 0", "normal"), 12.0);
        assert_eq!(width("'kern' 0", "'kern' 1"), 11.0);
    }

    #[test]
    fn shaping_applies_ligatures_and_kerning_from_the_font() {
        let fonts = FontSet::new(Rc::new(fixture("ceri-test.otf")), None);
        let stack = intern_font_stack("Ceri Test");
        // f and i join into one 700 unit ligature; A and B kern by -100
        assert_eq!(fonts.measure("fi", stack, 1000.0, FontStyle::NORMAL), 700.0);
        assert_eq!(
            fonts.measure("AB", stack, 1000.0, FontStyle::NORMAL),
            1100.0
        );
        let spaced = fonts.shape("fi", stack, 1000.0, FontStyle::NORMAL, false);
        assert_eq!(
            spaced.glyphs.len(),
            2,
            "without ligatures each letter keeps its glyph"
        );
        let woff2 = FontSet::new(Rc::new(fixture("ceri-test.woff2")), None);
        assert_eq!(
            woff2.measure("fiAB", stack, 1000.0, FontStyle::NORMAL),
            1800.0
        );
    }

    #[test]
    fn small_capitals_are_capitals_at_seven_tenths_of_the_size() {
        let fonts = FontSet::new(Rc::new(fixture("ceri-test.woff2")), None);
        let stack = intern_font_stack("Ceri Test");
        let width = |text: &str, capitals: Capitals| {
            let features = FontFeatures {
                capitals,
                ..FontFeatures::default()
            };
            let style = FontStyle {
                features,
                ..FontStyle::NORMAL
            };
            fonts.measure(text, stack, 1000.0, style)
        };
        let [a, b] = ["A", "B"].map(|letter| width(letter, Capitals::Normal));
        for (text, capitals, wanted) in [
            ("Ab", Capitals::Normal, a + width("b", Capitals::Normal)),
            ("Ab", Capitals::Small, a + 0.7 * b),
            ("aB", Capitals::Small, 0.7 * a + b),
            (
                "Ab",
                Capitals::AllSmall,
                0.7 * width("AB", Capitals::Normal),
            ),
        ] {
            let drawn = width(text, capitals);
            assert!(
                (drawn - wanted).abs() < 1.0,
                "{text} {capitals:?}: {drawn} {wanted}"
            );
        }
    }

    fn features(ligatures: &str, numeric: &str, settings: &str) -> FontStyle {
        FontStyle {
            features: FontFeatures {
                ligatures: parse_variant_ligatures(ligatures).expect("ligatures"),
                numeric: parse_variant_numeric(numeric).expect("numeric"),
                no_kerning: false,
                settings: parse_feature_settings(settings).expect("settings"),
                no_synthesis: 0,
                capitals: Capitals::Normal,
            },
            ..FontStyle::NORMAL
        }
    }

    #[test]
    fn css_font_features_turn_lookups_on_and_off_in_lookup_order() {
        let fonts = FontSet::new(Rc::new(fixture("ceri-features.ttf")), None);
        let stack = intern_font_stack("Ceri Features");
        let glyphs = |style: FontStyle| {
            fonts
                .shape("10", stack, 1000.0, style, true)
                .glyphs
                .iter()
                .map(|glyph| (glyph.glyph, glyph.advance))
                .collect::<Vec<_>>()
        };
        assert_eq!(glyphs(FontStyle::NORMAL), vec![(3, 300.0), (2, 600.0)]);
        let tabular = features("normal", "tabular-nums slashed-zero", "normal");
        assert_eq!(glyphs(tabular), vec![(5, 600.0), (4, 600.0)]);
        // ss01's lookup comes first in the font, so it takes the one before tnum can
        let both = features("normal", "normal", "\"tnum\", 'ss01' on");
        assert_eq!(glyphs(both), vec![(6, 400.0), (2, 600.0)]);
        // font-feature-settings applies after the variant properties
        let overridden = features("normal", "tabular-nums", "\"tnum\" 0");
        assert_eq!(glyphs(overridden), vec![(3, 300.0), (2, 600.0)]);
        // an alternate substitution takes the value as a one based index
        let zero = |settings: &str| glyphs(features("normal", "normal", settings))[1];
        assert_eq!(zero("'salt'"), (4, 600.0));
        assert_eq!(zero("'salt' 2"), (5, 600.0));
        assert_eq!(zero("'salt' 3"), (2, 600.0));
        assert_eq!(zero("'salt' off"), (2, 600.0));

        let fonts = FontSet::new(Rc::new(fixture("ceri-test.ttf")), None);
        let stack = intern_font_stack("Ceri Test");
        let measure = |text: &str, style: FontStyle, ligatures: bool| {
            fonts.shape(text, stack, 1000.0, style, ligatures).width
        };
        assert_eq!(
            measure("fi", features("none", "normal", "normal"), true),
            1200.0
        );
        assert_eq!(
            measure(
                "fi",
                features("no-common-ligatures", "normal", "normal"),
                true
            ),
            1200.0
        );
        assert_eq!(
            measure("fi", features("normal", "normal", "'liga' off"), true),
            1200.0
        );
        // letter spacing drops ligatures unless font-feature-settings asks for them again
        assert_eq!(measure("fi", FontStyle::NORMAL, false), 1200.0);
        assert_eq!(
            measure("fi", features("normal", "normal", "'liga'"), false),
            700.0
        );
        // letter spacing also wins over discretionary ligatures
        assert!(
            features("discretionary-ligatures", "normal", "normal")
                .features
                .overrides(false)
                .ends_with(&[(*b"dlig", 0), (*b"hlig", 0)])
        );
        let unkerned = FontStyle {
            features: FontFeatures {
                no_kerning: true,
                ..FontFeatures::default()
            },
            ..FontStyle::NORMAL
        };
        assert_eq!(measure("AB", unkerned, true), 1200.0);
        assert_eq!(
            measure("AB", features("normal", "normal", "\"kern\" 0"), true),
            1200.0
        );
        assert_eq!(measure("AB", FontStyle::NORMAL, true), 1100.0);
    }

    #[test]
    fn font_variant_and_feature_settings_parse_as_css_fonts_4_says() {
        assert_eq!(parse_variant_numeric("normal"), Some(0));
        assert_eq!(
            parse_variant_numeric("Tabular-Nums  ordinal"),
            parse_variant_numeric("ordinal tabular-nums")
        );
        assert_eq!(
            parse_variant_numeric("tabular-nums proportional-nums"),
            None
        );
        assert_eq!(parse_variant_numeric("lining-nums lining-nums"), None);
        assert_eq!(parse_variant_numeric(""), None);
        assert_eq!(parse_variant_numeric("tabular-nums bold"), None);
        assert_eq!(parse_variant_ligatures("none"), Some(0b1010_1010));
        assert_eq!(
            parse_variant_ligatures("no-common-ligatures discretionary-ligatures"),
            Some(0b0000_0110)
        );
        assert_eq!(parse_variant_ligatures("contextual no-contextual"), None);
        assert_eq!(parse_variant_ligatures("none common-ligatures"), None);
        let numeric = FontFeatures {
            numeric: parse_variant_numeric("oldstyle-nums stacked-fractions slashed-zero")
                .expect("numeric"),
            ..FontFeatures::default()
        };
        assert_eq!(
            numeric.overrides(true),
            vec![(*b"onum", 1), (*b"afrc", 1), (*b"zero", 1)]
        );

        assert_eq!(
            parse_feature_settings(" normal "),
            Some(FontFeatureSettings::default())
        );
        let settings =
            parse_feature_settings("\"tnum\", 'liga' 0, \"ss01\" OFF, 'salt' 3").expect("settings");
        assert_eq!(
            tag_list(settings.0).to_vec(),
            vec![
                (*b"tnum", 1.0),
                (*b"liga", 0.0),
                (*b"ss01", 0.0),
                (*b"salt", 3.0)
            ]
        );
        for invalid in [
            "tnum",
            "\"tnu\"",
            "\"tnum\" -1",
            "\"tnum\" 1.5",
            "\"tnum\" yes",
            "\"t\u{e9}m\"",
            "\"tnum\",",
        ] {
            assert_eq!(parse_feature_settings(invalid), None, "{invalid}");
        }
        let many = vec!["'tnum'"; MAX_TAG_SETTINGS + 1].join(",");
        assert_eq!(parse_feature_settings(&many), None);
        assert!(parse_feature_settings(&many[7..]).is_some());
    }

    #[test]
    fn font_set_measures_with_the_face_and_falls_back_to_the_builtin_metrics() {
        let face = Rc::new(FontFace::parse(synthetic_font()).expect("font"));
        let fonts = FontSet::new(face, None);
        let stack = intern_font_stack("Test Face, sans-serif");
        assert!(!fonts.is_builtin());
        assert!((fonts.measure("AA", stack, 100.0, FontStyle::NORMAL) - 120.0).abs() < 0.01);
        assert!(fonts.glyph('A', stack, 20.0, FontStyle::NORMAL).is_some());

        let builtin = FontSet::builtin();
        assert!(builtin.is_builtin());
        assert_eq!(builtin.measure("AAA", stack, 12.0, FontStyle::NORMAL), 18.0);
        assert_eq!(builtin.line_height(stack, 16.0), 20.0);
        assert!(builtin.glyph('A', stack, 16.0, FontStyle::NORMAL).is_none());
    }

    #[test]
    fn font_stacks_intern_by_family_list_and_resolve_in_order() {
        let first = intern_font_stack("\"Aptos Narrow\", Tahoma, sans-serif");
        let same = intern_font_stack("aptos narrow , tahoma , sans-serif");
        let other = intern_font_stack("Consolas, monospace");
        assert_eq!(first, same);
        assert_ne!(first, other);
        assert_eq!(
            font_stack_families(first)
                .expect("stack should resolve")
                .to_vec(),
            vec![
                "aptos narrow".to_string(),
                "tahoma".to_string(),
                "sans-serif".to_string()
            ]
        );
        assert!(font_stack_families(FontStack::default()).is_none());

        struct OnlyTahoma(Rc<FontFace>);
        impl FontSource for OnlyTahoma {
            fn face(&self, family: &str, _style: FontStyle) -> Option<Rc<FontFace>> {
                (family == "tahoma").then(|| self.0.clone())
            }
        }

        let face = Rc::new(FontFace::parse(synthetic_font()).expect("font"));
        let fonts = FontSet::from_source(Rc::new(OnlyTahoma(face)));
        assert!((fonts.measure("A", first, 1000.0, FontStyle::NORMAL) - 600.0).abs() < 0.01);
        // an unavailable stack falls back to the builtin metrics rather than measuring zero
        assert_eq!(
            fonts.measure("A", other, 1000.0, FontStyle::NORMAL),
            builtin_advance(1000.0)
        );
    }

    fn in_place(key: &str, loader: impl Fn() -> Option<Rc<FontFace>> + 'static) -> WebFontSource {
        WebFontSource {
            key: key.to_string(),
            sender: None,
            loader: Box::new(move |_| Poll::Ready(loader())),
            display: FontDisplay::Block,
        }
    }

    #[test]
    fn installed_families_are_opened_only_as_the_stack_needs_them() {
        struct Installed {
            names: RefCell<Vec<String>>,
            face: Rc<FontFace>,
        }
        impl FontSource for Installed {
            fn face(&self, family: &str, _: FontStyle) -> Option<Rc<FontFace>> {
                self.names.borrow_mut().push(family.into());
                (family == "first").then(|| self.face.clone())
            }
        }
        let source = Rc::new(Installed {
            names: RefCell::default(),
            face: Rc::new(FontFace::parse(synthetic_font()).unwrap()),
        });
        let fonts = FontSet::from_source(source.clone());
        let stack = intern_font_stack("Absent, First, Later");
        assert_eq!(fonts.measure("AA", stack, 100.0, FontStyle::NORMAL), 120.0);
        fonts.line_height(stack, 16.0);
        assert_eq!(&*source.names.borrow(), &["absent", "first"]);
        for _ in 0..2 {
            fonts.face_for('B', stack, FontStyle::NORMAL);
        }
        assert_eq!(
            &*source.names.borrow(),
            &["absent", "first", "later", "serif"]
        );
    }

    #[test]
    fn a_missing_glyph_does_not_fetch_unrelated_web_families() {
        let fonts = FontSet::from_source(Rc::new(SingleFaceSource {
            regular: Rc::new(FontFace::parse(synthetic_font()).unwrap()),
            bold: None,
        }));
        let calls = Rc::new(Cell::new(0));
        for n in 0..32 {
            let count = calls.clone();
            let family = format!("Other{n}");
            fonts.add_lazy_web_face(
                &family,
                weights(400, 400),
                vec![],
                in_place(&family, move || {
                    count.set(count.get() + 1);
                    None
                }),
                &LoadedFaces::default(),
            );
        }
        fonts.face_for('B', intern_font_stack("First"), FontStyle::NORMAL);
        assert_eq!(calls.get(), 0);
        fonts.face_for('B', intern_font_stack("Other7"), FontStyle::NORMAL);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn matching_chooses_one_weight_and_checks_later_ranges_first() {
        let fonts = FontSet::builtin();
        let first = Rc::new(FontFace::parse(synthetic_font()).unwrap());
        let later = Rc::new(FontFace::parse(synthetic_font()).unwrap());
        let range = vec![(0, 127)];
        for weight in [300, 500, 700] {
            fonts.add_web_face(
                "Sample",
                weights(weight, weight),
                range.clone(),
                first.clone(),
            );
        }
        fonts.add_web_face("Sample", weights(500, 500), range, later.clone());
        let stack = intern_font_stack("Sample");
        let matches = |value| fonts.faces_for_text("sample", weight(value), "A");
        assert_eq!(matches(350), [0]);
        assert_eq!(matches(400), [1, 3]);
        assert_eq!(matches(550), [2]);
        let face = fonts.face_for('A', stack, weight(500)).unwrap();
        assert!(Rc::ptr_eq(&face.face, &later));
    }

    #[test]
    fn a_pending_font_only_requests_matching_weights_and_ranges() {
        let fonts = FontSet::from_source(Rc::new(SingleFaceSource {
            regular: Rc::new(FontFace::parse(synthetic_font()).unwrap()),
            bold: None,
        }));
        let requested = Rc::new(RefCell::new(Vec::new()));
        for (name, value, range) in [
            ("regular", 400, (0, 0x7f)),
            ("bold", 700, (0, 0x7f)),
            ("cjk", 400, (0x4e00, 0x9fff)),
        ] {
            let log = requested.clone();
            fonts.add_lazy_web_face(
                "Sample",
                weights(value, value),
                vec![range],
                WebFontSource {
                    key: name.to_owned(),
                    sender: None,
                    loader: Box::new(move |_| {
                        log.borrow_mut().push(name);
                        Poll::Pending
                    }),
                    display: FontDisplay::Swap,
                },
                &LoadedFaces::default(),
            );
        }
        let stack = intern_font_stack("Sample, system-ui");
        fonts.measure("AA", stack, 100.0, FontStyle::NORMAL);
        fonts.line_height(stack, 16.0);
        assert_eq!(&*requested.borrow(), &["regular"]);
        fonts.measure("AA", stack, 100.0, weight(700));
        assert_eq!(&*requested.borrow(), &["regular", "bold"]);
    }

    #[test]
    fn pending_faces_defer_downloads_but_allow_loaded_and_installed_fallbacks() {
        let local = Rc::new(FontFace::parse(synthetic_font()).unwrap());
        let fonts = FontSet::from_source(Rc::new(SingleFaceSource {
            regular: local.clone(),
            bold: None,
        }));
        let calls = Rc::new(RefCell::new(Vec::new()));
        let finish = Rc::new(Cell::new(false));
        for (name, ranges) in [
            ("First", vec![]),
            ("Second", vec![]),
            ("Letters", vec![(0x41, 0x5a)]),
        ] {
            let log = calls.clone();
            let finish = finish.clone();
            fonts.add_lazy_web_face(
                name,
                weights(400, 400),
                ranges,
                WebFontSource {
                    key: name.to_owned(),
                    sender: None,
                    loader: Box::new(move |_| {
                        log.borrow_mut().push(name);
                        if finish.get() && name == "First" {
                            Poll::Ready(None)
                        } else {
                            Poll::Pending
                        }
                    }),
                    display: FontDisplay::Swap,
                },
                &LoadedFaces::default(),
            );
        }
        let cached = Rc::new(FontFace::parse(synthetic_font()).unwrap());
        fonts.add_web_face("Cached", weights(400, 400), vec![], cached.clone());
        let stack = intern_font_stack("First, Second, Letters, Cached, system-ui");
        let glyph = |stack| fonts.face_for('A', stack, FontStyle::NORMAL).unwrap().face;
        assert!(Rc::ptr_eq(&glyph(stack), &cached));
        assert!(Rc::ptr_eq(
            &glyph(intern_font_stack("First, Second, system-ui")),
            &local
        ));
        fonts.line_height(stack, 20.0);
        assert_eq!(&*calls.borrow(), &["First"]);
        finish.set(true);
        assert!(fonts.settle_web_faces(false, std::iter::empty()));
        assert!(Rc::ptr_eq(&glyph(stack), &cached));
        assert_eq!(&*calls.borrow(), &["First", "First", "Second"]);
    }

    #[test]
    fn web_families_hide_installed_names_even_when_missing_or_out_of_range() {
        struct Installed(Rc<FontFace>);
        impl FontSource for Installed {
            fn face(&self, family: &str, _: FontStyle) -> Option<Rc<FontFace>> {
                assert_ne!(family, "bundled");
                (family == "next").then(|| self.0.clone())
            }
        }

        let face = Rc::new(FontFace::parse(synthetic_font()).unwrap());
        for ranges in [vec![], vec![(0x400, 0x4ff)]] {
            let fonts = FontSet::from_source(Rc::new(Installed(face.clone())));
            fonts.add_lazy_web_face(
                "Bundled",
                weights(400, 400),
                ranges,
                in_place("missing", || None),
                &LoadedFaces::default(),
            );
            let stack = intern_font_stack("Bundled, Next");
            let chosen = fonts.primary(stack, FontStyle::NORMAL).unwrap();
            assert!(Rc::ptr_eq(&chosen, &face));
        }
    }

    #[test]
    fn a_set_answers_for_what_was_laid_out_before_a_face_came() {
        struct Installed(Rc<FontFace>);
        impl FontSource for Installed {
            fn face(&self, family: &str, _: FontStyle) -> Option<Rc<FontFace>> {
                (family == "next").then(|| self.0.clone())
            }
        }
        let face = || Rc::new(FontFace::parse(synthetic_font()).unwrap());
        let (installed, web) = (face(), face());
        let fonts = FontSet::from_source(Rc::new(Installed(installed.clone())));
        let stack = intern_font_stack("Mine, Next");
        let chosen = || fonts.primary(stack, FontStyle::NORMAL).unwrap();
        assert!(Rc::ptr_eq(&chosen(), &installed));
        let (answers, changes) = (fonts.answers(), fonts.web_face_changes());
        fonts.add_web_face("Mine", weights(400, 400), Vec::new(), web.clone());
        let now = fonts.web_face_changes();
        assert!(Rc::ptr_eq(&chosen(), &web));
        {
            let _earlier = fonts.answer_as(answers, changes);
            assert!(Rc::ptr_eq(&chosen(), &installed));
            assert_eq!(fonts.web_face_changes(), changes);
        }
        assert!(Rc::ptr_eq(&chosen(), &web));
        assert_eq!(fonts.web_face_changes(), now);
    }

    #[test]
    fn the_users_families_stand_for_the_generic_ones() {
        struct Named(HashMap<&'static str, Rc<FontFace>>);
        impl FontSource for Named {
            fn face(&self, family: &str, _: FontStyle) -> Option<Rc<FontFace>> {
                self.0.get(family).cloned()
            }
        }
        let face = || Rc::new(FontFace::parse(synthetic_font()).unwrap());
        let faces = ["serif", "sans-serif", "monospace", "mine", "arial"];
        let named: HashMap<_, _> = faces.into_iter().map(|name| (name, face())).collect();
        let fonts = FontSet::from_source(Rc::new(Named(named.clone())));
        let pick = |fonts: &FontSet, name| {
            let face = (fonts.primary(intern_font_stack(name), FontStyle::NORMAL)).unwrap();
            faces
                .into_iter()
                .find(|name| Rc::ptr_eq(&face, &named[name]))
        };
        assert_eq!(pick(&fonts, "sans-serif"), Some("sans-serif"));
        assert_eq!(pick(&fonts, ""), Some("serif"));
        let before = fonts.web_face_changes();
        fonts.prefer(&FontFamilies {
            standard: "Arial".to_string(),
            sans_serif: "Mine".to_string(),
            monospace: "Not Here".to_string(),
            ..FontFamilies::default()
        });
        assert_ne!(fonts.web_face_changes(), before);
        for fonts in [&fonts, &fonts.without_web_faces()] {
            assert_eq!(pick(fonts, "sans-serif"), Some("mine"));
            assert_eq!(pick(fonts, "monospace"), Some("monospace"));
            assert_eq!(pick(fonts, "serif"), Some("serif"));
            assert_eq!(pick(fonts, "nowhere"), Some("arial"));
        }
    }

    #[test]
    fn quoted_web_families_leave_generic_and_default_fonts_alone() {
        let installed = Rc::new(FontFace::parse(synthetic_font()).unwrap());
        let web = Rc::new(FontFace::parse(synthetic_font()).unwrap());
        let fonts = FontSet::from_source(Rc::new(SingleFaceSource {
            regular: installed.clone(),
            bold: None,
        }));
        fonts.add_web_face("sans-serif", weights(400, 400), vec![], web.clone());
        fonts.add_lazy_web_face(
            "serif",
            weights(400, 400),
            vec![],
            in_place("broken", || None),
            &LoadedFaces::default(),
        );
        let pick = |name| {
            fonts
                .primary(intern_font_stack(name), FontStyle::NORMAL)
                .unwrap()
        };
        assert!(Rc::ptr_eq(&pick("'sans-serif'"), &web));
        for name in ["sans-serif", "serif", ""] {
            assert!(Rc::ptr_eq(&pick(name), &installed));
        }
    }

    #[test]
    fn lazy_web_faces_load_only_matching_unicode_ranges() {
        let fonts = FontSet::builtin();
        let latin_loads = Rc::new(Cell::new(0usize));
        let cyrillic_loads = Rc::new(Cell::new(0usize));
        let latin_count = latin_loads.clone();
        let cyrillic_count = cyrillic_loads.clone();
        fonts.add_lazy_web_face(
            "Lazy Face",
            weights(400, 400),
            vec![(0x0400, 0x04ff)],
            in_place("cyrillic", move || {
                cyrillic_count.set(cyrillic_count.get() + 1);
                FontFace::parse(synthetic_font()).ok().map(Rc::new)
            }),
            &LoadedFaces::default(),
        );
        fonts.add_lazy_web_face(
            "Lazy Face",
            weights(400, 400),
            vec![(0x0000, 0x00ff)],
            in_place("latin", move || {
                latin_count.set(latin_count.get() + 1);
                FontFace::parse(synthetic_font()).ok().map(Rc::new)
            }),
            &LoadedFaces::default(),
        );
        assert_eq!(latin_loads.get(), 0);
        assert_eq!(cyrillic_loads.get(), 0);

        let stack = intern_font_stack("Lazy Face");
        assert!((fonts.measure("AA", stack, 100.0, FontStyle::NORMAL) - 120.0).abs() < 0.01);
        assert_eq!(latin_loads.get(), 1);
        assert_eq!(cyrillic_loads.get(), 0);

        // line metrics pick the space-covering subset without touching unused ranges
        let _ = fonts.line_height(stack, 16.0);
        assert_eq!(latin_loads.get(), 1);
        assert_eq!(cyrillic_loads.get(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn fitted_advances_keep_positioning_across_batches() {
        let face = fixture("ceri-test.ttf");
        let dwrite = face.directwrite(false, false).unwrap();
        let base = crate::shaping::Shaper::new(&face).shape(&['A'; 67], &[]);
        assert_eq!(base.len(), 67);
        let mut glyphs = base.clone();
        let advance = face.advance_units(glyphs[66].glyph);
        glyphs[64].advance = 0.0;
        glyphs[65].advance = advance - 40.0;
        crate::dwrite::fitted_advances(&face, &dwrite, 10.0, 1.25, true, &mut glyphs);
        let scale = 12.5 / face.units_per_em();
        let snapped = glyphs[66].advance * scale;
        assert!(snapped > 0.0 && (snapped - snapped.round()).abs() < 0.0001);
        assert_eq!(glyphs[64].advance, 0.0);
        assert!(((glyphs[65].advance + 40.0) * scale - snapped).abs() < 0.0001);
        let mut design = base.clone();
        crate::dwrite::fitted_advances(&face, &dwrite, 10.0, 1.25, false, &mut design);
        assert_eq!(design, base);
    }

    #[test]
    fn glyph_advances_are_scaled_once_at_fractional_zoom() {
        let fonts = Rc::new(FontSet::new(
            Rc::new(FontFace::parse(synthetic_font()).unwrap()),
            None,
        ));
        let scale = 1.25;
        let _scale = super::use_fonts(fonts.clone(), scale);
        let text = "A".repeat(30);
        let stack = FontStack::default();
        let width = fonts.measure(&text, stack, 14.0, FontStyle::NORMAL);
        let size = super::pixel_size(14.0 * scale);
        let drawn = fonts.shape_at_size(&text, stack, size, FontStyle::NORMAL, true);
        assert!((drawn.width - 315.0).abs() < 0.001);
        assert!((drawn.width - width * scale).abs() < 0.001);
    }

    #[test]
    fn text_is_measured_at_a_hundredth_of_a_device_pixel() {
        for (size, drawn) in [(13.3333, 13.33), (18.72, 18.71), (16.1, 16.1), (16.0, 16.0)] {
            assert_eq!(super::drawn_size(size), drawn);
        }
        let _scale = super::use_fonts(super::active_fonts(), 2.0);
        assert!((super::drawn_size(13.3333) - 13.33).abs() < 0.0001);
        assert!((super::drawn_size(13.337) - 13.335).abs() < 0.0001);
    }

    #[test]
    fn builtin_stays_builtin_when_all_lazy_web_faces_fail_to_load() {
        let fonts = FontSet::builtin();
        let attempts = Rc::new(Cell::new(0usize));
        let count = attempts.clone();
        fonts.add_lazy_web_face(
            "Missing Face",
            weights(400, 400),
            Vec::new(),
            in_place("missing", move || {
                count.set(count.get() + 1);
                None
            }),
            &LoadedFaces::default(),
        );
        assert!(fonts.is_builtin());
        assert!(fonts.is_builtin());
        assert_eq!(attempts.get(), 1);
    }

    #[test]
    fn measure_width_matches_shape_for_ascii_and_fallbacks() {
        let fonts = FontSet::builtin();
        let stack = intern_font_stack("sans-serif");
        for text in ["", "Row 42", "#17", "AV To fi", "café", "a\tb"] {
            for ligatures in [true, false] {
                let shaped = fonts.shape(text, stack, 14.0, FontStyle::NORMAL, ligatures);
                let (width, count) =
                    fonts.measure_width(text, stack, 14.0, FontStyle::NORMAL, ligatures);
                assert_eq!(
                    width.to_bits(),
                    shaped.width.to_bits(),
                    "{text:?} {ligatures}"
                );
                assert_eq!(count, shaped.glyphs.len(), "{text:?} {ligatures}");
            }
        }
    }
}
