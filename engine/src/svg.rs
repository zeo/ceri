use crate::css::{
    Color, Cursor as PointerCursor, Display, Length, PointerEvents, SharedText, Style, Visibility,
};
use crate::dom::{Document, Element, Namespace, NodeId};
use crate::hashing::HashMap;
use crate::image::{Image, Picture};
use std::cell::RefCell;
use std::rc::Rc;

type Point = (f32, f32);
// a b c d e f, mapping (x, y) to (a x + c y + e, b x + d y + f)
pub(crate) type Affine = [f32; 6];
pub(crate) const IDENTITY: Affine = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

// elements drawn or expanded for one scene, so nested use references stay bounded
const MAX_SCENE_ELEMENTS: usize = 20_000;
const MAX_DEPTH: usize = 64;
// far more than a picture needs, and few enough that a small file cannot take all the memory
const MAX_FILTER_PRIMITIVES: usize = 1024;
const MAX_FILTER_RESULTS: usize = 512 * 1024 * 1024;
// group opacity deeper than this fades each shape instead of compositing a layer
const MAX_LAYERS: usize = 4;
const MAX_CURVE_STEPS: f32 = 256.0;
const TOLERANCE: f32 = 0.1;

// the svg properties, both as CSS and as presentation attributes
pub(crate) const PROPERTIES: &[&str] = &[
    "fill",
    "stroke",
    "stroke-width",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-dasharray",
    "stroke-dashoffset",
    "fill-rule",
    "clip-rule",
    "fill-opacity",
    "stroke-opacity",
    "vector-effect",
    "transform-box",
    "mask-type",
    "stop-color",
    "stop-opacity",
    "marker",
    "marker-start",
    "marker-mid",
    "marker-end",
    "text-anchor",
    "dominant-baseline",
    "color-interpolation-filters",
    "flood-color",
    "flood-opacity",
    "cx",
    "cy",
    "r",
    "rx",
    "ry",
    "x",
    "y",
    "d",
];

// attributes of svg elements that act as author style below every author rule
#[inline]
pub(crate) fn presentation_attribute_name(name: &str) -> Option<&'static str> {
    match name {
        "fill" => Some("fill"),
        "stroke" => Some("stroke"),
        "stroke-width" => Some("stroke-width"),
        "stroke-linecap" => Some("stroke-linecap"),
        "stroke-linejoin" => Some("stroke-linejoin"),
        "stroke-miterlimit" => Some("stroke-miterlimit"),
        "stroke-dasharray" => Some("stroke-dasharray"),
        "stroke-dashoffset" => Some("stroke-dashoffset"),
        "fill-rule" => Some("fill-rule"),
        "clip-rule" => Some("clip-rule"),
        "fill-opacity" => Some("fill-opacity"),
        "stroke-opacity" => Some("stroke-opacity"),
        "vector-effect" => Some("vector-effect"),
        "clip-path" => Some("clip-path"),
        "mask" => Some("mask"),
        "mask-type" => Some("mask-type"),
        "filter" => Some("filter"),
        "stop-color" => Some("stop-color"),
        "stop-opacity" => Some("stop-opacity"),
        "flood-color" => Some("flood-color"),
        "flood-opacity" => Some("flood-opacity"),
        "color-interpolation-filters" => Some("color-interpolation-filters"),
        "marker" => Some("marker"),
        "marker-start" => Some("marker-start"),
        "marker-mid" => Some("marker-mid"),
        "marker-end" => Some("marker-end"),
        "text-anchor" => Some("text-anchor"),
        "dominant-baseline" => Some("dominant-baseline"),
        "opacity" => Some("opacity"),
        "color" => Some("color"),
        "display" => Some("display"),
        "visibility" => Some("visibility"),
        "overflow" => Some("overflow"),
        "font-family" => Some("font-family"),
        "font-size" => Some("font-size"),
        "font-style" => Some("font-style"),
        "font-weight" => Some("font-weight"),
        "font-stretch" => Some("font-stretch"),
        "font-variant" => Some("font-variant"),
        "letter-spacing" => Some("letter-spacing"),
        "word-spacing" => Some("word-spacing"),
        "text-decoration" => Some("text-decoration"),
        "cursor" => Some("cursor"),
        "pointer-events" => Some("pointer-events"),
        "image-rendering" => Some("image-rendering"),
        "transform-origin" => Some("transform-origin"),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PaintServerRef {
    id: u32,
    fallback: Option<Color>,
    fallback_current: bool,
}

// transform-box, by the box it gives an element of a drawing
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ReferenceBox {
    View,
    Fill,
    Stroke,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SvgExtras {
    miter_limit: f32,
    stroke_dasharray: u32,
    stroke_dashoffset: f32,
    clip_rule_even_odd: bool,
    clip_path_url: u32,
    mask_url: u32,
    mask_type_alpha: bool,
    filter_url: u32,
    stop_color: Paint,
    stop_opacity: f32,
    marker_start: u32,
    marker_mid: u32,
    marker_end: u32,
    // 0=start, 1=middle, 2=end
    text_anchor: u8,
    // 0=auto/alphabetic, 1=middle, 2=central, 3=hanging, 4=text-top, 5=text-bottom
    dominant_baseline: u8,
    // 0=auto, 1=srgb, 2=linearrgb
    color_interpolation_filters: u8,
    flood_color: Paint,
    flood_opacity: f32,
    // the shape a sheet gives, as interned declarations; one from attributes is not kept here
    geometry: u32,
}

impl Default for SvgExtras {
    fn default() -> Self {
        Self {
            miter_limit: 4.0,
            stroke_dasharray: 0,
            stroke_dashoffset: 0.0,
            clip_rule_even_odd: false,
            clip_path_url: 0,
            mask_url: 0,
            mask_type_alpha: false,
            filter_url: 0,
            stop_color: Paint::Color(Color::BLACK),
            stop_opacity: 1.0,
            marker_start: 0,
            marker_mid: 0,
            marker_end: 0,
            text_anchor: 0,
            dominant_baseline: 0,
            color_interpolation_filters: 0,
            flood_color: Paint::Color(Color::BLACK),
            flood_opacity: 1.0,
            geometry: 0,
        }
    }
}

type ServerKey = (u32, Option<[u8; 4]>, bool);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ExtrasKey {
    miter_limit: u32,
    stroke_dasharray: u32,
    stroke_dashoffset: u32,
    clip_rule_even_odd: bool,
    clip_path_url: u32,
    mask_url: u32,
    mask_type_alpha: bool,
    filter_url: u32,
    stop_color: (u8, u32),
    stop_opacity: u32,
    marker_start: u32,
    marker_mid: u32,
    marker_end: u32,
    text_anchor: u8,
    dominant_baseline: u8,
    color_interpolation_filters: u8,
    flood_color: (u8, u32),
    flood_opacity: u32,
    geometry: u32,
}

fn color_bytes(color: Color) -> [u8; 4] {
    [color.red, color.green, color.blue, color.alpha]
}

fn paint_key(paint: Paint) -> (u8, u32) {
    match paint {
        Paint::None => (0, 0),
        Paint::Color(color) => (1, u32::from_ne_bytes(color_bytes(color))),
        Paint::CurrentColor => (2, 0),
        Paint::Server(handle) => (3, handle),
    }
}

fn extras_key(extras: SvgExtras) -> ExtrasKey {
    ExtrasKey {
        miter_limit: extras.miter_limit.to_bits(),
        stroke_dasharray: extras.stroke_dasharray,
        stroke_dashoffset: extras.stroke_dashoffset.to_bits(),
        clip_rule_even_odd: extras.clip_rule_even_odd,
        clip_path_url: extras.clip_path_url,
        mask_url: extras.mask_url,
        mask_type_alpha: extras.mask_type_alpha,
        filter_url: extras.filter_url,
        stop_color: paint_key(extras.stop_color),
        stop_opacity: extras.stop_opacity.to_bits(),
        marker_start: extras.marker_start,
        marker_mid: extras.marker_mid,
        marker_end: extras.marker_end,
        text_anchor: extras.text_anchor,
        dominant_baseline: extras.dominant_baseline,
        color_interpolation_filters: extras.color_interpolation_filters,
        flood_color: paint_key(extras.flood_color),
        flood_opacity: extras.flood_opacity.to_bits(),
        geometry: extras.geometry,
    }
}

#[derive(Default)]
struct InternedRefs {
    names: Vec<Rc<str>>,
    by_name: HashMap<String, u32>,
    dashes: Vec<Rc<[f32]>>,
    by_dash: HashMap<String, u32>,
    servers: Vec<PaintServerRef>,
    by_server: HashMap<ServerKey, u32>,
    extras: Vec<SvgExtras>,
    by_extras: HashMap<ExtrasKey, u32>,
}

thread_local! {
    static INTERNED_REFS: RefCell<InternedRefs> = RefCell::new(InternedRefs::default());
}

fn intern_ref(id: &str) -> u32 {
    INTERNED_REFS.with(|cell| {
        let mut table = cell.borrow_mut();
        if let Some(&handle) = table.by_name.get(id) {
            return handle;
        }
        let handle = (table.names.len() + 1) as u32;
        table.names.push(Rc::from(id));
        table.by_name.insert(id.to_string(), handle);
        handle
    })
}

fn ref_name(handle: u32) -> Option<Rc<str>> {
    if handle == 0 {
        return None;
    }
    INTERNED_REFS.with(|cell| cell.borrow().names.get(handle as usize - 1).cloned())
}

fn intern_dash(key: &str, values: Vec<f32>) -> u32 {
    INTERNED_REFS.with(|cell| {
        let mut table = cell.borrow_mut();
        if let Some(&handle) = table.by_dash.get(key) {
            return handle;
        }
        let handle = (table.dashes.len() + 1) as u32;
        table.dashes.push(Rc::from(values));
        table.by_dash.insert(key.to_string(), handle);
        handle
    })
}

fn dash_values(handle: u32) -> Option<Rc<[f32]>> {
    if handle == 0 {
        return None;
    }
    INTERNED_REFS.with(|cell| cell.borrow().dashes.get(handle as usize - 1).cloned())
}

fn intern_server(server: PaintServerRef) -> u32 {
    let key = (
        server.id,
        server.fallback.map(color_bytes),
        server.fallback_current,
    );
    INTERNED_REFS.with(|cell| {
        let mut table = cell.borrow_mut();
        if let Some(&handle) = table.by_server.get(&key) {
            return handle;
        }
        let handle = (table.servers.len() + 1) as u32;
        table.servers.push(server);
        table.by_server.insert(key, handle);
        handle
    })
}

fn server_ref(handle: u32) -> Option<PaintServerRef> {
    if handle == 0 {
        return None;
    }
    INTERNED_REFS.with(|cell| cell.borrow().servers.get(handle as usize - 1).copied())
}

fn intern_extras(extras: SvgExtras) -> u32 {
    if extras == SvgExtras::default() {
        return 0;
    }
    let key = extras_key(extras);
    INTERNED_REFS.with(|cell| {
        let mut table = cell.borrow_mut();
        if let Some(&handle) = table.by_extras.get(&key) {
            return handle;
        }
        let handle = (table.extras.len() + 1) as u32;
        table.extras.push(extras);
        table.by_extras.insert(key, handle);
        handle
    })
}

fn get_extras(handle: u32) -> SvgExtras {
    if handle == 0 {
        return SvgExtras::default();
    }
    INTERNED_REFS.with(|cell| {
        cell.borrow()
            .extras
            .get(handle as usize - 1)
            .copied()
            .unwrap_or_default()
    })
}

// extracts a fragment-only `#id` reference from `url(#id)`, `url("#id")` or `url('#id')`
pub(crate) fn parse_url_ref(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    let (id, rest) = split_url_fragment(trimmed)?;
    rest.trim().is_empty().then(|| intern_ref(id))
}

fn split_url_fragment(value: &str) -> Option<(&str, &str)> {
    let (name, after_open) = value.split_at_checked(4)?;
    if !name.eq_ignore_ascii_case("url(") {
        return None;
    }
    let close = after_open.find(')')?;
    let inside = after_open[..close].trim();
    let unquoted = inside
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            inside
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
        .unwrap_or(inside)
        .trim();
    let id = unquoted.strip_prefix('#').filter(|id| !id.is_empty())?;
    Some((id, &after_open[close + 1..]))
}

// case-insensitive attribute lookup so inline html5-lowercased svg and xml svg both work
// what an element refers to, by the plain attribute ahead of the older xlink one
pub(crate) fn href(element: &Element) -> Option<&str> {
    svg_attr(element, "href").or_else(|| svg_attr(element, "xlink:href"))
}

fn svg_attr<'a>(element: &'a Element, name: &str) -> Option<&'a str> {
    element
        .attrs
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Paint {
    None,
    Color(Color),
    // resolved against each element's own color when it paints
    CurrentColor,
    // interned PaintServerRef handle
    Server(u32),
}

impl PartialEq for Paint {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::None, Self::None) | (Self::CurrentColor, Self::CurrentColor) => true,
            (Self::Color(a), Self::Color(b)) => a == b,
            (Self::Server(a), Self::Server(b)) => a == b,
            _ => false,
        }
    }
}

impl Paint {
    #[inline]
    fn fast_hash_bits(self) -> u64 {
        match self {
            Self::None => 0,
            Self::CurrentColor => 1,
            Self::Color(c) => {
                2 | (u64::from(c.red) << 8)
                    | (u64::from(c.green) << 16)
                    | (u64::from(c.blue) << 24)
                    | (u64::from(c.alpha) << 32)
            }
            Self::Server(h) => 3 | (u64::from(h) << 8),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineCap {
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineJoin {
    Miter,
    Round,
    Bevel,
}

// the svg painting properties carried on computed style
#[derive(Clone, Copy, Debug)]
pub(crate) struct Presentation {
    pub(crate) fill: Paint,
    pub(crate) stroke: Paint,
    pub(crate) stroke_width: Length,
    pub(crate) line_cap: LineCap,
    pub(crate) line_join: LineJoin,
    pub(crate) even_odd: bool,
    pub(crate) fill_opacity: f32,
    pub(crate) stroke_opacity: f32,
    // vector-effect: non-scaling-stroke, which is not inherited
    pub(crate) non_scaling_stroke: bool,
    pub(crate) reference_box: ReferenceBox,
    // transform: none, which leaves the transform attribute out
    pub(crate) untransformed: bool,
    // false when no svg property has diverged from default, short-circuiting html style equality
    custom: bool,
    // interned handle for rare svg properties (0 means all defaults)
    extras: u32,
}

impl PartialEq for Presentation {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        if !self.custom && !other.custom {
            return true;
        }
        self.fill == other.fill
            && self.stroke == other.stroke
            && self.stroke_width == other.stroke_width
            && self.line_cap == other.line_cap
            && self.line_join == other.line_join
            && self.even_odd == other.even_odd
            && self.fill_opacity == other.fill_opacity
            && self.stroke_opacity == other.stroke_opacity
            && self.non_scaling_stroke == other.non_scaling_stroke
            && self.reference_box == other.reference_box
            && self.untransformed == other.untransformed
            && self.extras == other.extras
    }
}

impl Presentation {
    #[inline]
    pub(crate) fn fast_hash(&self, h: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        let flags = (self.line_cap as u64)
            | ((self.line_join as u64) << 2)
            | (u64::from(self.even_odd) << 4)
            | (u64::from(self.non_scaling_stroke) << 5)
            | ((self.reference_box as u64) << 6)
            | (u64::from(self.untransformed) << 8)
            | (u64::from(self.extras) << 9);
        (
            self.fill.fast_hash_bits(),
            self.stroke.fast_hash_bits(),
            flags,
        )
            .hash(h);
        let f_op = if self.fill_opacity == 0.0 {
            0
        } else {
            self.fill_opacity.to_bits()
        };
        let s_op = if self.stroke_opacity == 0.0 {
            0
        } else {
            self.stroke_opacity.to_bits()
        };
        (f_op, s_op).hash(h);
        self.stroke_width.hash_key().hash(h);
    }
}

impl Default for Presentation {
    fn default() -> Self {
        Self {
            fill: Paint::Color(Color::BLACK),
            stroke: Paint::None,
            stroke_width: Length::px(1.0),
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            even_odd: false,
            fill_opacity: 1.0,
            stroke_opacity: 1.0,
            non_scaling_stroke: false,
            reference_box: ReferenceBox::View,
            untransformed: false,
            custom: false,
            extras: 0,
        }
    }
}

#[cold]
#[inline(never)]
fn inherited_extras(handle: u32) -> u32 {
    let mut next = get_extras(handle);
    next.clip_path_url = 0;
    next.mask_url = 0;
    next.mask_type_alpha = false;
    next.filter_url = 0;
    next.stop_color = Paint::Color(Color::BLACK);
    next.stop_opacity = 1.0;
    next.flood_color = Paint::Color(Color::BLACK);
    next.flood_opacity = 1.0;
    next.geometry = 0;
    intern_extras(next)
}

impl Presentation {
    #[inline]
    fn extras(&self) -> SvgExtras {
        if self.extras == 0 {
            SvgExtras::default()
        } else {
            get_extras(self.extras)
        }
    }

    #[inline(always)]
    pub(crate) fn is_default(&self) -> bool {
        !self.custom
    }

    #[inline(never)]
    fn update_extras(&mut self, edit: impl FnOnce(&mut SvgExtras)) {
        let mut extras = self.extras();
        edit(&mut extras);
        self.extras = intern_extras(extras);
        self.custom = true;
    }

    #[inline]
    pub(crate) fn clip_path_url(&self) -> u32 {
        if self.extras == 0 {
            0
        } else {
            get_extras(self.extras).clip_path_url
        }
    }

    #[inline]
    pub(crate) fn set_clip_path_url(&mut self, handle: u32) {
        if self.extras == 0 && handle == 0 {
            return;
        }
        self.update_extras(|extras| extras.clip_path_url = handle);
    }

    #[inline]
    pub(crate) fn mask_url(&self) -> u32 {
        if self.extras == 0 {
            0
        } else {
            get_extras(self.extras).mask_url
        }
    }

    #[inline]
    pub(crate) fn set_mask_url(&mut self, handle: u32) {
        if self.extras == 0 && handle == 0 {
            return;
        }
        self.update_extras(|extras| extras.mask_url = handle);
    }

    #[inline]
    pub(crate) fn filter_url(&self) -> u32 {
        if self.extras == 0 {
            0
        } else {
            get_extras(self.extras).filter_url
        }
    }

    #[inline]
    pub(crate) fn set_filter_url(&mut self, handle: u32) {
        if self.extras == 0 && handle == 0 {
            return;
        }
        self.update_extras(|extras| extras.filter_url = handle);
    }

    // copies inherited svg properties while resetting non-inherited ones
    #[inline]
    pub(crate) fn inherited(self) -> Self {
        if !self.custom {
            return self;
        }
        let extras = if self.extras == 0 {
            0
        } else {
            inherited_extras(self.extras)
        };
        Self {
            non_scaling_stroke: false,
            reference_box: ReferenceBox::View,
            untransformed: false,
            extras,
            ..self
        }
    }
}

pub(crate) fn apply_property(
    presentation: &mut Presentation,
    property: &str,
    value: &str,
    current: Color,
) {
    let value = value.trim();
    let keyword = value.to_ascii_lowercase();
    match property {
        "fill" => {
            if let Some(paint) = parse_paint(value, current) {
                presentation.fill = paint;
            }
        }
        "stroke" => {
            if let Some(paint) = parse_paint(value, current) {
                presentation.stroke = paint;
            }
        }
        "stroke-width" => {
            let width = parse_number(value)
                .map(Length::px)
                .or_else(|| crate::css::parse_length(value))
                .filter(|width| *width != Length::Auto);
            if let Some(width) = width {
                presentation.stroke_width = width;
            }
        }
        "stroke-dasharray" => {
            if let Some(handle) = parse_dasharray(value) {
                presentation.update_extras(|extras| extras.stroke_dasharray = handle);
            }
        }
        "stroke-dashoffset" => {
            let offset = parse_number(value)
                .or_else(|| crate::css::parse_length(value)?.resolve(0.0, 16.0))
                .filter(|value| value.is_finite());
            if let Some(offset) = offset {
                presentation.update_extras(|extras| extras.stroke_dashoffset = offset);
            }
        }
        "vector-effect" => presentation.non_scaling_stroke = keyword == "non-scaling-stroke",
        "transform-box" => match keyword.as_str() {
            "view-box" => presentation.reference_box = ReferenceBox::View,
            "fill-box" | "content-box" => presentation.reference_box = ReferenceBox::Fill,
            "stroke-box" | "border-box" => presentation.reference_box = ReferenceBox::Stroke,
            _ => return,
        },
        // the caller has read the functions
        "transform" => presentation.untransformed = keyword == "none",
        "stroke-linecap" => match keyword.as_str() {
            "butt" => presentation.line_cap = LineCap::Butt,
            "round" => presentation.line_cap = LineCap::Round,
            "square" => presentation.line_cap = LineCap::Square,
            _ => {}
        },
        "stroke-linejoin" => match keyword.as_str() {
            "miter" | "miter-clip" | "arcs" => presentation.line_join = LineJoin::Miter,
            "round" => presentation.line_join = LineJoin::Round,
            "bevel" => presentation.line_join = LineJoin::Bevel,
            _ => {}
        },
        "stroke-miterlimit" => {
            if let Some(limit) = parse_number(value).filter(|limit| *limit >= 1.0) {
                presentation.update_extras(|extras| extras.miter_limit = limit);
            }
        }
        "fill-rule" => match keyword.as_str() {
            "nonzero" => presentation.even_odd = false,
            "evenodd" => presentation.even_odd = true,
            _ => {}
        },
        "clip-rule" => match keyword.as_str() {
            "nonzero" => presentation.update_extras(|extras| extras.clip_rule_even_odd = false),
            "evenodd" => presentation.update_extras(|extras| extras.clip_rule_even_odd = true),
            _ => {}
        },
        "mask-type" => match keyword.as_str() {
            "alpha" => presentation.update_extras(|extras| extras.mask_type_alpha = true),
            "luminance" => presentation.update_extras(|extras| extras.mask_type_alpha = false),
            _ => {}
        },
        "stop-color" => {
            if let Some(paint) = parse_paint(value, current) {
                presentation.update_extras(|extras| extras.stop_color = paint);
            }
        }
        "flood-color" => {
            if let Some(paint) = parse_paint(value, current) {
                presentation.update_extras(|extras| extras.flood_color = paint);
            }
        }
        "color-interpolation-filters" => {
            let mode = match keyword.as_str() {
                "auto" => Some(0),
                "srgb" => Some(1),
                "linearrgb" => Some(2),
                _ => None,
            };
            if let Some(mode) = mode {
                presentation.update_extras(|extras| extras.color_interpolation_filters = mode);
            }
        }
        "fill-opacity" | "stroke-opacity" | "stop-opacity" | "flood-opacity" => {
            let opacity = match value.strip_suffix('%') {
                Some(percent) => parse_number(percent).map(|percent| percent / 100.0),
                None => parse_number(value),
            };
            if let Some(opacity) = opacity.map(|opacity| opacity.clamp(0.0, 1.0)) {
                match property {
                    "fill-opacity" => presentation.fill_opacity = opacity,
                    "stroke-opacity" => presentation.stroke_opacity = opacity,
                    "flood-opacity" => {
                        presentation.update_extras(|extras| extras.flood_opacity = opacity)
                    }
                    _ => presentation.update_extras(|extras| extras.stop_opacity = opacity),
                }
            }
        }
        "marker" | "marker-start" | "marker-mid" | "marker-end" => {
            let parsed = if keyword == "none" {
                Some(0)
            } else {
                parse_url_ref(value)
            };
            if let Some(handle) = parsed {
                presentation.update_extras(|extras| match property {
                    "marker" => {
                        extras.marker_start = handle;
                        extras.marker_mid = handle;
                        extras.marker_end = handle;
                    }
                    "marker-start" => extras.marker_start = handle,
                    "marker-mid" => extras.marker_mid = handle,
                    _ => extras.marker_end = handle,
                });
            }
        }
        "text-anchor" => {
            let anchor = match keyword.as_str() {
                "start" => Some(0),
                "middle" => Some(1),
                "end" => Some(2),
                _ => None,
            };
            if let Some(anchor) = anchor {
                presentation.update_extras(|extras| extras.text_anchor = anchor);
            }
        }
        "dominant-baseline" => {
            let baseline = match keyword.as_str() {
                "auto" | "alphabetic" => Some(0),
                "middle" => Some(1),
                "central" => Some(2),
                "hanging" => Some(3),
                "text-top" | "text-before-edge" => Some(4),
                "ideographic" | "text-bottom" | "text-after-edge" => Some(5),
                _ => None,
            };
            if let Some(baseline) = baseline {
                presentation.update_extras(|extras| extras.dominant_baseline = baseline);
            }
        }
        // a bare number is what an attribute holds, which the shape reads itself
        "cx" | "cy" | "r" | "rx" | "ry" | "x" | "y" | "d" => {
            if parse_number(value).is_none() {
                presentation.update_extras(|extras| {
                    extras.geometry = shaped(extras, property, Some(value))
                });
            }
        }
        _ => return,
    }
    presentation.custom = true;
}

// the interned geometry with one property given another value, or none
fn shaped(extras: &SvgExtras, property: &str, value: Option<&str>) -> u32 {
    let held = ref_name(extras.geometry);
    let kept = held.as_deref().unwrap_or_default().split_terminator(';');
    let kept = kept.filter(|part| {
        part.split_once(':')
            .is_some_and(|(name, _)| name != property)
    });
    let given = value.map(|value| format!("{property}:{value}"));
    let text = kept
        .map(str::to_string)
        .chain(given)
        .map(|part| part + ";")
        .collect::<String>();
    if text.is_empty() {
        0
    } else {
        intern_ref(&text)
    }
}

fn geometry_value<'a>(geometry: &'a str, property: &str) -> Option<&'a str> {
    geometry
        .split_terminator(';')
        .filter_map(|part| part.split_once(':'))
        .find_map(|(name, value)| (name == property).then_some(value))
}

pub(crate) fn reset_property(presentation: &mut Presentation, from: &Presentation, property: &str) {
    if !presentation.custom && !from.custom {
        return;
    }
    match property {
        "fill" => presentation.fill = from.fill,
        "stroke" => presentation.stroke = from.stroke,
        "stroke-width" => presentation.stroke_width = from.stroke_width,
        "stroke-linecap" => presentation.line_cap = from.line_cap,
        "stroke-linejoin" => presentation.line_join = from.line_join,
        "fill-rule" => presentation.even_odd = from.even_odd,
        "fill-opacity" => presentation.fill_opacity = from.fill_opacity,
        "stroke-opacity" => presentation.stroke_opacity = from.stroke_opacity,
        "vector-effect" => presentation.non_scaling_stroke = from.non_scaling_stroke,
        "transform-box" => presentation.reference_box = from.reference_box,
        "transform" => presentation.untransformed = from.untransformed,
        "stroke-miterlimit"
        | "stroke-dasharray"
        | "stroke-dashoffset"
        | "clip-rule"
        | "mask-type"
        | "stop-color"
        | "stop-opacity"
        | "flood-color"
        | "flood-opacity"
        | "color-interpolation-filters"
        | "marker"
        | "marker-start"
        | "marker-mid"
        | "marker-end"
        | "text-anchor"
        | "dominant-baseline"
        | "cx"
        | "cy"
        | "r"
        | "rx"
        | "ry"
        | "x"
        | "y"
        | "d"
            if presentation.extras != 0 || from.extras != 0 =>
        {
            let source = from.extras();
            presentation.update_extras(|extras| match property {
                "stroke-miterlimit" => extras.miter_limit = source.miter_limit,
                "stroke-dasharray" => extras.stroke_dasharray = source.stroke_dasharray,
                "stroke-dashoffset" => extras.stroke_dashoffset = source.stroke_dashoffset,
                "clip-rule" => extras.clip_rule_even_odd = source.clip_rule_even_odd,
                "mask-type" => extras.mask_type_alpha = source.mask_type_alpha,
                "stop-color" => extras.stop_color = source.stop_color,
                "stop-opacity" => extras.stop_opacity = source.stop_opacity,
                "flood-color" => extras.flood_color = source.flood_color,
                "flood-opacity" => extras.flood_opacity = source.flood_opacity,
                "color-interpolation-filters" => {
                    extras.color_interpolation_filters = source.color_interpolation_filters;
                }
                "marker" => {
                    extras.marker_start = source.marker_start;
                    extras.marker_mid = source.marker_mid;
                    extras.marker_end = source.marker_end;
                }
                "marker-start" => extras.marker_start = source.marker_start,
                "marker-mid" => extras.marker_mid = source.marker_mid,
                "marker-end" => extras.marker_end = source.marker_end,
                "text-anchor" => extras.text_anchor = source.text_anchor,
                "dominant-baseline" => extras.dominant_baseline = source.dominant_baseline,
                "cx" | "cy" | "r" | "rx" | "ry" | "x" | "y" | "d" => {
                    let geometry = ref_name(source.geometry);
                    let value = geometry
                        .as_deref()
                        .and_then(|it| geometry_value(it, property));
                    extras.geometry = shaped(extras, property, value);
                }
                _ => {}
            });
        }
        _ => return,
    }
    presentation.custom |= from.custom;
}

fn parse_dasharray(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(0);
    }
    let mut values = Vec::new();
    for part in trimmed.split(|character: char| character.is_ascii_whitespace() || character == ',')
    {
        if part.is_empty() {
            continue;
        }
        let length = parse_number(part)
            .or_else(|| crate::css::parse_length(part)?.resolve(0.0, 16.0))
            .filter(|v| v.is_finite() && *v >= 0.0)?;
        values.push(length);
    }
    if values.is_empty() {
        return None;
    }
    if values.iter().all(|&v| v == 0.0) {
        return Some(0);
    }
    // an odd-length dasharray repeats itself to form draw/gap pairs per svg 2
    if values.len() % 2 == 1 {
        values.extend_from_within(..);
    }
    Some(intern_dash(trimmed, values))
}

fn parse_paint(value: &str, current: Color) -> Option<Paint> {
    let trimmed = value.trim();
    if let Some((id, rest)) = split_url_fragment(trimmed) {
        let handle = intern_ref(id);
        let fallback = rest.trim();
        let lower = fallback.to_ascii_lowercase();
        let server = match lower.as_str() {
            "" | "none" => PaintServerRef {
                id: handle,
                fallback: None,
                fallback_current: false,
            },
            "currentcolor" => PaintServerRef {
                id: handle,
                fallback: None,
                fallback_current: true,
            },
            _ => PaintServerRef {
                id: handle,
                fallback: Some(crate::css::parse_color_with_current(&lower, current)?),
                fallback_current: false,
            },
        };
        return Some(Paint::Server(intern_server(server)));
    }
    let lower = trimmed.to_ascii_lowercase();
    let lower = match lower.strip_prefix("url(") {
        Some(rest) => match rest.split_once(')')?.1.trim() {
            "" => "none",
            fallback => fallback,
        },
        None => lower.as_str(),
    };
    match lower {
        "none" => Some(Paint::None),
        "currentcolor" => Some(Paint::CurrentColor),
        _ => crate::css::parse_color_with_current(lower, current).map(Paint::Color),
    }
}

fn parse_number(value: &str) -> Option<f32> {
    let mut cursor = Cursor::new(value);
    let number = cursor.number()?;
    cursor.skip_separators();
    cursor.done().then_some(number)
}

// whitespace and comma separated numbers, all of them or none
pub(crate) fn parse_numbers(value: &str) -> Option<Vec<f32>> {
    let mut cursor = Cursor::new(value);
    let mut numbers = Vec::new();
    loop {
        cursor.skip_separators();
        if cursor.done() {
            return Some(numbers);
        }
        numbers.push(cursor.number()?);
    }
}

// x y width height; a missing or malformed attribute is ignored, while a box with no area
// is returned so it can turn rendering off
pub(crate) fn view_box(element: &Element) -> Option<(f32, f32, f32, f32)> {
    match parse_numbers(element.attr("viewBox")?)?.as_slice() {
        &[x, y, width, height] => Some((x, y, width, height)),
        _ => None,
    }
}

// the viewBox mapped onto a viewport of this size by preserveAspectRatio, or None when the
// viewBox has no area and nothing renders
pub(crate) fn viewport_transform(element: &Element, size: Point) -> Option<Affine> {
    let Some(view) = view_box(element) else {
        return Some(IDENTITY);
    };
    if view.2 <= 0.0 || view.3 <= 0.0 {
        return None;
    }
    Some(fit(
        view,
        size,
        element.attr("preserveAspectRatio").unwrap_or(""),
    ))
}

pub(crate) fn fit(view: (f32, f32, f32, f32), size: Point, aspect: &str) -> Affine {
    let (view_x, view_y, view_width, view_height) = view;
    let (scale_x, scale_y) = (size.0 / view_width, size.1 / view_height);
    let mut words = aspect.split_ascii_whitespace();
    let align = match words.next() {
        Some("defer") => words.next(),
        first => first,
    }
    .unwrap_or("xMidYMid");
    let slice = words.next() == Some("slice");
    if align == "none" {
        return [
            scale_x,
            0.0,
            0.0,
            scale_y,
            -view_x * scale_x,
            -view_y * scale_y,
        ];
    }
    let fraction = |part: &str| match part {
        "Min" => Some(0.0),
        "Mid" => Some(0.5),
        "Max" => Some(1.0),
        _ => None,
    };
    let parts = (align.len() == 8 && align.is_char_boundary(4))
        .then(|| (&align[..4], &align[4..]))
        .and_then(|(x, y)| {
            Some((
                fraction(x.strip_prefix('x')?)?,
                fraction(y.strip_prefix('Y')?)?,
            ))
        });
    let ((align_x, align_y), slice) = parts.map_or(((0.5, 0.5), false), |parts| (parts, slice));
    let scale = if slice {
        scale_x.max(scale_y)
    } else {
        scale_x.min(scale_y)
    };
    [
        scale,
        0.0,
        0.0,
        scale,
        (size.0 - view_width * scale) * align_x - view_x * scale,
        (size.1 - view_height * scale) * align_y - view_y * scale,
    ]
}

pub(crate) fn multiply(outer: Affine, inner: Affine) -> Affine {
    [
        outer[0] * inner[0] + outer[2] * inner[1],
        outer[1] * inner[0] + outer[3] * inner[1],
        outer[0] * inner[2] + outer[2] * inner[3],
        outer[1] * inner[2] + outer[3] * inner[3],
        outer[0] * inner[4] + outer[2] * inner[5] + outer[4],
        outer[1] * inner[4] + outer[3] * inner[5] + outer[5],
    ]
}

pub(crate) fn map(matrix: Affine, point: Point) -> Point {
    (
        matrix[0] * point.0 + matrix[2] * point.1 + matrix[4],
        matrix[1] * point.0 + matrix[3] * point.1 + matrix[5],
    )
}

pub(crate) fn translation(x: f32, y: f32) -> Affine {
    [1.0, 0.0, 0.0, 1.0, x, y]
}

// the transform attribute, which takes unitless numbers and rotation about a point
pub(crate) fn parse_transform(value: &str) -> Option<Affine> {
    let mut matrix = IDENTITY;
    let mut rest = value.trim();
    while !rest.is_empty() {
        let open = rest.find('(')?;
        let close = open + rest[open..].find(')')?;
        let arguments = parse_numbers(&rest[open + 1..close])?;
        let operation = match (rest[..open].trim(), arguments.as_slice()) {
            ("matrix", &[a, b, c, d, e, f]) => [a, b, c, d, e, f],
            ("translate", &[x]) => translation(x, 0.0),
            ("translate", &[x, y]) => translation(x, y),
            ("scale", &[scale]) => [scale, 0.0, 0.0, scale, 0.0, 0.0],
            ("scale", &[x, y]) => [x, 0.0, 0.0, y, 0.0, 0.0],
            ("rotate", &[angle]) => rotation(angle),
            ("rotate", &[angle, x, y]) => multiply(
                multiply(translation(x, y), rotation(angle)),
                translation(-x, -y),
            ),
            ("skewX", &[angle]) => [1.0, 0.0, angle.to_radians().tan(), 1.0, 0.0, 0.0],
            ("skewY", &[angle]) => [1.0, angle.to_radians().tan(), 0.0, 1.0, 0.0, 0.0],
            _ => return None,
        };
        matrix = multiply(matrix, operation);
        rest = rest[close + 1..].trim_start_matches(|character: char| {
            character.is_ascii_whitespace() || character == ','
        });
    }
    Some(matrix)
}

fn rotation(degrees: f32) -> Affine {
    let (sin, cos) = crate::transform::turn(degrees.to_radians());
    [cos, sin, -sin, cos, 0.0, 0.0]
}

// the transform attribute, which any CSS transform takes the place of
pub(crate) fn attribute_transform(element: &Element, style: &Style) -> Option<Affine> {
    let zero = (Length::px(0.0), Length::px(0.0));
    if style.svg.untransformed || style.transform.is_some() || style.translate != zero {
        return None;
    }
    element.attr("transform").and_then(parse_transform)
}

// how an element's own user space sits in the one around it
fn local_transform(
    walk: &mut Walk<'_>,
    (node, element): (NodeId, &Element),
    (style, font_size): (&Style, f32),
    parent: (&Style, &SharedText, f32),
    frame: Frame,
) -> Affine {
    if walk.measuring == Some(node) {
        return IDENTITY;
    }
    let attribute = attribute_transform(element, style);
    let zero = (Length::px(0.0), Length::px(0.0));
    let turned = style.has_transform();
    if !turned && style.translate == zero && (attribute.is_none() || style.transform_origin == zero)
    {
        return attribute.unwrap_or(IDENTITY);
    }
    let [left, top, right, bottom] = match style.svg.reference_box {
        ReferenceBox::View => [0.0, 0.0, frame.size.0, frame.size.1],
        held => {
            let fill = measured_box(walk, node, parent, frame).unwrap_or_default();
            if held == ReferenceBox::Stroke {
                stroke_box(fill, element, style, font_size, frame.size)
            } else {
                fill
            }
        }
    };
    let (width, height) = (right - left, bottom - top);
    let around = |matrix: Affine, (x, y): Point| {
        multiply(translation(x, y), multiply(matrix, translation(-x, -y)))
    };
    let resolve = |(x, y): (Length, Length)| {
        (
            x.resolve(width, font_size).unwrap_or(0.0),
            y.resolve(height, font_size).unwrap_or(0.0),
        )
    };
    let own = if turned {
        let area = crate::layout::Rect {
            x: 0.0,
            y: 0.0,
            width,
            height,
        };
        let container = crate::transform::MotionContainerBox::from_rect(area);
        crate::transform::compose_element_transform(style, area, container, font_size)
            .map_or(IDENTITY, |matrix| around(matrix.flat(), (left, top)))
    } else {
        let (x, y) = resolve(style.translate);
        translation(x, y)
    };
    let Some(attribute) = attribute else {
        return own;
    };
    let origin = resolve(style.transform_origin);
    multiply(own, around(attribute, (left + origin.0, top + origin.1)))
}

// what an element draws in its own user space, found by drawing it aside
fn measured_box(
    walk: &mut Walk<'_>,
    node: NodeId,
    parent: (&Style, &SharedText, f32),
    frame: Frame,
) -> Option<Extent> {
    if let Some(found) = walk.boxes.get(&node) {
        return *found;
    }
    let lengths = (
        walk.extents.len(),
        walk.frames.len(),
        walk.outlines.len(),
        walk.characters.len(),
        walk.foreign_objects.len(),
        walk.hits.len(),
    );
    let budget = walk.budget;
    let outer = walk.measuring.replace(node);
    let aside = Frame {
        transform: IDENTITY,
        ..frame
    };
    let found = render(walk, node, parent, aside, &mut Vec::new());
    walk.measuring = outer;
    walk.budget = budget;
    walk.extents.truncate(lengths.0);
    walk.frames.truncate(lengths.1);
    walk.outlines.truncate(lengths.2);
    walk.characters.truncate(lengths.3);
    walk.foreign_objects.truncate(lengths.4);
    walk.hits.truncate(lengths.5);
    walk.boxes.insert(node, found);
    found
}

// a box of what an element fills, grown by half its stroke; a group has none of its own
pub(crate) fn stroke_box(
    fill: Extent,
    element: &Element,
    style: &Style,
    font_size: f32,
    viewport: Point,
) -> Extent {
    if style.svg.stroke == Paint::None || matches!(element.name.as_str(), "g" | "a" | "svg" | "use")
    {
        return fill;
    }
    let diagonal = viewport.0.hypot(viewport.1) / std::f32::consts::SQRT_2;
    let width = style.svg.stroke_width.resolve(diagonal, font_size);
    let half = width.unwrap_or(0.0).max(0.0) / 2.0;
    [
        fill[0] - half,
        fill[1] - half,
        fill[2] + half,
        fill[3] + half,
    ]
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Segment {
    Move(Point),
    Line(Point),
    Cubic(Point, Point, Point),
    Close,
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            at: 0,
        }
    }

    fn done(&self) -> bool {
        self.at >= self.bytes.len()
    }

    fn skip_separators(&mut self) {
        while self
            .bytes
            .get(self.at)
            .is_some_and(|byte| byte.is_ascii_whitespace() || *byte == b',')
        {
            self.at += 1;
        }
    }

    fn digits(&mut self) -> bool {
        let from = self.at;
        while self.bytes.get(self.at).is_some_and(u8::is_ascii_digit) {
            self.at += 1;
        }
        self.at > from
    }

    // a number ends where the next can begin, so "1.5.5" is 1.5 then .5 and "1-2" is 1 then -2
    fn number(&mut self) -> Option<f32> {
        self.skip_separators();
        let start = self.at;
        if matches!(self.bytes.get(self.at), Some(b'+' | b'-')) {
            self.at += 1;
        }
        let whole = self.digits();
        let fraction = self.bytes.get(self.at) == Some(&b'.') && {
            self.at += 1;
            self.digits()
        };
        if !whole && !fraction {
            self.at = start;
            return None;
        }
        if matches!(self.bytes.get(self.at), Some(b'e' | b'E')) {
            let mark = self.at;
            self.at += 1;
            if matches!(self.bytes.get(self.at), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if !self.digits() {
                self.at = mark;
            }
        }
        std::str::from_utf8(&self.bytes[start..self.at])
            .ok()?
            .parse::<f32>()
            .ok()
            .filter(|number| number.is_finite())
    }

    // arc flags are single digits that need no separator after them
    fn flag(&mut self) -> Option<bool> {
        self.skip_separators();
        let flag = match self.bytes.get(self.at)? {
            b'0' => false,
            b'1' => true,
            _ => return None,
        };
        self.at += 1;
        Some(flag)
    }

    fn point(&mut self, origin: Point) -> Option<Point> {
        Some((self.number()? + origin.0, self.number()? + origin.1))
    }
}

#[derive(Default)]
struct PathBuilder {
    segments: Vec<Segment>,
    current: Point,
    start: Point,
    // the last control point of a cubic or quadratic, which a smooth command reflects
    cubic_control: Option<Point>,
    quad_control: Option<Point>,
}

impl PathBuilder {
    fn draw(&mut self, segment: Segment, end: Point) {
        // drawing after a close starts a new subpath at the closed one's start
        if self.segments.last() == Some(&Segment::Close) {
            self.segments.push(Segment::Move(self.start));
        }
        self.segments.push(segment);
        self.current = end;
    }

    fn reflect(&self, control: Option<Point>) -> Point {
        control.map_or(self.current, |control| {
            (
                2.0 * self.current.0 - control.0,
                2.0 * self.current.1 - control.1,
            )
        })
    }

    fn quadratic(&mut self, control: Point, end: Point) {
        let from = self.current;
        let first = (
            from.0 + 2.0 / 3.0 * (control.0 - from.0),
            from.1 + 2.0 / 3.0 * (control.1 - from.1),
        );
        let second = (
            end.0 + 2.0 / 3.0 * (control.0 - end.0),
            end.1 + 2.0 / 3.0 * (control.1 - end.1),
        );
        self.draw(Segment::Cubic(first, second, end), end);
    }

    // one command's arguments; nothing is drawn unless all of them parse
    fn command(&mut self, letter: u8, cursor: &mut Cursor<'_>) -> Option<()> {
        let origin = if letter.is_ascii_lowercase() {
            self.current
        } else {
            (0.0, 0.0)
        };
        let mut cubic_control = None;
        let mut quad_control = None;
        match letter.to_ascii_uppercase() {
            b'M' => {
                let point = cursor.point(origin)?;
                self.segments.push(Segment::Move(point));
                self.current = point;
                self.start = point;
            }
            b'L' => {
                let point = cursor.point(origin)?;
                self.draw(Segment::Line(point), point);
            }
            b'H' => {
                let point = (cursor.number()? + origin.0, self.current.1);
                self.draw(Segment::Line(point), point);
            }
            b'V' => {
                let point = (self.current.0, cursor.number()? + origin.1);
                self.draw(Segment::Line(point), point);
            }
            b'C' => {
                let first = cursor.point(origin)?;
                let second = cursor.point(origin)?;
                let end = cursor.point(origin)?;
                self.draw(Segment::Cubic(first, second, end), end);
                cubic_control = Some(second);
            }
            b'S' => {
                let first = self.reflect(self.cubic_control);
                let second = cursor.point(origin)?;
                let end = cursor.point(origin)?;
                self.draw(Segment::Cubic(first, second, end), end);
                cubic_control = Some(second);
            }
            b'Q' => {
                let control = cursor.point(origin)?;
                let end = cursor.point(origin)?;
                self.quadratic(control, end);
                quad_control = Some(control);
            }
            b'T' => {
                let control = self.reflect(self.quad_control);
                let end = cursor.point(origin)?;
                self.quadratic(control, end);
                quad_control = Some(control);
            }
            b'A' => {
                let radii = (cursor.number()?, cursor.number()?);
                let angle = cursor.number()?;
                let large = cursor.flag()?;
                let sweep = cursor.flag()?;
                let end = cursor.point(origin)?;
                self.arc(radii, angle, large, sweep, end);
            }
            b'Z' => {
                self.segments.push(Segment::Close);
                self.current = self.start;
            }
            _ => return None,
        }
        self.cubic_control = cubic_control;
        self.quad_control = quad_control;
        Some(())
    }

    // the endpoint to center conversion of the SVG 2 implementation notes, in quarter turns
    fn arc(&mut self, radii: Point, angle: f32, large: bool, sweep: bool, end: Point) {
        let from = self.current;
        if from == end {
            return;
        }
        let (mut rx, mut ry) = (f64::from(radii.0.abs()), f64::from(radii.1.abs()));
        if rx == 0.0 || ry == 0.0 {
            self.draw(Segment::Line(end), end);
            return;
        }
        let (sin, cos) = f64::from(angle).to_radians().sin_cos();
        let (x1, y1, x2, y2) = (
            f64::from(from.0),
            f64::from(from.1),
            f64::from(end.0),
            f64::from(end.1),
        );
        let (half_x, half_y) = ((x1 - x2) / 2.0, (y1 - y2) / 2.0);
        let x = cos * half_x + sin * half_y;
        let y = -sin * half_x + cos * half_y;
        let lambda = (x * x) / (rx * rx) + (y * y) / (ry * ry);
        if lambda > 1.0 {
            rx *= lambda.sqrt();
            ry *= lambda.sqrt();
        }
        let numerator = rx * rx * ry * ry - rx * rx * y * y - ry * ry * x * x;
        let denominator = rx * rx * y * y + ry * ry * x * x;
        let mut coefficient = (numerator / denominator).max(0.0).sqrt();
        if large == sweep {
            coefficient = -coefficient;
        }
        let center_x = coefficient * rx * y / ry;
        let center_y = -coefficient * ry * x / rx;
        let cx = cos * center_x - sin * center_y + (x1 + x2) / 2.0;
        let cy = sin * center_x + cos * center_y + (y1 + y2) / 2.0;
        let angle_between =
            |u: (f64, f64), v: (f64, f64)| (u.0 * v.1 - u.1 * v.0).atan2(u.0 * v.0 + u.1 * v.1);
        let start_vector = ((x - center_x) / rx, (y - center_y) / ry);
        let end_vector = ((-x - center_x) / rx, (-y - center_y) / ry);
        let start_angle = angle_between((1.0, 0.0), start_vector);
        let mut delta = angle_between(start_vector, end_vector);
        if !sweep && delta > 0.0 {
            delta -= std::f64::consts::TAU;
        } else if sweep && delta < 0.0 {
            delta += std::f64::consts::TAU;
        }
        let pieces = (delta.abs() / std::f64::consts::FRAC_PI_2 - 1e-9)
            .ceil()
            .max(1.0) as usize;
        let step = delta / pieces as f64;
        let k = 4.0 / 3.0 * (step / 4.0).tan();
        let place = |(ux, uy): (f64, f64)| {
            (
                (cx + rx * ux * cos - ry * uy * sin) as f32,
                (cy + rx * ux * sin + ry * uy * cos) as f32,
            )
        };
        for piece in 0..pieces {
            let (sin_a, cos_a) = (start_angle + step * piece as f64).sin_cos();
            let (sin_b, cos_b) = (start_angle + step * (piece + 1) as f64).sin_cos();
            let first = place((cos_a - k * sin_a, sin_a + k * cos_a));
            let second = place((cos_b + k * sin_b, sin_b - k * cos_b));
            let point = if piece + 1 == pieces {
                end
            } else {
                place((cos_b, sin_b))
            };
            self.draw(Segment::Cubic(first, second, point), point);
        }
    }
}

// the path data grammar; an error keeps the segments before it, as rendering does
pub(crate) fn parse_path(data: &str) -> Vec<Segment> {
    read_path(data).0
}

// the same for a path in css, which an error makes void
pub(crate) fn parse_whole_path(data: &str) -> Option<Vec<Segment>> {
    let (segments, whole) = read_path(data);
    whole.then_some(segments)
}

fn read_path(data: &str) -> (Vec<Segment>, bool) {
    let mut cursor = Cursor::new(data);
    let mut path = PathBuilder::default();
    let mut repeat = None;
    let whole = loop {
        cursor.skip_separators();
        let Some(&byte) = cursor.bytes.get(cursor.at) else {
            break true;
        };
        let letter = if byte.is_ascii_alphabetic() {
            cursor.at += 1;
            byte
        } else if let Some(letter) = repeat {
            letter
        } else {
            break false;
        };
        if path.segments.is_empty() && !matches!(letter, b'M' | b'm')
            || path.command(letter, &mut cursor).is_none()
        {
            break false;
        }
        // coordinates after a moveto are implicit linetos
        repeat = match letter {
            b'M' => Some(b'L'),
            b'm' => Some(b'l'),
            b'Z' | b'z' => None,
            letter => Some(letter),
        };
    };
    (path.segments, whole)
}

type CachedPath = (Rc<[Segment]>, Option<Extent>);
// a text's glyph outlines, the box it reports, and where its characters stand
struct TextOutline {
    path: Rc<[Segment]>,
    cell: Rc<[Segment]>,
    characters: Vec<Character>,
    text: String,
    origin: Point,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Label {
    text: Box<str>,
    pub(crate) origin: Point,
    pub(crate) size: f32,
    pub(crate) color: Color,
    stack: crate::font::FontStack,
    font: crate::font::FontStyle,
    options: crate::font::LineOptions,
}

impl Label {
    pub(crate) fn shape(
        &self,
        fonts: &crate::font::FontSet,
        scale: f32,
    ) -> Rc<crate::font::ShapedRun> {
        let options = crate::font::LineOptions {
            letter_spacing: self.options.letter_spacing * scale,
            word_spacing: self.options.word_spacing * scale,
            ..self.options
        };
        fonts.shape_line_at_size(
            &self.text,
            self.stack,
            crate::font::pixel_size(self.size * scale),
            self.font,
            options,
        )
    }
}

thread_local! {
    static PATH_CACHE: RefCell<HashMap<String, CachedPath>> = RefCell::new(HashMap::default());
}

pub(crate) fn forget_caches() {
    PATH_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.clear();
        cache.shrink_to_fit();
    });
}

fn parse_path_cached(data: &str) -> CachedPath {
    const MAX_CACHED_PATHS: usize = 512;
    const MAX_CACHED_LEN: usize = 4096;
    if data.len() > MAX_CACHED_LEN {
        return (Rc::from(parse_path(data)), None);
    }
    PATH_CACHE.with(|cache| {
        if let Some((found, local)) = cache.borrow().get(data) {
            return (Rc::clone(found), *local);
        }
        let parsed: Rc<[Segment]> = Rc::from(parse_path(data));
        let local = extent(&parsed, IDENTITY);
        let mut cache = cache.borrow_mut();
        if cache.len() >= MAX_CACHED_PATHS {
            cache.clear();
        }
        cache.insert(data.to_owned(), (Rc::clone(&parsed), local));
        (parsed, local)
    })
}

const KAPPA: f32 = 0.552_284_8;

fn ellipse(cx: f32, cy: f32, rx: f32, ry: f32) -> Vec<Segment> {
    let (kx, ky) = (rx * KAPPA, ry * KAPPA);
    vec![
        Segment::Move((cx + rx, cy)),
        Segment::Cubic((cx + rx, cy + ky), (cx + kx, cy + ry), (cx, cy + ry)),
        Segment::Cubic((cx - kx, cy + ry), (cx - rx, cy + ky), (cx - rx, cy)),
        Segment::Cubic((cx - rx, cy - ky), (cx - kx, cy - ry), (cx, cy - ry)),
        Segment::Cubic((cx + kx, cy - ry), (cx + rx, cy - ky), (cx + rx, cy)),
        Segment::Close,
    ]
}

fn rounded_rect(x: f32, y: f32, width: f32, height: f32, rx: f32, ry: f32) -> Vec<Segment> {
    let (right, bottom) = (x + width, y + height);
    if rx <= 0.0 || ry <= 0.0 {
        return vec![
            Segment::Move((x, y)),
            Segment::Line((right, y)),
            Segment::Line((right, bottom)),
            Segment::Line((x, bottom)),
            Segment::Close,
        ];
    }
    let (kx, ky) = (rx * (1.0 - KAPPA), ry * (1.0 - KAPPA));
    vec![
        Segment::Move((x + rx, y)),
        Segment::Line((right - rx, y)),
        Segment::Cubic((right - kx, y), (right, y + ky), (right, y + ry)),
        Segment::Line((right, bottom - ry)),
        Segment::Cubic(
            (right, bottom - ky),
            (right - kx, bottom),
            (right - rx, bottom),
        ),
        Segment::Line((x + rx, bottom)),
        Segment::Cubic((x + kx, bottom), (x, bottom - ky), (x, bottom - ry)),
        Segment::Line((x, y + ry)),
        Segment::Cubic((x, y + ky), (x + kx, y), (x + rx, y)),
        Segment::Close,
    ]
}

// a coordinate or length attribute, with percentages of the viewport side it measures
fn length_attribute(element: &Element, name: &str, reference: f32, font_size: f32) -> Option<f32> {
    let value = element.attr(name)?.trim();
    parse_number(value)
        .or_else(|| crate::css::parse_length(value)?.resolve(reference, font_size))
        .filter(|value| value.is_finite())
}

// the first of a list of lengths, as x, y, dx and dy on text may give one per character
// the lengths a list attribute such as a text's x holds, up to the first malformed one
fn listed_lengths<'a>(
    element: &'a Element,
    name: &str,
    reference: f32,
    font_size: f32,
) -> impl Iterator<Item = f32> + 'a {
    element
        .attr(name)
        .unwrap_or_default()
        .split(|character: char| character.is_ascii_whitespace() || character == ',')
        .filter(|part| !part.is_empty())
        .map_while(move |part| {
            parse_number(part)
                .or_else(|| crate::css::parse_length(part)?.resolve(reference, font_size))
                .filter(|value| value.is_finite())
        })
}

fn keeps_spaces(style: &Style) -> bool {
    matches!(
        style.space_collapse,
        crate::css::SpaceCollapse::Preserve | crate::css::SpaceCollapse::BreakSpaces
    )
}

fn text_char(ch: char) -> char {
    if matches!(ch, '\n' | '\r' | '\t') {
        ' '
    } else {
        ch
    }
}

fn svg_text_content(document: &Document, node: NodeId, preserve: bool, wrap: bool) -> String {
    let mut text = String::new();
    for descendant in document.descendants(node) {
        let Some(raw) = document.text(descendant) else {
            continue;
        };
        for ch in raw.chars().map(text_char) {
            if preserve || ch != ' ' || (!text.is_empty() && !text.ends_with(' ')) {
                text.push(ch);
            }
        }
    }
    if !preserve && text.ends_with(' ') {
        text.pop();
    }
    if preserve && wrap && text.bytes().all(|c| c == b' ') {
        text.clear();
    }
    text
}

fn append_glyph(
    path: &mut Vec<Segment>,
    contours: &[Vec<crate::font::OutlinePoint>],
    place: impl Fn(f32, f32) -> Point,
) {
    for contour in contours {
        let points = crate::font::resolve_implied_points(contour);
        if points.len() < 2 {
            continue;
        }
        let at = |point: &crate::font::OutlinePoint| place(point.x, point.y);
        let mut current = at(&points[0]);
        path.push(Segment::Move(current));
        let mut index = 0;
        while index < points.len() {
            let point = points[(index + 1) % points.len()];
            if point.on_curve {
                current = at(&point);
                path.push(Segment::Line(current));
                index += 1;
                continue;
            }
            let control = at(&point);
            let next = at(&points[(index + 2) % points.len()]);
            let toward = |from: Point| {
                (
                    from.0 + (control.0 - from.0) * 2.0 / 3.0,
                    from.1 + (control.1 - from.1) * 2.0 / 3.0,
                )
            };
            path.push(Segment::Cubic(toward(current), toward(next), next));
            current = next;
            index += 2;
        }
        path.push(Segment::Close);
    }
}

fn svg_baseline_shift(baseline: u8, metrics: &crate::font::FontMetrics, font_size: f32) -> f32 {
    match baseline {
        1 => metrics.x_height() * 0.5,
        2 => metrics.ascent() * 0.35,
        3 => metrics.ascent() * 0.8,
        4 => metrics.ascent(),
        5 => -(font_size * 0.2),
        _ => 0.0,
    }
}

fn text_scale(frame: Frame) -> f32 {
    let [a, b, c, d, _, _] = frame.transform;
    let scale = ((a * a + b * b + c * c + d * d) * 0.5).sqrt() * crate::font::device_scale();
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

fn span_width(width: f32, scale: f32) -> f32 {
    (width * (scale * 64.0)).ceil() / (scale * 64.0)
}

fn label_options(style: &Style, font_size: f32) -> crate::font::LineOptions {
    let spacing = |length: Length| length.resolve(font_size, font_size).unwrap_or(0.0);
    crate::font::LineOptions {
        rtl: style.rtl,
        letter_spacing: spacing(style.letter_spacing),
        word_spacing: spacing(style.word_spacing),
        split_words: false,
    }
}

fn spaced_run(text: &str, style: &Style, font_size: f32) -> Rc<crate::font::ShapedRun> {
    crate::font::active_fonts().shape_line(
        text,
        style.font_family,
        font_size,
        crate::layout::font_style(style, font_size),
        label_options(style, font_size),
    )
}

fn append_shaped_run(
    path: &mut Vec<Segment>,
    run: &crate::font::ShapedRun,
    font_size: f32,
    origin: Point,
    track: Option<&Track>,
    scale: f32,
) -> Option<Extent> {
    let mut ink = None;
    let fonts = crate::font::active_fonts();
    let size = crate::font::pixel_size(font_size * scale);
    for (index, glyph) in run.glyphs.iter().enumerate() {
        let turn = match track {
            Some(track) => match track.turn(origin.0 + glyph.x, glyph.advance) {
                Some(turn) => turn,
                None => continue,
            },
            None => IDENTITY,
        };
        let Some(chosen) = &glyph.face else {
            continue;
        };
        let (ox, oy) = run.offset(index, glyph.rtl);
        let left = origin.0 + glyph.x + ox;
        let base_y = origin.1 - oy;
        if track.is_none()
            && let Some([l, t, r, b]) = fonts.glyph_ink(chosen, glyph.glyph, size * glyph.scale)
        {
            ink = union(
                ink,
                Some([
                    left + l / scale,
                    base_y + t / scale,
                    left + r / scale,
                    base_y + b / scale,
                ]),
            );
        }
        let Some(outline) = chosen.face.outline(glyph.glyph) else {
            continue;
        };
        let scale = font_size * glyph.scale / chosen.face.units_per_em();
        // font units grow upwards and user space grows downwards
        append_glyph(path, &outline.contours, |gx, gy| {
            map(turn, (left + gx * scale, base_y - gy * scale))
        });
    }
    ink
}

fn resolve_text_anchor(document: &Document, node: NodeId, style: &Style) -> u8 {
    let anchor = text_anchor(document, node, style);
    if style.rtl { 2 - anchor } else { anchor }
}

fn text_anchor(document: &Document, node: NodeId, style: &Style) -> u8 {
    if style.svg.extras != 0 {
        let a = style.svg.extras().text_anchor;
        if a != 0 {
            return a;
        }
    }
    let mut current = Some(node);
    while let Some(id) = current {
        let Some(holder) = document
            .element(id)
            .filter(|held| held.namespace == Namespace::Svg)
        else {
            break;
        };
        if let Some(value) = holder.attr("text-anchor") {
            return match value.trim().to_ascii_lowercase().as_str() {
                "middle" => 1,
                "end" => 2,
                _ => 0,
            };
        }
        current = document.parent(id);
    }
    0
}

// a text element drawn as the outlines of its glyphs, from its x and y on the baseline, moved
// back by half or all of its advance for a middle or end text-anchor
fn text_path(
    document: &Document,
    node: NodeId,
    element: &Element,
    style: &Style,
    font_size: f32,
    frame: Frame,
) -> Option<TextOutline> {
    let viewport = frame.size;
    let scale = text_scale(frame);
    let text = svg_text_content(document, node, keeps_spaces(style), style.wrap);
    if text.is_empty() {
        return None;
    }
    let fonts = crate::font::active_fonts();
    let font = crate::layout::font_style(style, font_size);
    let run = spaced_run(&text, style, font_size);
    let offset = |name: &str, reference: f32| {
        listed_lengths(element, name, reference, font_size)
            .next()
            .unwrap_or(0.0)
    };
    let x = offset("x", viewport.0) + offset("dx", viewport.0);
    let baseline = if style.svg.extras == 0 {
        0
    } else {
        style.svg.extras().dominant_baseline
    };
    let metrics = fonts.metrics(style.font_family, font_size, font);
    let y = offset("y", viewport.1)
        + offset("dy", viewport.1)
        + svg_baseline_shift(baseline, &metrics, font_size);
    let anchor = resolve_text_anchor(document, node, style);
    let width = span_width(run.width, scale);
    let start = match anchor {
        1 => x - width / 2.0,
        2 => x - width,
        _ => x,
    };
    let mut path = Vec::new();
    let ink = append_shaped_run(&mut path, &run, font_size, (start, y), None, scale);
    let cell = text_cell(&metrics, (start, y), width, ink);
    let characters = run_characters(&text, &run, style, font_size, (start, y), scale);
    Some(TextOutline {
        path: path.into(),
        cell,
        characters,
        text,
        origin: (start, y),
    })
}

// where a text's character stands in its user space, one for each utf-16 unit
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Character {
    pub(crate) x: f32,
    pub(crate) baseline: f32,
    pub(crate) top: f32,
    pub(crate) advance: f32,
    overlap: f32,
    rtl: bool,
    pub(crate) height: f32,
    // moves it from the straight line it is measured on to the path its text follows
    pub(crate) turn: Affine,
}

impl Character {
    pub(crate) fn length(chars: &[Self]) -> f32 {
        // adjacent character boxes can share a fractional unit at their common edge
        let mut total = 0.0;
        for (i, c) in chars.iter().enumerate() {
            total += c.advance;
            if i > 0 {
                total -= c.overlap;
            }
        }
        total
    }

    pub(crate) fn point(&self, along: f32) -> Point {
        let at = if self.rtl {
            self.advance - along
        } else {
            along
        };
        map(self.turn, (self.x + at, self.baseline))
    }

    pub(crate) fn contains(&self, point: Point) -> bool {
        invert(self.turn).is_some_and(|back| {
            let (x, y) = map(back, point);
            (self.x..=self.x + self.advance).contains(&x)
                && (self.top..=self.top + self.height).contains(&y)
        })
    }

    pub(crate) fn extent(&self) -> Extent {
        let (right, bottom) = (self.x + self.advance, self.top + self.height);
        let corners = [
            (self.x, self.top),
            (right, self.top),
            (right, bottom),
            (self.x, bottom),
        ]
        .map(|corner| map(self.turn, corner));
        corners.iter().fold(
            [f32::MAX, f32::MAX, f32::MIN, f32::MIN],
            |[left, top, right, bottom], &(x, y)| {
                [left.min(x), top.min(y), right.max(x), bottom.max(y)]
            },
        )
    }

    pub(crate) fn degrees(&self) -> f32 {
        self.turn[1].atan2(self.turn[0]).to_degrees()
    }
}

fn run_characters(
    text: &str,
    run: &crate::font::ShapedRun,
    style: &Style,
    font_size: f32,
    (x, baseline): Point,
    scale: f32,
) -> Vec<Character> {
    let metrics = crate::layout::style_metrics(style, font_size);
    let top = baseline - metrics.ascent();
    let height = metrics.content_height();
    let mut characters = Vec::with_capacity(text.len());
    let floor = |value: f32| (value * (scale * 64.0)).floor() / (scale * 64.0);
    for cluster in run.clusters(text, 0.0) {
        let s = &text[cluster.bytes];
        let rtl = cluster.rtl;
        let mut emit = |piece: &str, at: f32, right: f32| {
            let start = floor(at);
            let edge = span_width(right, scale);
            let advance = edge - start;
            let overlap = if rtl {
                edge - floor(right)
            } else {
                span_width(at, scale) - start
            };
            for unit in 0..piece.encode_utf16().count() {
                characters.push(Character {
                    x: x + start,
                    baseline,
                    top,
                    advance,
                    overlap: if unit == 0 { overlap } else { advance },
                    height,
                    rtl,
                    turn: IDENTITY,
                });
            }
        };
        if s.len() == 1 || s.chars().nth(1).is_none() {
            emit(s, cluster.left, cluster.right);
            continue;
        }
        // a ligature shares its advance among graphemes, one grapheme can span several utf-16 units
        let ends = crate::linebreak::grapheme_boundaries(s);
        let count = ends.len();
        let boundary = |i: usize| {
            if i == count {
                cluster.right
            } else {
                cluster.left + (cluster.right - cluster.left) * i as f32 / count as f32
            }
        };
        let mut start = 0;
        for (i, end) in ends.into_iter().enumerate() {
            let slot = if rtl { count - i - 1 } else { i };
            emit(&s[start..end], boundary(slot), boundary(slot + 1));
            start = end;
        }
    }
    characters
}

// the outline getTotalLength and its kin measure, for the shapes that have one
pub(crate) fn outline(element: &Element, viewport: Point, font_size: f32) -> Option<Rc<[Segment]>> {
    shape_path(element, None, viewport, font_size).map(|(path, ..)| path)
}

// a path cut into straight edges, each with the distance along the path it starts at
#[derive(Debug)]
struct Track {
    edges: Vec<(f64, Point, Point)>,
    length: f64,
    // where a text following the path starts
    offset: f32,
}

impl Track {
    fn of(path: &[Segment]) -> Self {
        let mut edges = Vec::new();
        let mut length = 0.0_f64;
        // cut finely enough for the length of a curve to hold to a hundredth
        for (mut points, closed) in flatten(path, [100.0, 0.0, 0.0, 100.0, 0.0, 0.0]) {
            if closed {
                points.push(points[0]);
            }
            for edge in points.windows(2) {
                edges.push((length, edge[0], edge[1]));
                length += f64::from(edge[1].0 - edge[0].0).hypot(f64::from(edge[1].1 - edge[0].1));
            }
        }
        Self {
            edges,
            length,
            offset: 0.0,
        }
    }

    fn reversed(mut self) -> Self {
        self.edges.reverse();
        let mut start = 0.0;
        for (at, from, to) in &mut self.edges {
            std::mem::swap(from, to);
            *at = start;
            start += f64::from(to.0 - from.0).hypot(f64::from(to.1 - from.1));
        }
        self
    }

    // the point at a distance along the path, held to its ends, and the way it heads there
    fn at(&self, distance: f32) -> (Point, Point) {
        let distance = f64::from(distance).clamp(0.0, self.length);
        let after = self.edges.partition_point(|edge| edge.0 < distance);
        let Some(&(start, from, to)) = self.edges.get(after.saturating_sub(1)) else {
            return ((0.0, 0.0), (1.0, 0.0));
        };
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let length = dx.hypot(dy);
        if length == 0.0 {
            return (to, (1.0, 0.0));
        }
        let part = (((distance - start) as f32) / length).min(1.0);
        (
            (from.0 + dx * part, from.1 + dy * part),
            (dx / length, dy / length),
        )
    }

    // what moves a glyph from a straight line onto the path; none for one past either end
    fn turn(&self, x: f32, advance: f32) -> Option<Affine> {
        let middle = x + advance / 2.0;
        let distance = middle + self.offset;
        if distance < 0.0 || f64::from(distance) > self.length {
            return None;
        }
        let (point, (cos, sin)) = self.at(distance);
        Some([
            cos,
            sin,
            -sin,
            cos,
            point.0 - cos * middle,
            point.1 - sin * middle,
        ])
    }
}

// the length of a path, and the point at a distance along it
pub(crate) fn point_along(path: &[Segment], distance: f32) -> (f32, Point) {
    let track = Track::of(path);
    (track.length as f32, track.at(distance).0)
}

// whether a point in the path's own coordinate space lies on its stroke, painted or not
pub(crate) fn stroke_contains(
    path: &[Segment],
    style: &Style,
    viewport: Point,
    font_size: f32,
    point: Point,
) -> bool {
    let stroke = stroke_of(style, viewport, font_size, FillPaint::Solid(Color::BLACK));
    stroke_covers(flatten(path, STROKE_DETAIL), &stroke, point)
}

// the scale curves are flattened for when a point is tested against their stroke
const STROKE_DETAIL: Affine = [10.0, 0.0, 0.0, 10.0, 0.0, 0.0];

fn stroke_covers(subpaths: Vec<(Vec<Point>, bool)>, stroke: &Stroke, point: Point) -> bool {
    let disc = disc(stroke.width / 2.0, disc_steps(stroke.width * 5.0));
    let mut covers = false;
    let mut emit = |polygon: &[Point]| covers |= polygon_winding(polygon, point) != 0;
    for (points, closed) in subpaths {
        if stroke.dash.is_empty() {
            stroke_polygons(&points, closed, stroke, &disc, &mut emit);
            continue;
        }
        for piece in dashed(&points, closed, &stroke.dash, stroke.dash_offset) {
            stroke_polygons(&piece, false, stroke, &disc, &mut emit);
        }
    }
    covers
}

// the box a text run reports, its advance by its font's ascent and descent, as chromium measures
// svg text
fn text_cell(
    metrics: &crate::font::FontMetrics,
    (x, baseline): Point,
    width: f32,
    ink: Option<Extent>,
) -> Rc<[Segment]> {
    let top = baseline - metrics.ascent();
    let cell = [x, top, x + width, top + metrics.content_height()];
    box_path(union(Some(cell), ink).unwrap_or(cell))
}

// the outline of a shape, each measure of it from its style where a sheet gives one
fn shape_path(
    element: &Element,
    style: Option<&Style>,
    viewport: Point,
    font_size: f32,
) -> Option<(Rc<[Segment]>, Option<Extent>)> {
    let diagonal = (viewport.0.hypot(viewport.1)) / std::f32::consts::SQRT_2;
    let geometry = style.and_then(|style| ref_name(style.svg.extras().geometry));
    let styled = |name: &str| geometry_value(geometry.as_deref()?, name);
    let length = |name: &str, reference: f32| {
        let given = match (name, style) {
            ("width", Some(style)) => Some(style.width),
            ("height", Some(style)) => Some(style.height),
            _ => styled(name).and_then(crate::css::parse_length),
        };
        match given.filter(|length| *length != Length::Auto) {
            Some(length) => length.resolve(reference, font_size),
            None => length_attribute(element, name, reference, font_size),
        }
    };
    let x = |name: &str| length(name, viewport.0).unwrap_or(0.0);
    let y = |name: &str| length(name, viewport.1).unwrap_or(0.0);
    match element.name.as_str() {
        "path" => {
            let given = styled("d").and_then(|value| {
                let inner = value.strip_prefix("path(")?.strip_suffix(')')?.trim();
                Some(inner.trim_matches(['"', '\'']))
            });
            Some(parse_path_cached(given.or_else(|| element.attr("d"))?))
        }
        "rect" => {
            let width = length("width", viewport.0)?;
            let height = length("height", viewport.1)?;
            if width <= 0.0 || height <= 0.0 {
                return None;
            }
            let rx = length("rx", viewport.0).filter(|rx| *rx >= 0.0);
            let ry = length("ry", viewport.1).filter(|ry| *ry >= 0.0);
            let (rx, ry) = match (rx, ry) {
                (Some(rx), Some(ry)) => (rx, ry),
                (Some(radius), None) | (None, Some(radius)) => (radius, radius),
                (None, None) => (0.0, 0.0),
            };
            let ox = x("x");
            let oy = y("y");
            Some((
                Rc::from(rounded_rect(
                    ox,
                    oy,
                    width,
                    height,
                    rx.min(width / 2.0),
                    ry.min(height / 2.0),
                )),
                Some([ox, oy, ox + width, oy + height]),
            ))
        }
        "circle" => {
            let radius = length("r", diagonal).filter(|radius| *radius > 0.0)?;
            let cx = x("cx");
            let cy = y("cy");
            Some((
                Rc::from(ellipse(cx, cy, radius, radius)),
                Some([cx - radius, cy - radius, cx + radius, cy + radius]),
            ))
        }
        "ellipse" => {
            let rx = length("rx", viewport.0).filter(|rx| *rx > 0.0);
            let ry = length("ry", viewport.1).filter(|ry| *ry > 0.0);
            let (rx, ry) = (rx.or(ry)?, ry.or(rx)?);
            let cx = x("cx");
            let cy = y("cy");
            Some((
                Rc::from(ellipse(cx, cy, rx, ry)),
                Some([cx - rx, cy - ry, cx + rx, cy + ry]),
            ))
        }
        "line" => {
            let (x1, y1, x2, y2) = (x("x1"), y("y1"), x("x2"), y("y2"));
            Some((
                Rc::from([Segment::Move((x1, y1)), Segment::Line((x2, y2))]),
                Some([x1.min(x2), y1.min(y2), x1.max(x2), y1.max(y2)]),
            ))
        }
        "polyline" | "polygon" => {
            let mut cursor = Cursor::new(element.attr("points")?);
            let mut segments = Vec::new();
            while let Some(point) = cursor.point((0.0, 0.0)) {
                segments.push(if segments.is_empty() {
                    Segment::Move(point)
                } else {
                    Segment::Line(point)
                });
            }
            if element.name == "polygon" && !segments.is_empty() {
                segments.push(Segment::Close);
            }
            Some((Rc::from(segments), None))
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpreadMethod {
    Pad,
    Reflect,
    Repeat,
}

#[derive(Clone, Debug, PartialEq)]
enum GradientKind {
    Linear {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
    },
    Radial {
        cx: f32,
        cy: f32,
        r: f32,
        fx: f32,
        fy: f32,
        fr: f32,
    },
}

#[derive(Clone, Debug, PartialEq)]
struct ResolvedGradient {
    kind: GradientKind,
    // maps gradient coordinate space into the shape's own user space
    to_user: Affine,
    spread: SpreadMethod,
    stops: Vec<(f32, Color)>,
    opacity: f32,
}

#[derive(Clone, Debug, PartialEq)]
struct ResolvedPattern {
    // maps pattern space into the shape's own user space
    to_user: Affine,
    // tile origin and dimensions in pattern space
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    // maps pattern children into one tile (from viewBox or patternContentUnits)
    content_to_tile: Affine,
    items: Vec<Item>,
    opacity: f32,
}

#[derive(Clone, Debug, PartialEq)]
enum FillPaint {
    Solid(Color),
    Gradient(Box<ResolvedGradient>),
    Pattern(Box<ResolvedPattern>),
}

#[derive(Clone, Debug, PartialEq)]
struct Stroke {
    paint: FillPaint,
    width: f32,
    // the width is in the pixels of the page the scene is drawn into, not in user units
    non_scaling: bool,
    cap: LineCap,
    join: LineJoin,
    miter_limit: f32,
    dash: Vec<f32>,
    dash_offset: f32,
    // drawn before the fill
    under: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct Shape {
    label: Option<Box<Label>>,
    path: Rc<[Segment]>,
    transform: Affine,
    fill: Option<(FillPaint, bool)>,
    stroke: Option<Stroke>,
}

#[derive(Clone, Debug, PartialEq)]
struct ClipRegion {
    shapes: Vec<(Rc<[Segment]>, Affine, bool)>,
    nested: Option<Box<ClipRegion>>,
}

impl ClipRegion {
    fn contains(&self, point: Point) -> bool {
        self.shapes.iter().any(|(path, matrix, even_odd)| {
            invert(*matrix).is_some_and(|into| path_contains(path, *even_odd, map(into, point)))
        }) && self
            .nested
            .as_ref()
            .is_none_or(|nested| nested.contains(point))
    }
}

// a part of the drawing that takes the pointer
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HitPart {
    pub(crate) node: NodeId,
    pub(crate) cursor: PointerCursor,
    pub(crate) foreign: Option<ForeignObjectItem>,
    path: Rc<[Segment]>,
    matrix: Affine,
    // the even-odd rule of an inside that takes it
    fill: Option<bool>,
    stroke: Option<Box<Stroke>>,
    clips: Vec<Rc<ClipRegion>>,
}

impl HitPart {
    fn contains(&self, point: Point) -> bool {
        let shows_past_its_box = self.foreign.as_ref().is_some_and(|object| !object.clip);
        (shows_past_its_box || self.covers(point))
            && self.clips.iter().all(|clip| clip.contains(point))
    }

    fn covers(&self, point: Point) -> bool {
        let Some(local) = invert(self.matrix).map(|into| map(into, point)) else {
            return false;
        };
        let Some([left, top, right, bottom]) = extent(&self.path, IDENTITY) else {
            return false;
        };
        let near = |pad: f32| {
            (left - pad..=right + pad).contains(&local.0)
                && (top - pad..=bottom + pad).contains(&local.1)
        };
        if let Some(even_odd) = self.fill
            && near(0.0)
            && path_contains(&self.path, even_odd, local)
        {
            return true;
        }
        self.stroke.as_ref().is_some_and(|stroke| {
            if stroke.non_scaling {
                let mut landed = flatten(&self.path, self.matrix);
                for (points, _) in &mut landed {
                    for at in points {
                        *at = map(self.matrix, *at);
                    }
                }
                return stroke_covers(landed, stroke, point);
            }
            near(stroke.width * stroke.miter_limit.max(std::f32::consts::SQRT_2) / 2.0)
                && stroke_covers(flatten(&self.path, STROKE_DETAIL), stroke, local)
        })
    }
}

// whether the inside and the stroke of a shape take the pointer
fn takes_pointer(style: &Style) -> (bool, bool) {
    let visible = style.visibility == Visibility::Visible;
    let fill = style.svg.fill != Paint::None;
    let stroke = style.svg.stroke != Paint::None;
    match style.pointer_events {
        PointerEvents::None => (false, false),
        PointerEvents::Auto | PointerEvents::VisiblePainted => (visible && fill, visible && stroke),
        PointerEvents::VisibleFill | PointerEvents::BoundingBox => (visible, false),
        PointerEvents::VisibleStroke => (false, visible),
        PointerEvents::Visible => (visible, visible),
        PointerEvents::Painted => (fill, stroke),
        PointerEvents::Fill => (true, false),
        PointerEvents::Stroke => (false, true),
        PointerEvents::All => (true, true),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompositeOp {
    Over,
    In,
    Out,
    Atop,
    Xor,
    Arithmetic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlendMode {
    Normal,
    Multiply,
    Screen,
    Darken,
    Lighten,
    Overlay,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ColorInterpolation {
    #[default]
    Auto,
    SRgb,
    LinearRgb,
}

impl ColorInterpolation {
    fn from_code(code: u8) -> Self {
        match code {
            1 => Self::SRgb,
            2 => Self::LinearRgb,
            _ => Self::Auto,
        }
    }

    fn parse_attr(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "srgb" => Some(Self::SRgb),
            "linearrgb" => Some(Self::LinearRgb),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum FilterOp {
    GaussianBlur {
        sigma_x: f32,
        sigma_y: f32,
        edge_mode: crate::filter::EdgeMode,
    },
    DropShadow {
        dx: f32,
        dy: f32,
        sigma_x: f32,
        sigma_y: f32,
        color: Color,
    },
    Offset {
        dx: f32,
        dy: f32,
    },
    Flood {
        color: Color,
    },
    ColorMatrix([f32; 20]),
    Composite {
        in2: Option<String>,
        op: CompositeOp,
        k: [f32; 4],
    },
    Blend {
        in2: Option<String>,
        mode: BlendMode,
    },
    Merge(Vec<Option<String>>),
}

#[derive(Clone, Debug, PartialEq)]
struct FilterPrimitive {
    input: Option<String>,
    result: Option<String>,
    color_interpolation: ColorInterpolation,
    subregion: Option<(Extent, Affine)>,
    op: FilterOp,
}

impl FilterPrimitive {
    fn reads(&self, name: &str) -> bool {
        let named = |input: &Option<String>| input.as_deref() == Some(name);
        named(&self.input)
            || match &self.op {
                FilterOp::Composite { in2, .. } | FilterOp::Blend { in2, .. } => named(in2),
                FilterOp::Merge(nodes) => nodes.iter().any(named),
                _ => false,
            }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ForeignObjectItem {
    pub(crate) node: NodeId,
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) transform: Affine,
    pub(crate) clip: bool,
    pub(crate) layout: Rc<crate::layout::LayoutBox>,
}

impl ForeignObjectItem {
    // a point from the svg's border box corner, from the corner of the object's own box
    pub(crate) fn local(&self, point: Point) -> Option<Point> {
        Some(map(invert(self.transform)?, point))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MaskScene {
    pub(crate) alpha_mode: bool,
    pub(crate) mask_units_bbox: bool,
    pub(crate) content_units_bbox: bool,
    // [x, y, width, height] in objectBoundingBox fractions or userSpaceOnUse px
    pub(crate) region: [f32; 4],
    items: Vec<Item>,
}

#[derive(Clone, Debug, PartialEq)]
enum SvgMaskSource {
    Empty,
    Svg {
        alpha_mode: bool,
        region: Option<(Extent, Affine)>,
        items: Vec<Item>,
    },
    Css(crate::css::BackgroundLayer),
    DataImage(std::sync::Arc<Image>, crate::css::BackgroundLayer),
}

#[derive(Clone, Debug, PartialEq)]
struct SvgMaskLayer {
    source: SvgMaskSource,
    mode: crate::css::MaskMode,
    composite: crate::css::MaskComposite,
    clip: crate::css::MaskBox,
    origin: crate::css::MaskBox,
}

#[derive(Clone, Debug, PartialEq)]
struct CssMaskItem {
    layers: Vec<SvgMaskLayer>,
    fill_bbox: Option<Extent>,
    stroke_bbox: Option<Extent>,
    view_box: (f32, f32),
    user_to_scene: Affine,
    font_size: f32,
    children: Vec<Item>,
}

#[derive(Clone, Debug, PartialEq)]
enum Item {
    Shape(Shape),
    // children composited together, then faded as one
    Group(f32, Vec<Item>),
    // children clipped to the union of clip paths (with optional nested clip)
    Clip {
        region: ClipRegion,
        children: Vec<Item>,
    },
    // children masked by luminance (default) or alpha of mask items
    Mask {
        alpha_mode: bool,
        region: Option<(Extent, Affine)>,
        mask: Vec<Item>,
        children: Vec<Item>,
    },
    // children masked by css masking level 1 layer stack
    CssMask(Box<CssMaskItem>),
    // children filtered through an svg <filter> primitive graph
    Filter {
        primitives: Vec<FilterPrimitive>,
        region: Option<(Extent, Affine)>,
        user_to_scene: Affine,
        children: Vec<Item>,
    },
    // embedded html/css subtree laid out inside an svg <foreignObject>
    ForeignObject(ForeignObjectItem),
    Picture(PictureItem),
}

#[derive(Clone, Debug, PartialEq)]
struct PictureItem {
    picture: Picture,
    // the size the picture is fitted from, and how that maps to the element's user space
    size: Point,
    fitted: Affine,
    // the part of the element's rectangle the picture covers
    covered: Rc<[Segment]>,
    transform: Affine,
    pixelated: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Scene {
    // the content box the outer svg maps its viewBox onto, from the border box corner
    pub(crate) viewport: (f32, f32, f32, f32),
    items: Vec<Item>,
    // the left, top, right and bottom of what each element inside draws, stroke left out, from
    // the border box corner
    pub(crate) extents: Vec<(NodeId, Extent)>,
    // each element's user space, as the matrix that maps it to the border box corner
    frames: Vec<(NodeId, Affine)>,
    // each shape's outline in its own user space, with that space's matrix; a use owns what
    // it copies
    outlines: Vec<(NodeId, Rc<[Segment]>, Affine)>,
    characters: Vec<Character>,
    text_ranges: HashMap<NodeId, std::ops::Range<usize>>,
    // embedded foreignObject layout subtrees for dom box geometry queries
    foreign_objects: Vec<ForeignObjectItem>,
    // what takes the pointer, in the order it paints
    hits: Vec<HitPart>,
    // what draws outside the viewport, from the border box corner, when the outer svg lets
    // its overflow show
    pub(crate) spill: Option<Extent>,
}

pub(crate) fn invert(matrix: Affine) -> Option<Affine> {
    let determinant = matrix[0] * matrix[3] - matrix[1] * matrix[2];
    if determinant == 0.0 || !determinant.is_finite() {
        return None;
    }
    Some([
        matrix[3] / determinant,
        -matrix[1] / determinant,
        -matrix[2] / determinant,
        matrix[0] / determinant,
        (matrix[2] * matrix[5] - matrix[3] * matrix[4]) / determinant,
        (matrix[1] * matrix[4] - matrix[0] * matrix[5]) / determinant,
    ])
}

impl Scene {
    // what takes the pointer at a point from the border box corner, from the top down
    pub(crate) fn parts_at(&self, point: Point) -> impl Iterator<Item = &HitPart> {
        self.hits
            .iter()
            .rev()
            .filter(move |part| part.contains(point))
    }

    // getBBox: the box around what an element and those inside it draw, in its own user
    // space, stroke left out; none for an element that draws nothing
    pub(crate) fn bounding_box(&self, document: &Document, node: NodeId) -> Option<Extent> {
        let (_, space) = self.frames.iter().find(|(held, _)| *held == node)?;
        let into = invert(*space)?;
        self.outlines
            .iter()
            .filter(|(owner, _, _)| document.is_inclusive_ancestor(node, *owner))
            .fold(None, |all, (_, path, matrix)| {
                union(all, extent(path, multiply(into, *matrix)))
            })
    }

    pub(crate) fn characters(&self, node: NodeId) -> &[Character] {
        self.text_ranges
            .get(&node)
            .map_or(&[], |range| &self.characters[range.clone()])
    }

    // the matrix from an element's user space to the border box corner, worked out from the
    // elements around it when it draws nothing
    pub(crate) fn user_space(&self, document: &Document, node: NodeId) -> Affine {
        let mut own = IDENTITY;
        let mut current = Some(node);
        while let Some(id) = current {
            if let Some((_, space)) = self.frames.iter().find(|(held, _)| *held == id) {
                return multiply(*space, own);
            }
            if let Some(local) = document
                .element(id)
                .and_then(|element| parse_transform(element.attr("transform")?))
            {
                own = multiply(local, own);
            }
            current = document.parent(id);
        }
        own
    }

    pub(crate) fn foreign_objects(&self) -> &[ForeignObjectItem] {
        &self.foreign_objects
    }
}

pub(crate) type Extent = [f32; 4];

fn union(first: Option<Extent>, second: Option<Extent>) -> Option<Extent> {
    match (first, second) {
        (Some(a), Some(b)) => Some([
            a[0].min(b[0]),
            a[1].min(b[1]),
            a[2].max(b[2]),
            a[3].max(b[3]),
        ]),
        (first, second) => first.or(second),
    }
}

// how far the stroked shapes reach, a miter or square cap at its longest
fn stroke_reach(items: &[Item]) -> Option<Extent> {
    items.iter().fold(None, |all, item| {
        let reach = match item {
            Item::Shape(Shape {
                path,
                transform,
                stroke: Some(stroke),
                ..
            }) => extent(path, *transform).map(|[left, top, right, bottom]| {
                let scale = if stroke.non_scaling {
                    1.0
                } else {
                    transform[0]
                        .hypot(transform[1])
                        .max(transform[2].hypot(transform[3]))
                };
                let pad =
                    stroke.width * scale * stroke.miter_limit.max(std::f32::consts::SQRT_2) / 2.0;
                [left - pad, top - pad, right + pad, bottom + pad]
            }),
            Item::Shape(_) | Item::ForeignObject(_) | Item::Picture(_) => None,
            Item::Group(_, children)
            | Item::Clip { children, .. }
            | Item::Mask { children, .. }
            | Item::Filter { children, .. } => stroke_reach(children),
            Item::CssMask(mask) => stroke_reach(&mask.children),
        };
        union(all, reach)
    })
}

// the box around a path once `matrix` has placed it, with curves taken to their furthest reach
fn extent(path: &[Segment], matrix: Affine) -> Option<Extent> {
    fn reach(bounds: &mut Option<Extent>, point: Point) {
        *bounds = union(*bounds, Some([point.0, point.1, point.0, point.1]));
    }
    let mut bounds = None;
    let (mut from, mut start) = ((0.0, 0.0), (0.0, 0.0));
    for segment in path {
        match *segment {
            Segment::Move(point) => {
                from = map(matrix, point);
                start = from;
                reach(&mut bounds, from);
            }
            Segment::Line(point) => {
                from = map(matrix, point);
                reach(&mut bounds, from);
            }
            Segment::Cubic(first, second, end) => {
                let (first, second, end) =
                    (map(matrix, first), map(matrix, second), map(matrix, end));
                let start_pt = from;
                reach(&mut bounds, end);
                let at = |t: f32| {
                    let u = 1.0 - t;
                    let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
                    (
                        a * start_pt.0 + b * first.0 + c * second.0 + d * end.0,
                        a * start_pt.1 + b * first.1 + c * second.1 + d * end.1,
                    )
                };
                // where the curve turns back along either axis; skip axes whose control hull is already inside bounds
                let current = bounds.unwrap_or([end.0, end.1, end.0, end.1]);
                for (p0, p1, p2, p3, lo, hi) in [
                    (start_pt.0, first.0, second.0, end.0, current[0], current[2]),
                    (start_pt.1, first.1, second.1, end.1, current[1], current[3]),
                ] {
                    if p1 >= lo && p1 <= hi && p2 >= lo && p2 <= hi {
                        continue;
                    }
                    let (a, b, c) = (
                        (p3 - p2) - 2.0 * (p2 - p1) + (p1 - p0),
                        2.0 * ((p2 - p1) - (p1 - p0)),
                        p1 - p0,
                    );
                    let disc = b * b - 4.0 * a * c;
                    if disc < 0.0 {
                        continue;
                    }
                    if a.abs() > f32::EPSILON {
                        let root = disc.sqrt();
                        for t in [(-b + root) / (2.0 * a), (-b - root) / (2.0 * a)] {
                            if t > 0.0 && t < 1.0 {
                                reach(&mut bounds, at(t));
                            }
                        }
                    } else if b.abs() > f32::EPSILON {
                        let t = -c / b;
                        if t > 0.0 && t < 1.0 {
                            reach(&mut bounds, at(t));
                        }
                    }
                }
                from = end;
            }
            Segment::Close => from = start,
        }
    }
    bounds
}

#[inline]
fn extent_with_local(path: &[Segment], local: Option<Extent>, matrix: Affine) -> Option<Extent> {
    if let Some([x0, y0, x1, y1]) = local
        && matrix[1] == 0.0
        && matrix[2] == 0.0
    {
        let ax0 = matrix[0] * x0 + matrix[4];
        let ax1 = matrix[0] * x1 + matrix[4];
        let dy0 = matrix[3] * y0 + matrix[5];
        let dy1 = matrix[3] * y1 + matrix[5];
        return Some([ax0.min(ax1), dy0.min(dy1), ax0.max(ax1), dy0.max(dy1)]);
    }
    extent(path, matrix)
}

pub(crate) type StyleOf<'a> = &'a dyn Fn(NodeId, &Style, f32) -> (Style, f32);
pub(crate) type StyleOfRc<'a> = &'a dyn Fn(NodeId, &Style, &SharedText, f32) -> (Rc<Style>, f32);
pub(crate) type ForeignLayout<'a> =
    &'a dyn Fn(NodeId, f32, f32, &Style, &SharedText, f32) -> Option<Rc<crate::layout::LayoutBox>>;

pub(crate) type Pictures<'a> = &'a dyn Fn(NodeId) -> Option<Picture>;

// what a use element draws again: something of its own document, or of the file it names
pub(crate) trait Reuse {
    // hands over the document, the target or the root of the file, and the styles there as the
    // use element passes its own down. false when they are no other than where the target stands,
    // or there is no file
    fn draw(
        &self,
        node: NodeId,
        target: Option<NodeId>,
        draw: &mut dyn FnMut(&Document, NodeId, StyleOfRc<'_>, &dyn Reuse),
    ) -> bool;
}

// what a drawing takes from outside itself
pub(crate) struct Sources<'a> {
    pub(crate) foreign_layout: Option<ForeignLayout<'a>>,
    pub(crate) pictures: Pictures<'a>,
    // none in an image, which reads no other file
    pub(crate) reuse: Option<&'a dyn Reuse>,
}

#[derive(Clone, Copy)]
struct Frame {
    transform: Affine,
    // the nearest viewport in user units, which percentages refer to
    size: Point,
    depth: usize,
}

struct Walk<'a> {
    document: &'a Document,
    style_of: StyleOfRc<'a>,
    foreign_layout: Option<ForeignLayout<'a>>,
    pictures: Pictures<'a>,
    reuse: Option<&'a dyn Reuse>,
    budget: usize,
    // use targets being expanded, so a reference back into itself stops
    using: Vec<NodeId>,
    // pattern paint servers being expanded, so self-referential patterns stop
    patterns: Vec<NodeId>,
    // marker elements being expanded, so self-referential markers stop
    markers: Vec<NodeId>,
    extents: Vec<(NodeId, Extent)>,
    frames: Vec<(NodeId, Affine)>,
    outlines: Vec<(NodeId, Rc<[Segment]>, Affine)>,
    characters: Vec<(NodeId, Character)>,
    foreign_objects: Vec<ForeignObjectItem>,
    hits: Vec<HitPart>,
    // the use element whose copy is being drawn, which owns the copied outlines
    use_owner: Option<NodeId>,
    // the element whose reference box is being found, which leaves its own transform out
    measuring: Option<NodeId>,
    boxes: crate::hashing::HashMap<NodeId, Option<Extent>>,
}

// an svg drawn as an image fetches nothing, so it shows only the pictures its own source holds
fn own_picture(document: &Document, node: NodeId) -> Option<Picture> {
    // one may hold another in turn, which its size alone would let go on for a long way
    const MAX_NESTED_PICTURES: u32 = 8;
    thread_local! {
        static NESTED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    let (mime_type, bytes) = crate::image::decode_data_url(href(document.element(node)?)?.trim())?;
    let depth = NESTED.get();
    if depth == MAX_NESTED_PICTURES {
        return None;
    }
    NESTED.set(depth + 1);
    let image = crate::image::decode_image(&bytes, &mime_type);
    NESTED.set(depth);
    Some(Picture(std::sync::Arc::new(image.ok()?)))
}

// the rectangle an image element fills: a side it leaves out follows from the other by the
// picture's shape, or is the picture's own
pub(crate) fn picture_rect(
    element: &Element,
    style: &Style,
    reference: Point,
    font_size: f32,
    picture: Option<&Image>,
) -> Extent {
    let place = |name, reference| length_attribute(element, name, reference, font_size);
    let side = |length: &Length, name, reference| {
        length
            .resolve(reference, font_size)
            .or_else(|| place(name, reference))
            .filter(|&side| side >= 0.0)
    };
    let natural = picture.map(|picture| picture.natural(1.0));
    let ratio = natural.and_then(|natural| natural.ratio);
    let own = natural.map_or((0.0, 0.0), |natural| {
        natural.size.unwrap_or_else(|| {
            picture.map_or((0.0, 0.0), |picture| {
                (picture.width as f32, picture.height as f32)
            })
        })
    });
    let (width, height) = match (
        side(&style.width, "width", reference.0),
        side(&style.height, "height", reference.1),
    ) {
        (Some(width), Some(height)) => (width, height),
        (Some(width), None) => (width, ratio.map_or(own.1, |ratio| width / ratio)),
        (None, Some(height)) => (ratio.map_or(own.0, |ratio| height * ratio), height),
        (None, None) => own,
    };
    let x = place("x", reference.0).unwrap_or(0.0);
    let y = place("y", reference.1).unwrap_or(0.0);
    [x, y, x + width, y + height]
}

fn fitted_picture(
    picture: Picture,
    [left, top, right, bottom]: Extent,
    aspect: &str,
    transform: Affine,
    pixelated: bool,
) -> Option<PictureItem> {
    let room = (right - left, bottom - top);
    let natural = picture.0.natural(1.0);
    let size = natural
        .size
        .or_else(|| {
            let ratio = natural.ratio?;
            let width = room.0.min(room.1 * ratio);
            Some((width, width / ratio))
        })
        .unwrap_or(room);
    if size.0 <= 0.0 || size.1 <= 0.0 {
        return None;
    }
    let fitted = multiply(
        translation(left, top),
        fit((0.0, 0.0, size.0, size.1), room, aspect),
    );
    let (near, far) = (map(fitted, (0.0, 0.0)), map(fitted, size));
    let (x, y) = (near.0.max(left), near.1.max(top));
    let (width, height) = (far.0.min(right) - x, far.1.min(bottom) - y);
    Some(PictureItem {
        picture,
        size,
        fitted,
        covered: rounded_rect(x, y, width, height, 0.0, 0.0).into(),
        transform,
        pixelated,
    })
}

// the shapes an outer svg element draws into its content box
pub(crate) fn build(
    document: &Document,
    root: NodeId,
    root_style: (&Style, f32),
    viewport: (f32, f32, f32, f32),
    style_of: StyleOf<'_>,
) -> Scene {
    let root_text = SharedText::of(&crate::css::inherited_text(root_style.0));
    let adapter = |node, parent: &Style, _parent_text: &SharedText, font_size| {
        let (style, size) = style_of(node, parent, font_size);
        (Rc::new(style), size)
    };
    let style = root_style.0;
    let mut scene = build_with_foreign(
        document,
        root,
        (style, &root_text, root_style.1),
        viewport,
        &adapter,
        Sources {
            foreign_layout: None,
            pictures: &|node| own_picture(document, node),
            reuse: None,
        },
    );
    // an image has no box of its own to fade or fill: its root fades what it draws, and gives
    // its background to the whole canvas
    if style.opacity < 1.0 {
        let drawn = std::mem::take(&mut scene.items);
        scene.items.push(Item::Group(style.opacity.max(0.0), drawn));
    }
    if style.background.alpha > 0 {
        let (x, y, width, height) = viewport;
        let canvas = Shape {
            label: None,
            path: rounded_rect(x, y, width, height, 0.0, 0.0).into(),
            transform: IDENTITY,
            fill: Some((FillPaint::Solid(style.background), false)),
            stroke: None,
        };
        scene.items.insert(0, Item::Shape(canvas));
    }
    scene
}

pub(crate) fn build_with_foreign(
    document: &Document,
    root: NodeId,
    root_style: (&Style, &SharedText, f32),
    viewport: (f32, f32, f32, f32),
    style_of: StyleOfRc<'_>,
    sources: Sources<'_>,
) -> Scene {
    let mut items = Vec::new();
    let mut extents = Vec::new();
    let mut frames = Vec::new();
    let mut outlines = Vec::new();
    let mut characters = Vec::new();
    let mut foreign_objects = Vec::new();
    let mut hits = Vec::new();
    let mut spill = None;
    if let Some(element) = document.element(root)
        && let Some(view) = viewport_transform(element, (viewport.2, viewport.3))
    {
        // a viewBox takes the zoom in with the size it is fitted to
        let zoom = root_style.0.zoom;
        let (view, size) = match view_box(element) {
            Some(area) => (view, (area.2, area.3)),
            None => (
                [zoom, 0.0, 0.0, zoom, 0.0, 0.0],
                (viewport.2 / zoom, viewport.3 / zoom),
            ),
        };
        let mut walk = Walk {
            document,
            style_of,
            foreign_layout: sources.foreign_layout,
            pictures: sources.pictures,
            reuse: sources.reuse,
            budget: MAX_SCENE_ELEMENTS,
            using: Vec::new(),
            patterns: Vec::new(),
            markers: Vec::new(),
            extents: Vec::new(),
            frames: Vec::new(),
            outlines: Vec::new(),
            characters: Vec::new(),
            foreign_objects: Vec::new(),
            hits: Vec::new(),
            use_owner: None,
            measuring: None,
            boxes: Default::default(),
        };
        let frame = Frame {
            transform: multiply(translation(viewport.0, viewport.1), view),
            size,
            depth: 0,
        };
        walk.frames.push((root, frame.transform));
        render_children(&mut walk, root, root_style, frame, &mut items);
        if !root_style.0.overflow_x.clips() && !root_style.0.overflow_y.clips() {
            spill = walk
                .extents
                .iter()
                .fold(stroke_reach(&items), |all, (_, extent)| {
                    union(all, Some(*extent))
                });
        }
        extents = walk.extents;
        frames = walk.frames;
        outlines = walk.outlines;
        characters = walk.characters;
        foreign_objects = walk.foreign_objects;
        hits = walk.hits;
    }
    let mut text_ranges = HashMap::<NodeId, std::ops::Range<usize>>::default();
    let mut first = 0;
    for group in characters.chunk_by(|a, b| a.0 == b.0) {
        let end = first + group.len();
        let mut parent = Some(group[0].0);
        while let Some(node) = parent {
            text_ranges.entry(node).or_insert(first..end).end = end;
            if node == root || document.element(node).is_some_and(|el| el.name == "text") {
                break;
            }
            parent = document.parent(node);
        }
        first = end;
    }
    let characters = characters.into_iter().map(|(_, ch)| ch).collect();
    Scene {
        viewport,
        items,
        extents,
        frames,
        outlines,
        characters,
        text_ranges,
        foreign_objects,
        hits,
        spill,
    }
}

fn render_children(
    walk: &mut Walk<'_>,
    node: NodeId,
    style: (&Style, &SharedText, f32),
    frame: Frame,
    items: &mut Vec<Item>,
) -> Option<Extent> {
    let document = walk.document;
    document.element_children(node).fold(None, |all, child| {
        union(all, render(walk, child, style, frame, items))
    })
}

// an element that draws nothing still has a box, of no size
fn empty_extent(transform: Affine, origin: Point) -> Extent {
    let (x, y) = map(transform, origin);
    [x, y, x, y]
}

thread_local! {
    static SYSTEM_LANGUAGE: RefCell<String> = RefCell::new("en-US".to_owned());
}

pub(crate) fn set_system_language(language: &str) {
    SYSTEM_LANGUAGE.with(|held| language.clone_into(&mut held.borrow_mut()));
}

// whether the user's language is listed and no unknown extension is asked for
fn conditions_hold(element: &Element) -> bool {
    let extensions = svg_attr(element, "requiredExtensions").is_none_or(|listed| {
        !listed.trim().is_empty()
            && listed.split_ascii_whitespace().all(|extension| {
                matches!(
                    extension,
                    "http://www.w3.org/1999/xhtml" | "http://www.w3.org/1998/Math/MathML"
                )
            })
    });
    extensions
        && svg_attr(element, "systemLanguage").is_none_or(|listed| {
            SYSTEM_LANGUAGE.with(|held| {
                let held = held.borrow();
                listed.split(',').map(str::trim).any(|language| {
                    !language.is_empty()
                        && held
                            .get(..language.len())
                            .is_some_and(|start| start.eq_ignore_ascii_case(language))
                        && matches!(held.as_bytes().get(language.len()), None | Some(b'-'))
                })
            })
        })
}

fn is_non_rendering_tag(name: &str) -> bool {
    matches!(
        name,
        "defs"
            | "symbol"
            | "pattern"
            | "marker"
            | "clippath"
            | "clipPath"
            | "mask"
            | "filter"
            | "lineargradient"
            | "linearGradient"
            | "radialgradient"
            | "radialGradient"
            | "title"
            | "desc"
            | "metadata"
    ) || name.eq_ignore_ascii_case("clippath")
        || name.eq_ignore_ascii_case("lineargradient")
        || name.eq_ignore_ascii_case("radialgradient")
        || name.eq_ignore_ascii_case("pattern")
        || name.eq_ignore_ascii_case("marker")
}

fn render(
    walk: &mut Walk<'_>,
    node: NodeId,
    parent: (&Style, &SharedText, f32),
    frame: Frame,
    items: &mut Vec<Item>,
) -> Option<Extent> {
    if walk.budget == 0 || frame.depth >= MAX_DEPTH {
        return None;
    }
    walk.budget -= 1;
    let document = walk.document;
    let element = document
        .element(node)
        .filter(|element| element.namespace == Namespace::Svg)?;
    if is_non_rendering_tag(element.name.as_str()) {
        return None;
    }
    if !conditions_hold(element) {
        return None;
    }
    let (style, font_size) = (walk.style_of)(node, parent.0, parent.1, parent.2);
    if style.display == Display::None {
        return None;
    }
    let local = local_transform(walk, (node, element), (&style, font_size), parent, frame);
    let frame = Frame {
        transform: multiply(frame.transform, local),
        depth: frame.depth + 1,
        ..frame
    };
    if walk.using.is_empty() {
        walk.frames.push((node, frame.transform));
    }
    let (filter_url, clip_path_url, mask_url, marker_urls) = if style.svg.extras == 0 {
        (0, 0, 0, (0, 0, 0))
    } else {
        let extras = style.svg.extras();
        (
            extras.filter_url,
            extras.clip_path_url,
            extras.mask_url,
            (extras.marker_start, extras.marker_mid, extras.marker_end),
        )
    };
    let has_css_masks = style.masks.is_some();
    let has_effects = filter_url != 0 || clip_path_url != 0 || mask_url != 0 || has_css_masks;
    let needs_own = has_effects || style.opacity < 1.0;
    let outlines_start = walk.outlines.len();
    let hits_start = walk.hits.len();
    let mut own = Vec::new();
    let target = if needs_own { &mut own } else { &mut *items };
    let mut local_bbox: Option<Extent> = None;
    let extent = match element.name.as_str() {
        "g" | "a" => {
            let child_text = parent.1.child(&style);
            render_children(walk, node, (&style, &child_text, font_size), frame, target)
        }
        "switch" => {
            let chosen = document.element_children(node).find(|&child| {
                document.element(child).is_some_and(|child| {
                    child.namespace == Namespace::Svg && conditions_hold(child)
                })
            });
            let child_text = parent.1.child(&style);
            chosen.and_then(|child| {
                render(walk, child, (&style, &child_text, font_size), frame, target)
            })
        }
        "svg" => {
            let x = length_attribute(element, "x", frame.size.0, font_size).unwrap_or(0.0);
            let y = length_attribute(element, "y", frame.size.1, font_size).unwrap_or(0.0);
            let size = (
                length_attribute(element, "width", frame.size.0, font_size).unwrap_or(frame.size.0),
                length_attribute(element, "height", frame.size.1, font_size)
                    .unwrap_or(frame.size.1),
            );
            let child_text = parent.1.child(&style);
            nested_viewport(
                walk,
                (node, element),
                (&style, &child_text, font_size),
                frame,
                (x, y, size),
                target,
            )
        }
        "use" => {
            let owner = walk.use_owner;
            walk.use_owner = owner.or(Some(node));
            let child_text = parent.1.child(&style);
            let extent = render_use(
                walk,
                (node, element),
                (&style, &child_text, font_size),
                frame,
                target,
            );
            walk.use_owner = owner;
            extent
        }
        "text" => render_text(
            walk,
            node,
            element,
            (&style, parent.1, font_size),
            frame,
            target,
        ),
        tag if tag.eq_ignore_ascii_case("foreignobject") => {
            let x = length_attribute(element, "x", frame.size.0, font_size).unwrap_or(0.0);
            let y = length_attribute(element, "y", frame.size.1, font_size).unwrap_or(0.0);
            let width = style
                .width
                .resolve(frame.size.0, font_size)
                .or_else(|| length_attribute(element, "width", frame.size.0, font_size))
                .unwrap_or(0.0);
            let height = style
                .height
                .resolve(frame.size.1, font_size)
                .or_else(|| length_attribute(element, "height", frame.size.1, font_size))
                .unwrap_or(0.0);
            if let Some(layout_fn) = walk.foreign_layout {
                // its content is laid out at any size, and is drawn when it has one
                let drawn = width > 0.0 && height > 0.0;
                let fo_local: Extent = [x, y, x + width, y + height];
                local_bbox = drawn.then_some(fo_local);
                let child_text = parent.1.child(&style);
                if let Some(layout) = layout_fn(node, width, height, &style, &child_text, font_size)
                {
                    let fo_transform = multiply(frame.transform, translation(x, y));
                    let item = ForeignObjectItem {
                        node,
                        width,
                        height,
                        transform: fo_transform,
                        clip: style.overflow != crate::css::Overflow::Visible,
                        layout,
                    };
                    if drawn
                        && (style.visibility == Visibility::Visible
                            || has_visible_descendant(&item.layout))
                    {
                        target.push(Item::ForeignObject(item.clone()));
                    }
                    if drawn {
                        walk.outlines.push((
                            walk.use_owner.unwrap_or(node),
                            rounded_rect(x, y, width, height, 0.0, 0.0).into(),
                            frame.transform,
                        ));
                        walk.take_box(node, box_path(fo_local), frame.transform, style.cursor);
                        if walk.use_owner.is_none()
                            && let Some(part) = walk.hits.last_mut()
                        {
                            part.foreign = Some(item.clone());
                        }
                    }
                    if walk.using.is_empty() {
                        walk.foreign_objects.push(item);
                    }
                    let corners = [
                        map(frame.transform, (x, y)),
                        map(frame.transform, (x + width, y)),
                        map(frame.transform, (x, y + height)),
                        map(frame.transform, (x + width, y + height)),
                    ];
                    let min_x = corners.iter().map(|p| p.0).fold(f32::INFINITY, f32::min);
                    let min_y = corners.iter().map(|p| p.1).fold(f32::INFINITY, f32::min);
                    let max_x = corners
                        .iter()
                        .map(|p| p.0)
                        .fold(f32::NEG_INFINITY, f32::max);
                    let max_y = corners
                        .iter()
                        .map(|p| p.1)
                        .fold(f32::NEG_INFINITY, f32::max);
                    let extent = [min_x, min_y, max_x, max_y];
                    if !drawn && walk.using.is_empty() {
                        walk.extents.push((node, extent));
                    }
                    drawn.then_some(extent)
                } else {
                    None
                }
            } else {
                None
            }
        }
        "image" => {
            let picture = (walk.pictures)(node);
            let shown = picture.as_ref().map(|picture| &*picture.0);
            let rect = picture_rect(element, &style, frame.size, font_size, shown);
            let [left, top, right, bottom] = rect;
            if right > left && bottom > top {
                local_bbox = Some(rect);
                let path: Rc<[Segment]> =
                    rounded_rect(left, top, right - left, bottom - top, 0.0, 0.0).into();
                let aspect = svg_attr(element, "preserveAspectRatio").unwrap_or("xMidYMid meet");
                if style.visibility == Visibility::Visible
                    && let Some(picture) = picture
                    && let Some(item) =
                        fitted_picture(picture, rect, aspect, frame.transform, style.pixelated)
                {
                    target.push(Item::Picture(item));
                }
                let takes = match style.pointer_events {
                    PointerEvents::None => false,
                    PointerEvents::Painted
                    | PointerEvents::Fill
                    | PointerEvents::Stroke
                    | PointerEvents::All => true,
                    _ => style.visibility == Visibility::Visible,
                };
                if takes {
                    walk.take_box(node, path.clone(), frame.transform, style.cursor);
                }
                let extent = extent(&path, frame.transform);
                walk.outlines
                    .push((walk.use_owner.unwrap_or(node), path, frame.transform));
                extent
            } else {
                None
            }
        }
        tag => {
            shape_path(element, Some(&*style), frame.size, font_size).and_then(|(path, local)| {
                let shape_bbox = if has_effects
                    || matches!(style.svg.fill, Paint::Server(_))
                    || matches!(style.svg.stroke, Paint::Server(_))
                {
                    let bbox = local.or_else(|| extent(&path, IDENTITY));
                    local_bbox = bbox;
                    bbox
                } else {
                    None
                };
                let extent = extent_with_local(&path, local, frame.transform);
                walk.outlines.push((
                    walk.use_owner.unwrap_or(node),
                    path.clone(),
                    frame.transform,
                ));
                walk.take_shape(node, &path, frame, &style, font_size);
                if style.visibility == Visibility::Visible {
                    target.push(Item::Shape(painted(
                        walk,
                        path.clone(),
                        shape_bbox,
                        frame,
                        &style,
                        parent.1,
                        font_size,
                    )));
                    if (marker_urls.0 | marker_urls.1 | marker_urls.2) != 0
                        && matches!(tag, "path" | "line" | "polyline" | "polygon")
                    {
                        render_markers(
                            walk,
                            &path,
                            marker_urls,
                            frame,
                            (&style, parent.1, font_size),
                            target,
                        );
                    }
                }
                extent
            })
        }
    };
    // what a use draws belongs to the use, not to the element it copies
    if walk.using.is_empty() {
        let origin = || {
            let at = |name, reference| {
                length_attribute(element, name, reference, font_size).unwrap_or(0.0)
            };
            let origin = match element.name.as_str() {
                "svg" | "use" => (at("x", frame.size.0), at("y", frame.size.1)),
                "g" | "a" | "switch" | "text" | "image" | "path" | "rect" | "circle"
                | "ellipse" | "line" | "polyline" | "polygon" => (0.0, 0.0),
                _ => return None,
            };
            Some(empty_extent(frame.transform, origin))
        };
        if let Some(extent) = extent.or_else(origin) {
            walk.extents.push((node, extent));
        }
    }
    if style.pointer_events == PointerEvents::BoundingBox
        && style.visibility == Visibility::Visible
        && matches!(
            element.name.as_str(),
            "g" | "a" | "switch" | "svg" | "use" | "text"
        )
        && let Some(bounds) = walk.drawn_since(outlines_start, frame.transform)
    {
        walk.take_box(node, box_path(bounds), frame.transform, style.cursor);
        walk.hits[hits_start..].rotate_right(1);
    }
    // what takes the pointer without being painted is clipped all the same
    let takes_pointer = walk.hits.len() > hits_start;
    if needs_own && (!own.is_empty() || takes_pointer && clip_path_url != 0) {
        let bbox = if has_effects {
            local_bbox.or_else(|| walk.drawn_since(outlines_start, frame.transform))
        } else {
            None
        };
        let own_text = has_effects.then(|| parent.1.child(&style));
        let clip = own_text.as_ref().filter(|_| clip_path_url != 0);
        let clip = clip.and_then(|own_text| {
            let around = (&*style, own_text, font_size);
            build_clip_region(walk, clip_path_url, frame, bbox, around)
        });
        if let Some(region) = &clip {
            walk.clip_hits(hits_start, region);
        }
        if own.is_empty() {
            return extent;
        }
        if filter_url != 0
            && let Some(ref own_text) = own_text
            && let Some((primitives, region)) =
                build_filter(walk, filter_url, frame, bbox, (&style, own_text, font_size))
        {
            own = vec![Item::Filter {
                primitives,
                region,
                user_to_scene: frame.transform,
                children: own,
            }];
        }
        if let Some(region) = clip {
            own = vec![Item::Clip {
                region,
                children: own,
            }];
        }
        if has_css_masks
            && let Some(ref own_text) = own_text
            && let Some(masked) = build_css_mask(
                walk,
                frame,
                bbox,
                (&style, own_text, font_size),
                own.clone(),
            )
        {
            own = vec![masked];
        } else if mask_url != 0
            && let Some(ref own_text) = own_text
            && let Some(masked) = build_mask(
                walk,
                mask_url,
                frame,
                bbox,
                (&style, own_text, font_size),
                own.clone(),
            )
        {
            own = vec![masked];
        }
        if style.opacity < 1.0 {
            items.push(Item::Group(style.opacity.max(0.0), own));
        } else {
            items.extend(own);
        }
    }
    extent
}

impl Walk<'_> {
    // a box that takes the pointer all over: a picture, a run of text or an element's bounds
    fn take_box(
        &mut self,
        node: NodeId,
        path: Rc<[Segment]>,
        matrix: Affine,
        cursor: PointerCursor,
    ) {
        self.hits.push(HitPart {
            node: self.use_owner.unwrap_or(node),
            cursor,
            foreign: None,
            path,
            matrix,
            fill: Some(false),
            stroke: None,
            clips: Vec::new(),
        });
    }

    fn take_text(&mut self, node: NodeId, cell: Rc<[Segment]>, matrix: Affine, style: &Style) {
        if matches!(takes_pointer(style), (false, false)) {
            return;
        }
        let cursor = match style.cursor {
            PointerCursor::Auto if style.selectable => PointerCursor::Text,
            cursor => cursor,
        };
        self.take_box(node, cell, matrix, cursor);
    }

    fn take_shape(
        &mut self,
        node: NodeId,
        path: &Rc<[Segment]>,
        frame: Frame,
        style: &Style,
        font_size: f32,
    ) {
        if style.pointer_events == PointerEvents::BoundingBox {
            if style.visibility == Visibility::Visible
                && let Some(bounds) = extent(path, IDENTITY)
            {
                self.take_box(node, box_path(bounds), frame.transform, style.cursor);
            }
            return;
        }
        let (fill, stroke) = takes_pointer(style);
        let stroke = stroke
            .then(|| {
                let paint = FillPaint::Solid(Color::BLACK);
                Box::new(stroke_of(style, frame.size, font_size, paint))
            })
            .filter(|stroke| stroke.width > 0.0);
        if fill || stroke.is_some() {
            self.hits.push(HitPart {
                node: self.use_owner.unwrap_or(node),
                cursor: style.cursor,
                foreign: None,
                path: path.clone(),
                matrix: frame.transform,
                fill: fill.then_some(style.svg.even_odd),
                stroke,
                clips: Vec::new(),
            });
        }
    }

    // the box around what was drawn since `start`, in the space `matrix` maps from
    fn drawn_since(&self, start: usize, matrix: Affine) -> Option<Extent> {
        let into = invert(matrix)?;
        self.outlines[start..]
            .iter()
            .fold(None, |all, (_, path, matrix)| {
                union(all, extent(path, multiply(into, *matrix)))
            })
    }

    fn clip_hits(&mut self, start: usize, region: &ClipRegion) {
        if self.hits.len() > start {
            let region = Rc::new(region.clone());
            for part in &mut self.hits[start..] {
                part.clips.push(region.clone());
            }
        }
    }
}

fn box_path([left, top, right, bottom]: Extent) -> Rc<[Segment]> {
    rounded_rect(left, top, right - left, bottom - top, 0.0, 0.0).into()
}

// a nested svg or a referenced symbol establishes a new viewport at x y with this size
fn nested_viewport(
    walk: &mut Walk<'_>,
    (node, element): (NodeId, &Element),
    style: (&Style, &SharedText, f32),
    frame: Frame,
    (x, y, size): (f32, f32, Point),
    items: &mut Vec<Item>,
) -> Option<Extent> {
    if size.0 <= 0.0 || size.1 <= 0.0 {
        return None;
    }
    let view = viewport_transform(element, size)?;
    let outer = frame.transform;
    let frame = Frame {
        transform: multiply(outer, multiply(translation(x, y), view)),
        size: view_box(element).map_or(size, |view| (view.2, view.3)),
        ..frame
    };
    if !style.0.overflow.clips() {
        return render_children(walk, node, style, frame, items);
    }
    let hits_start = walk.hits.len();
    let mut own = Vec::new();
    let extent = render_children(walk, node, style, frame, &mut own);
    let region = ClipRegion {
        shapes: vec![(box_path([x, y, x + size.0, y + size.1]), outer, false)],
        nested: None,
    };
    walk.clip_hits(hits_start, &region);
    if !own.is_empty() {
        items.push(Item::Clip {
            region,
            children: own,
        });
    }
    extent
}

// the x, y, dx and dy the lists around a character give it
type Placed = [Option<f32>; 4];

// the characters of a text read so far, and what the lists give them and those ahead
#[derive(Default)]
struct TextPlaces {
    read: usize,
    places: Vec<Placed>,
}

impl TextPlaces {
    // an element's lists start at its first character and win over those around it
    fn enter(&mut self, element: &Element, viewport: Point, font_size: f32) {
        for (axis, name) in ["x", "y", "dx", "dy"].into_iter().enumerate() {
            let reference = if axis % 2 == 0 {
                viewport.0
            } else {
                viewport.1
            };
            for (index, length) in listed_lengths(element, name, reference, font_size).enumerate() {
                let at = self.read + index;
                if self.places.len() <= at {
                    self.places.resize(at + 1, Placed::default());
                }
                self.places[at][axis] = Some(length);
            }
        }
    }

    // values past the element's last character go back to what was there before it
    fn leave(&mut self, before: Vec<Placed>) {
        self.places.truncate(self.read);
        self.places.extend(before.into_iter().skip(self.read));
    }

    fn next(&mut self, character: char) -> Placed {
        let placed = self.places.get(self.read).copied().unwrap_or_default();
        self.read += character.len_utf16();
        placed
    }
}

struct TextSpan {
    node: NodeId,
    text: String,
    style: Rc<Style>,
    parent_text: SharedText,
    font_size: f32,
    explicit_x: Option<f32>,
    explicit_y: Option<f32>,
    dx: f32,
    dy: f32,
    anchor: u8,
    baseline: u8,
    from_tspan: bool,
    follows: Option<Rc<Following>>,
}

// the path a textPath's text follows, none when it refers to no path and draws nothing
struct Following(Option<Track>);

fn followed_path(document: &Document, element: &Element, font_size: f32) -> Following {
    note_reference_read();
    let path = svg_attr(element, "href")
        .or_else(|| svg_attr(element, "xlink:href"))
        .and_then(|href| href.trim().strip_prefix('#'))
        .and_then(|id| document.find_element_by_id(id))
        .and_then(|id| document.element(id))
        .filter(|path| path.namespace == Namespace::Svg && path.name == "path");
    let Some(path) = path else {
        return Following(None);
    };
    let (segments, _) = parse_path_cached(path.attr("d").unwrap_or_default());
    let transform = path.attr("transform").and_then(parse_transform);
    let transform = transform.unwrap_or(IDENTITY);
    let moved: Vec<Segment> = segments
        .iter()
        .map(|&segment| match segment {
            Segment::Move(to) => Segment::Move(map(transform, to)),
            Segment::Line(to) => Segment::Line(map(transform, to)),
            Segment::Cubic(a, b, to) => {
                Segment::Cubic(map(transform, a), map(transform, b), map(transform, to))
            }
            Segment::Close => Segment::Close,
        })
        .collect();
    let mut track = Track::of(&moved);
    if track.edges.is_empty() {
        return Following(None);
    }
    if svg_attr(element, "side") == Some("right") {
        track = track.reversed();
    }
    let length = track.length as f32;
    let start = svg_attr(element, "startOffset").unwrap_or_default().trim();
    let offset = parse_number(start)
        .or_else(|| crate::css::parse_length(start)?.resolve(length, font_size))
        .filter(|offset| offset.is_finite())
        .unwrap_or(0.0);
    let scale = path
        .attrs
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("pathLength"))
        .and_then(|(_, value)| parse_number(value.trim()))
        .filter(|&authored| authored > 0.0 && !start.ends_with('%'))
        .map_or(1.0, |authored| length / authored);
    track.offset = offset * scale;
    Following(Some(track))
}

#[allow(clippy::too_many_arguments)]
fn collect_text_spans(
    walk: &mut Walk<'_>,
    node: NodeId,
    style: &Rc<Style>,
    parent_text: &SharedText,
    font_size: f32,
    viewport: Point,
    inherited_anchor: u8,
    places: &mut TextPlaces,
    prev_space: &mut bool,
    spans: &mut Vec<TextSpan>,
    parts: &mut Vec<NodeId>,
    from_tspan: bool,
    follows: Option<&Rc<Following>>,
    depth: usize,
) {
    if depth >= MAX_DEPTH {
        return;
    }
    let document = walk.document;
    let baseline = if style.svg.extras == 0 {
        0
    } else {
        style.svg.extras().dominant_baseline
    };
    let children: Vec<NodeId> = document.children(node).to_vec();
    for child in children {
        if let Some(raw) = document.text(child) {
            let mut first = true;
            let preserve = keeps_spaces(style);
            if preserve && style.wrap && raw.chars().all(|ch| text_char(ch) == ' ') {
                continue;
            }
            for ch in raw.chars().map(text_char) {
                if !preserve && ch == ' ' && *prev_space {
                    continue;
                }
                *prev_space = ch == ' ' && !preserve;
                let placed = places.next(ch);
                if !std::mem::take(&mut first)
                    && placed == Placed::default()
                    && let Some(span) = spans.last_mut()
                {
                    span.text.push(ch);
                    continue;
                }
                spans.push(TextSpan {
                    node: child,
                    text: ch.to_string(),
                    style: Rc::clone(style),
                    parent_text: parent_text.clone(),
                    font_size,
                    explicit_x: placed[0],
                    explicit_y: placed[1],
                    dx: placed[2].unwrap_or(0.0),
                    dy: placed[3].unwrap_or(0.0),
                    anchor: inherited_anchor,
                    baseline,
                    from_tspan,
                    follows: follows.cloned(),
                });
            }
            continue;
        }
        let Some(el) = document
            .element(child)
            .filter(|el| el.namespace == Namespace::Svg)
        else {
            continue;
        };
        let is_path = el.name.eq_ignore_ascii_case("textpath");
        let is_tspan = el.name.eq_ignore_ascii_case("tspan");
        // a path inside a path has no box
        if !(is_tspan || el.name == "a" || is_path && follows.is_none()) || !conditions_hold(el) {
            continue;
        }
        let child_text = parent_text.child(style);
        let (span_style, span_font) = (walk.style_of)(child, style, &child_text, font_size);
        if span_style.display == Display::None {
            continue;
        }
        parts.push(child);
        let before = places.places.clone();
        if is_tspan {
            places.enter(el, viewport, span_font);
        }
        let own_path = is_path.then(|| Rc::new(followed_path(document, el, span_font)));
        let first_span = spans.len();
        let span_anchor = if span_style.svg.extras != 0 && span_style.svg.extras().text_anchor != 0
        {
            span_style.svg.extras().text_anchor
        } else if let Some(raw) = el.attr("text-anchor") {
            match raw.trim().to_ascii_lowercase().as_str() {
                "middle" => 1,
                "end" => 2,
                _ => 0,
            }
        } else {
            inherited_anchor
        };
        collect_text_spans(
            walk,
            child,
            &span_style,
            &child_text,
            span_font,
            viewport,
            span_anchor,
            places,
            prev_space,
            spans,
            parts,
            true,
            own_path.as_ref().or(follows),
            depth + 1,
        );
        places.leave(before);
        // a text on a path is placed from the start of the path
        if is_path && let Some(first) = spans.get_mut(first_span) {
            first.explicit_x.get_or_insert(0.0);
            first.explicit_y.get_or_insert(0.0);
        }
    }
}

impl Shape {
    fn retain_label(&mut self, text: &str, origin: Point, style: &Style, size: f32) {
        let [a, b, c, d, _, _] = self.transform;
        let Some((FillPaint::Solid(color), _)) = &self.fill else {
            return;
        };
        if self.stroke.is_some() || a <= 0.0 || b != 0.0 || c != 0.0 || a != d || !a.is_finite() {
            return;
        }
        let mut options = label_options(style, size);
        options.letter_spacing *= a;
        options.word_spacing *= a;
        self.label = Some(Box::new(Label {
            text: text.into(),
            origin: map(self.transform, origin),
            size: size * a,
            color: *color,
            stack: style.font_family,
            font: crate::layout::font_style(style, size),
            options,
        }));
    }
}

fn render_text(
    walk: &mut Walk<'_>,
    node: NodeId,
    element: &Element,
    (style, parent_text, font_size): (&Rc<Style>, &SharedText, f32),
    frame: Frame,
    target: &mut Vec<Item>,
) -> Option<Extent> {
    let document = walk.document;
    let has_parts = document.element_children(node).next().is_some();
    let mut places = TextPlaces::default();
    places.enter(element, frame.size, font_size);
    if !has_parts && places.places.len() <= 1 {
        let TextOutline {
            path,
            cell,
            characters,
            text,
            origin,
        } = text_path(document, node, element, style, font_size, frame)?;
        let shape_bbox = if matches!(style.svg.fill, Paint::Server(_))
            || matches!(style.svg.stroke, Paint::Server(_))
        {
            extent(&path, IDENTITY)
        } else {
            None
        };
        let ext = extent(&cell, frame.transform);
        if walk.use_owner.is_none() {
            walk.characters
                .extend(characters.into_iter().map(|character| (node, character)));
        }
        walk.take_text(node, cell.clone(), frame.transform, style);
        walk.outlines
            .push((walk.use_owner.unwrap_or(node), cell, frame.transform));
        if style.visibility == Visibility::Visible && !path.is_empty() {
            let mut shape = painted(walk, path, shape_bbox, frame, style, parent_text, font_size);
            shape.retain_label(&text, origin, style, font_size);
            target.push(Item::Shape(shape));
        }
        return ext;
    }

    let scale = text_scale(frame);
    let root_anchor = resolve_text_anchor(document, node, style);
    // leading whitespace in svg text is trimmed
    let mut prev_space = true;
    let mut spans = Vec::new();
    let mut parts = Vec::new();
    collect_text_spans(
        walk,
        node,
        style,
        parent_text,
        font_size,
        frame.size,
        root_anchor,
        &mut places,
        &mut prev_space,
        &mut spans,
        &mut parts,
        false,
        None,
        frame.depth,
    );
    // trim trailing whitespace across the final span
    while let Some(last) = spans.last_mut() {
        if keeps_spaces(&last.style) {
            break;
        }
        let trimmed_len = last.text.trim_end_matches(' ').len();
        last.text.truncate(trimmed_len);
        if last.text.is_empty() {
            spans.pop();
        } else {
            break;
        }
    }
    let mut part_extents: HashMap<NodeId, Option<Extent>> = HashMap::default();
    let fonts = crate::font::active_fonts();
    let mut total_extent: Option<Extent> = None;
    let mut cursor_x = 0.0_f32;
    let mut cursor_y = 0.0_f32;
    let mut drawn_to = (0.0, 0.0);
    let mut idx = 0;
    while idx < spans.len() {
        // group spans into one text chunk until the next span with an explicit x or y
        let chunk_start = idx;
        idx += 1;
        while idx < spans.len()
            && spans[idx].explicit_x.is_none()
            && spans[idx].explicit_y.is_none()
        {
            idx += 1;
        }
        let chunk = &spans[chunk_start..idx];
        let mut cx = chunk[0].explicit_x.unwrap_or(cursor_x);
        let mut cy = chunk[0].explicit_y.unwrap_or(cursor_y);
        let start_x = cx + chunk[0].dx;
        let mut shaped_runs = Vec::with_capacity(chunk.len());
        for span in chunk {
            cx += span.dx;
            cy += span.dy;
            let run = spaced_run(&span.text, &span.style, span.font_size);
            let span_x = cx;
            cx += span_width(run.width, scale);
            shaped_runs.push((span, run, span_x, cy));
        }
        let chunk_width = (cx - start_x).max(0.0);
        let anchor_shift = match chunk[0].anchor {
            1 => -chunk_width / 2.0,
            2 => -chunk_width,
            _ => 0.0,
        };
        cursor_x = cx + anchor_shift;
        cursor_y = cy;
        // what follows a text on a path goes on from the end of the path, or from the
        // last letter drawn when there is no path
        let mut moved = (0.0, 0.0);
        let mut left: Option<Point> = None;
        for (span, run, span_x, span_y) in shaped_runs {
            let track = match span.follows.as_deref() {
                Some(Following(track)) => {
                    let end = track
                        .as_ref()
                        .map_or(drawn_to, |track| track.at(track.length as f32).0);
                    left = Some(end);
                    moved = (0.0, 0.0);
                    track.as_ref()
                }
                None => {
                    if let Some(end) = left.take() {
                        moved = (end.0 - span_x - anchor_shift, end.1 - span_y);
                    }
                    None
                }
            };
            let hidden = span.follows.is_some() && track.is_none();
            let (span_x, span_y) = (span_x + moved.0, span_y + moved.1);
            let metrics = fonts.metrics(
                span.style.font_family,
                span.font_size,
                crate::layout::font_style(&span.style, span.font_size),
            );
            let base_y = span_y + svg_baseline_shift(span.baseline, &metrics, span.font_size);
            let mut segs = Vec::new();
            let ink = append_shaped_run(
                &mut segs,
                &run,
                span.font_size,
                (span_x + anchor_shift, base_y),
                track,
                scale,
            );
            if walk.use_owner.is_none() {
                let mut characters = run_characters(
                    &span.text,
                    &run,
                    &span.style,
                    span.font_size,
                    (span_x + anchor_shift, base_y),
                    scale,
                );
                if span.follows.is_some() {
                    for character in &mut characters {
                        // a letter off the path has no place at all
                        character.turn = track
                            .and_then(|track| track.turn(character.x, character.advance))
                            .unwrap_or_default();
                    }
                }
                walk.characters.extend(
                    characters
                        .into_iter()
                        .map(|character| (span.node, character)),
                );
            }
            if hidden {
                continue;
            }
            if track.is_none() {
                drawn_to = (span_x + anchor_shift + span_width(run.width, scale), span_y);
            }
            let mut cells = Vec::new();
            let mut add_cell = |x: f32, width: f32, transform: Affine| {
                let baseline = (span_x + anchor_shift + x, base_y);
                let cell = text_cell(&metrics, baseline, width, ink);
                cells.push((cell, transform));
            };
            if let Some(track) = track {
                for glyph in &run.glyphs {
                    let x = span_x + anchor_shift + glyph.x;
                    if let Some(turn) = track.turn(x, glyph.advance) {
                        add_cell(glyph.x, glyph.advance, multiply(frame.transform, turn));
                    }
                }
            } else {
                add_cell(0.0, span_width(run.width, scale), frame.transform);
            }
            let mut run_extent = None;
            for (cell, transform) in cells {
                run_extent = union(run_extent, extent(&cell, transform));
                walk.take_text(span.node, cell.clone(), transform, &span.style);
                walk.outlines
                    .push((walk.use_owner.unwrap_or(span.node), cell, transform));
            }
            total_extent = union(total_extent, run_extent);
            let around =
                std::iter::successors(document.parent(span.node), |&id| document.parent(id));
            for part in around.take_while(|&part| part != node) {
                let held = part_extents.entry(part).or_default();
                *held = union(*held, run_extent);
            }
            if segs.is_empty() {
                continue;
            }
            let path: Rc<[Segment]> = Rc::from(segs);
            let shape_bbox = if matches!(span.style.svg.fill, Paint::Server(_))
                || matches!(span.style.svg.stroke, Paint::Server(_))
            {
                extent(&path, IDENTITY)
            } else {
                None
            };
            if span.style.visibility == Visibility::Visible {
                let mut shape = painted(
                    walk,
                    path,
                    shape_bbox,
                    frame,
                    &span.style,
                    &span.parent_text,
                    span.font_size,
                );
                if track.is_none() {
                    shape.retain_label(
                        &span.text,
                        (span_x + anchor_shift, base_y),
                        &span.style,
                        span.font_size,
                    );
                }
                let shape_item = Item::Shape(shape);
                if span.from_tspan && span.style.opacity < 1.0 {
                    target.push(Item::Group(span.style.opacity.max(0.0), vec![shape_item]));
                } else {
                    target.push(shape_item);
                }
            }
        }
    }
    if walk.using.is_empty() {
        for part in parts {
            walk.frames.push((part, frame.transform));
            let extent = part_extents.get(&part).copied().flatten();
            let extent = extent.unwrap_or_else(|| empty_extent(frame.transform, (0.0, 0.0)));
            walk.extents.push((part, extent));
        }
    }
    total_extent
}

#[derive(Clone, Copy)]
struct MarkerVertex {
    point: Point,
    in_angle: Option<f32>,
    out_angle: Option<f32>,
}

fn dir_angle(from: Point, to: Point) -> Option<f32> {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    (dx * dx + dy * dy > 1e-10).then(|| dy.atan2(dx))
}

fn bisect_angle(a: Option<f32>, b: Option<f32>) -> f32 {
    match (a, b) {
        (Some(a), Some(b)) => {
            let (sa, ca) = a.sin_cos();
            let (sb, cb) = b.sin_cos();
            let (sx, sy) = (ca + cb, sa + sb);
            if sx * sx + sy * sy > 1e-10 {
                sy.atan2(sx)
            } else {
                a + std::f32::consts::FRAC_PI_2
            }
        }
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => 0.0,
    }
}

fn marker_vertices(path: &[Segment]) -> Vec<MarkerVertex> {
    let mut vertices: Vec<MarkerVertex> = Vec::new();
    let mut subpath_start: Option<usize> = None;
    let mut current = (0.0_f32, 0.0_f32);
    let mut start_pt = (0.0_f32, 0.0_f32);
    for &seg in path {
        match seg {
            Segment::Move(pt) => {
                subpath_start = Some(vertices.len());
                vertices.push(MarkerVertex {
                    point: pt,
                    in_angle: None,
                    out_angle: None,
                });
                current = pt;
                start_pt = pt;
            }
            Segment::Line(pt) => {
                let ang = dir_angle(current, pt);
                if let Some(prev) = vertices.last_mut()
                    && prev.out_angle.is_none()
                {
                    prev.out_angle = ang;
                }
                vertices.push(MarkerVertex {
                    point: pt,
                    in_angle: ang,
                    out_angle: None,
                });
                current = pt;
            }
            Segment::Cubic(c1, c2, end) => {
                let out_ang = dir_angle(current, c1)
                    .or_else(|| dir_angle(current, c2))
                    .or_else(|| dir_angle(current, end));
                let in_ang = dir_angle(c2, end)
                    .or_else(|| dir_angle(c1, end))
                    .or_else(|| dir_angle(current, end));
                if let Some(prev) = vertices.last_mut()
                    && prev.out_angle.is_none()
                {
                    prev.out_angle = out_ang;
                }
                vertices.push(MarkerVertex {
                    point: end,
                    in_angle: in_ang,
                    out_angle: None,
                });
                current = end;
            }
            Segment::Close => {
                let ang = dir_angle(current, start_pt);
                if let Some(prev) = vertices.last_mut()
                    && prev.out_angle.is_none()
                {
                    prev.out_angle = ang;
                }
                let first_out = subpath_start.and_then(|i| vertices.get(i)?.out_angle);
                vertices.push(MarkerVertex {
                    point: start_pt,
                    in_angle: ang,
                    out_angle: first_out,
                });
                current = start_pt;
            }
        }
    }
    vertices
}

fn parse_marker_orient(raw: Option<&str>, auto_angle: f32, is_start: bool) -> f32 {
    let Some(raw) = raw.map(str::trim) else {
        return 0.0;
    };
    if raw.eq_ignore_ascii_case("auto") {
        return auto_angle;
    }
    if raw.eq_ignore_ascii_case("auto-start-reverse") {
        return if is_start {
            auto_angle + std::f32::consts::PI
        } else {
            auto_angle
        };
    }
    let lower = raw.to_ascii_lowercase();
    if let Some(deg) = lower.strip_suffix("deg").and_then(parse_number) {
        return deg.to_radians();
    }
    if let Some(rad) = lower.strip_suffix("rad").and_then(parse_number) {
        return rad;
    }
    if let Some(grad) = lower.strip_suffix("grad").and_then(parse_number) {
        return grad * std::f32::consts::PI / 200.0;
    }
    if let Some(turn) = lower.strip_suffix("turn").and_then(parse_number) {
        return turn * std::f32::consts::TAU;
    }
    parse_number(&lower).map_or(0.0, f32::to_radians)
}

fn render_markers(
    walk: &mut Walk<'_>,
    path: &[Segment],
    (start_id, mid_id, end_id): (u32, u32, u32),
    frame: Frame,
    parent: (&Style, &SharedText, f32),
    target: &mut Vec<Item>,
) {
    let vertices = marker_vertices(path);
    if vertices.is_empty() {
        return;
    }
    let diagonal = frame.size.0.hypot(frame.size.1) / std::f32::consts::SQRT_2;
    let stroke_width = parent
        .0
        .svg
        .stroke_width
        .resolve(diagonal, parent.2)
        .unwrap_or(1.0);
    let last = vertices.len() - 1;
    for (idx, v) in vertices.iter().enumerate() {
        let (handle, auto_angle, is_start) = if idx == 0 {
            (start_id, v.out_angle.or(v.in_angle).unwrap_or(0.0), true)
        } else if idx == last {
            (end_id, v.in_angle.or(v.out_angle).unwrap_or(0.0), false)
        } else {
            (mid_id, bisect_angle(v.in_angle, v.out_angle), false)
        };
        if handle == 0 {
            continue;
        }
        render_single_marker(
            walk,
            handle,
            v.point,
            auto_angle,
            is_start,
            stroke_width,
            frame,
            parent,
            target,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_single_marker(
    walk: &mut Walk<'_>,
    handle: u32,
    at: Point,
    auto_angle: f32,
    is_start: bool,
    stroke_width: f32,
    frame: Frame,
    parent: (&Style, &SharedText, f32),
    target: &mut Vec<Item>,
) {
    if frame.depth >= MAX_DEPTH {
        return;
    }
    let Some(id) = ref_name(handle) else {
        return;
    };
    note_reference_read();
    let Some(marker_node) = walk.document.find_element_by_id(&id) else {
        return;
    };
    if walk.markers.contains(&marker_node) {
        return;
    }
    let Some(marker_el) = walk
        .document
        .element(marker_node)
        .filter(|el| el.namespace == Namespace::Svg && el.name.eq_ignore_ascii_case("marker"))
    else {
        return;
    };
    let (marker_style, marker_font) = (walk.style_of)(marker_node, parent.0, parent.1, parent.2);
    if marker_style.display == Display::None {
        return;
    }
    let mw = length_attribute(marker_el, "markerWidth", frame.size.0, marker_font).unwrap_or(3.0);
    let mh = length_attribute(marker_el, "markerHeight", frame.size.1, marker_font).unwrap_or(3.0);
    if mw <= 0.0 || mh <= 0.0 {
        return;
    }
    let unit_scale = if svg_attr(marker_el, "markerUnits")
        .is_some_and(|u| u.trim().eq_ignore_ascii_case("userSpaceOnUse"))
    {
        1.0
    } else {
        if stroke_width <= 0.0 {
            return;
        }
        stroke_width
    };
    let vb = svg_attr(marker_el, "viewBox").and_then(|raw| match parse_numbers(raw)?.as_slice() {
        &[vx, vy, vbw, vbh] if vbw > 0.0 && vbh > 0.0 => Some((vx, vy, vbw, vbh)),
        _ => None,
    });
    let (view_fit, child_size) = if let Some(view) = vb {
        let aspect = svg_attr(marker_el, "preserveAspectRatio").unwrap_or("");
        (fit(view, (mw, mh), aspect), (view.2, view.3))
    } else {
        (IDENTITY, (mw, mh))
    };
    let ref_x = match svg_attr(marker_el, "refX").map(str::trim) {
        Some(s) if s.eq_ignore_ascii_case("left") => 0.0,
        Some(s) if s.eq_ignore_ascii_case("center") => child_size.0 * 0.5,
        Some(s) if s.eq_ignore_ascii_case("right") => child_size.0,
        _ => length_attribute(marker_el, "refX", child_size.0, marker_font).unwrap_or(0.0),
    };
    let ref_y = match svg_attr(marker_el, "refY").map(str::trim) {
        Some(s) if s.eq_ignore_ascii_case("top") => 0.0,
        Some(s) if s.eq_ignore_ascii_case("center") => child_size.1 * 0.5,
        Some(s) if s.eq_ignore_ascii_case("bottom") => child_size.1,
        _ => length_attribute(marker_el, "refY", child_size.1, marker_font).unwrap_or(0.0),
    };
    let angle = parse_marker_orient(svg_attr(marker_el, "orient"), auto_angle, is_start);
    let (sin, cos) = angle.sin_cos();
    let place = [
        cos * unit_scale,
        sin * unit_scale,
        -sin * unit_scale,
        cos * unit_scale,
        at.0,
        at.1,
    ];
    // map ref point to marker origin (at.0, at.1) after viewbox scaling
    let mapped_ref = map(view_fit, (ref_x, ref_y));
    let viewport_xform = multiply(
        frame.transform,
        multiply(place, translation(-mapped_ref.0, -mapped_ref.1)),
    );
    let content_xform = multiply(viewport_xform, view_fit);
    let marker_text = parent.1.child(&marker_style);
    let extents_len = walk.extents.len();
    let frames_len = walk.frames.len();
    let outlines_len = walk.outlines.len();
    let hits_len = walk.hits.len();
    let characters_len = walk.characters.len();
    let saved_owner = walk.use_owner;
    walk.use_owner = None;
    walk.markers.push(marker_node);
    let mut marker_items = Vec::new();
    let marker_frame = Frame {
        transform: content_xform,
        size: child_size,
        depth: frame.depth + 1,
    };
    render_children(
        walk,
        marker_node,
        (&marker_style, &marker_text, marker_font),
        marker_frame,
        &mut marker_items,
    );
    walk.markers.pop();
    walk.use_owner = saved_owner;
    walk.extents.truncate(extents_len);
    walk.frames.truncate(frames_len);
    walk.outlines.truncate(outlines_len);
    walk.hits.truncate(hits_len);
    walk.characters.truncate(characters_len);
    if marker_items.is_empty() {
        return;
    }
    // markers default to overflow: hidden per svg 2 ua stylesheet unless overflow="visible"
    let visible_overflow =
        svg_attr(marker_el, "overflow").is_some_and(|v| v.trim().eq_ignore_ascii_case("visible"));
    if !visible_overflow {
        let clip_rect: Rc<[Segment]> = Rc::from([
            Segment::Move((0.0, 0.0)),
            Segment::Line((mw, 0.0)),
            Segment::Line((mw, mh)),
            Segment::Line((0.0, mh)),
            Segment::Close,
        ]);
        marker_items = vec![Item::Clip {
            region: ClipRegion {
                shapes: vec![(clip_rect, viewport_xform, false)],
                nested: None,
            },
            children: marker_items,
        }];
    }
    if marker_style.opacity < 1.0 {
        target.push(Item::Group(marker_style.opacity.max(0.0), marker_items));
    } else {
        target.extend(marker_items);
    }
}

thread_local! {
    static REFERENCE_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

// how many times a drawing has looked an element up by id, so a box kept from one layout to
// the next can tell it reads past its own subtree
pub(crate) fn reference_reads() -> u64 {
    REFERENCE_READS.with(std::cell::Cell::get)
}

// a kept answer that drew by reference reads by reference wherever it is taken
pub(crate) fn note_reference_read() {
    REFERENCE_READS.with(|reads| reads.set(reads.get() + 1));
}

// the address of the file a use element draws from, and what in it, for one that names another
// file than its own
pub(crate) fn reused_file(element: &Element) -> Option<(&str, Option<&str>)> {
    if element.name != "use" || element.namespace != Namespace::Svg {
        return None;
    }
    let reference = href(element)?.trim();
    let (file, id) = match reference.split_once('#') {
        Some((file, id)) => (file, Some(id)),
        None => (reference, None),
    };
    (!file.is_empty()).then_some((file, id))
}

fn render_use(
    walk: &mut Walk<'_>,
    (node, element): (NodeId, &Element),
    style: (&Style, &SharedText, f32),
    frame: Frame,
    items: &mut Vec<Item>,
) -> Option<Extent> {
    let file = reused_file(element);
    let target = if file.is_some() {
        None
    } else {
        note_reference_read();
        let id = href(element)?.trim().strip_prefix('#')?;
        Some(walk.document.find_element_by_id(id)?)
    };
    let reuse = walk.reuse;
    let mut extent = None;
    let mut draw = |document: &Document, root, style_of: StyleOfRc<'_>, nested: &dyn Reuse| {
        let from = match file {
            Some((_, Some(id))) => document.find_element_by_id(id),
            _ => Some(root),
        };
        let Some(from) = from else {
            return;
        };
        let held = |node| own_picture(document, node);
        let own = file.is_none();
        let mut inner = Walk {
            document,
            style_of,
            foreign_layout: walk.foreign_layout.filter(|_| own),
            pictures: if own { walk.pictures } else { &held },
            reuse: Some(nested),
            budget: walk.budget,
            using: Vec::new(),
            patterns: Vec::new(),
            markers: Vec::new(),
            extents: Vec::new(),
            frames: Vec::new(),
            outlines: Vec::new(),
            characters: Vec::new(),
            foreign_objects: Vec::new(),
            hits: Vec::new(),
            use_owner: walk.use_owner,
            measuring: None,
            boxes: Default::default(),
        };
        if own {
            inner.using.append(&mut walk.using);
            inner.patterns.append(&mut walk.patterns);
            inner.markers.append(&mut walk.markers);
        }
        extent = render_copy(&mut inner, element, from, style, frame, items);
        if own {
            walk.using = inner.using;
            walk.patterns = inner.patterns;
            walk.markers = inner.markers;
        }
        walk.budget = inner.budget;
        walk.outlines.append(&mut inner.outlines);
        walk.hits.append(&mut inner.hits);
    };
    if reuse.is_some_and(|reuse| reuse.draw(node, target, &mut draw)) {
        return extent;
    }
    render_copy(walk, element, target?, style, frame, items)
}

fn render_copy(
    walk: &mut Walk<'_>,
    element: &Element,
    target: NodeId,
    style: (&Style, &SharedText, f32),
    frame: Frame,
    items: &mut Vec<Item>,
) -> Option<Extent> {
    let document = walk.document;
    if walk.using.contains(&target) {
        return None;
    }
    let length = |name: &str, reference: f32| length_attribute(element, name, reference, style.2);
    let x = length("x", frame.size.0).unwrap_or(0.0);
    let y = length("y", frame.size.1).unwrap_or(0.0);
    walk.using.push(target);
    let extent = match document.element(target) {
        Some(symbol)
            if symbol.namespace == Namespace::Svg
                && matches!(symbol.name.as_str(), "symbol" | "svg") =>
        {
            let (symbol_style, font_size) = (walk.style_of)(target, style.0, style.1, style.2);
            if symbol_style.display == Display::None {
                None
            } else {
                let sym_text = style.1.child(&symbol_style);
                let side = |name: &str, reference: f32| {
                    length(name, reference)
                        .or_else(|| length_attribute(symbol, name, reference, font_size))
                        .unwrap_or(reference)
                };
                let size = (side("width", frame.size.0), side("height", frame.size.1));
                let sym_x =
                    x + length_attribute(symbol, "x", frame.size.0, font_size).unwrap_or(0.0);
                let sym_y =
                    y + length_attribute(symbol, "y", frame.size.1, font_size).unwrap_or(0.0);
                let local = local_transform(
                    walk,
                    (target, symbol),
                    (&symbol_style, font_size),
                    style,
                    frame,
                );
                let sym_frame = Frame {
                    transform: multiply(frame.transform, local),
                    ..frame
                };
                let (filter_url, clip_path_url, mask_url) = if symbol_style.svg.extras == 0 {
                    (0, 0, 0)
                } else {
                    let extras = symbol_style.svg.extras();
                    (extras.filter_url, extras.clip_path_url, extras.mask_url)
                };
                let has_css_masks = symbol_style.masks.is_some();
                let needs_own = filter_url != 0
                    || clip_path_url != 0
                    || mask_url != 0
                    || has_css_masks
                    || symbol_style.opacity < 1.0;
                let mut own = Vec::new();
                let dst = if needs_own { &mut own } else { &mut *items };
                let outlines_start = walk.outlines.len();
                let hits_start = walk.hits.len();
                let ext = nested_viewport(
                    walk,
                    (target, symbol),
                    (&symbol_style, &sym_text, font_size),
                    sym_frame,
                    (sym_x, sym_y, size),
                    dst,
                );
                if needs_own && !own.is_empty() {
                    let bbox = if filter_url != 0
                        || clip_path_url != 0
                        || mask_url != 0
                        || has_css_masks
                    {
                        walk.drawn_since(outlines_start, sym_frame.transform)
                    } else {
                        None
                    };
                    if filter_url != 0
                        && let Some((primitives, region)) = build_filter(
                            walk,
                            filter_url,
                            sym_frame,
                            bbox,
                            (&symbol_style, &sym_text, font_size),
                        )
                    {
                        own = vec![Item::Filter {
                            primitives,
                            region,
                            user_to_scene: sym_frame.transform,
                            children: own,
                        }];
                    }
                    if clip_path_url != 0
                        && let Some(region) = build_clip_region(
                            walk,
                            clip_path_url,
                            sym_frame,
                            bbox,
                            (&symbol_style, &sym_text, font_size),
                        )
                    {
                        walk.clip_hits(hits_start, &region);
                        own = vec![Item::Clip {
                            region,
                            children: own,
                        }];
                    }
                    if has_css_masks
                        && let Some(masked) = build_css_mask(
                            walk,
                            sym_frame,
                            bbox,
                            (&symbol_style, &sym_text, font_size),
                            own.clone(),
                        )
                    {
                        own = vec![masked];
                    } else if mask_url != 0
                        && let Some(masked) = build_mask(
                            walk,
                            mask_url,
                            sym_frame,
                            bbox,
                            (&symbol_style, &sym_text, font_size),
                            own.clone(),
                        )
                    {
                        own = vec![masked];
                    }
                    if symbol_style.opacity < 1.0 {
                        items.push(Item::Group(symbol_style.opacity.max(0.0), own));
                    } else {
                        items.extend(own);
                    }
                }
                ext
            }
        }
        _ => {
            let frame = Frame {
                transform: multiply(frame.transform, translation(x, y)),
                ..frame
            };
            render(walk, target, style, frame, items)
        }
    };
    walk.using.pop();
    extent
}

fn stroke_width(style: &Style, viewport: Point, font_size: f32) -> f32 {
    let diagonal = viewport.0.hypot(viewport.1) / std::f32::consts::SQRT_2;
    style
        .svg
        .stroke_width
        .resolve(diagonal, font_size)
        .unwrap_or(1.0)
}

fn stroke_of(style: &Style, viewport: Point, font_size: f32, paint: FillPaint) -> Stroke {
    let presentation = style.svg;
    let (miter_limit, dash, dash_offset) = if presentation.extras == 0 {
        (4.0, Vec::new(), 0.0)
    } else {
        let extras = presentation.extras();
        (
            extras.miter_limit,
            dash_values(extras.stroke_dasharray)
                .map(|dash| dash.to_vec())
                .unwrap_or_default(),
            extras.stroke_dashoffset,
        )
    };
    Stroke {
        paint,
        width: stroke_width(style, viewport, font_size),
        non_scaling: presentation.non_scaling_stroke,
        cap: presentation.line_cap,
        join: presentation.line_join,
        miter_limit,
        dash,
        dash_offset,
        under: style.text_decoration.stroke.under,
    }
}

fn painted(
    walk: &mut Walk<'_>,
    path: Rc<[Segment]>,
    bbox: Option<Extent>,
    frame: Frame,
    style: &Style,
    parent_text: &SharedText,
    font_size: f32,
) -> Shape {
    let presentation = style.svg;
    let width = stroke_width(style, frame.size, font_size);
    let fill = resolve_paint(
        walk,
        presentation.fill,
        presentation.fill_opacity,
        bbox,
        frame,
        style,
        parent_text,
        font_size,
    )
    .map(|paint| (paint, presentation.even_odd));
    let stroke = (width > 0.0)
        .then(|| {
            resolve_paint(
                walk,
                presentation.stroke,
                presentation.stroke_opacity,
                bbox,
                frame,
                style,
                parent_text,
                font_size,
            )
        })
        .flatten()
        .map(|paint| stroke_of(style, frame.size, font_size, paint));
    Shape {
        label: None,
        path,
        transform: frame.transform,
        fill,
        stroke,
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_paint(
    walk: &mut Walk<'_>,
    paint: Paint,
    opacity: f32,
    bbox: Option<Extent>,
    frame: Frame,
    style: &Style,
    parent_text: &SharedText,
    font_size: f32,
) -> Option<FillPaint> {
    if opacity <= 0.0 {
        return None;
    }
    match paint {
        Paint::None => None,
        Paint::Color(color) => {
            let scaled = color.scale_alpha(opacity);
            (scaled.alpha > 0).then_some(FillPaint::Solid(scaled))
        }
        Paint::CurrentColor => {
            let scaled = style.color.scale_alpha(opacity);
            (scaled.alpha > 0).then_some(FillPaint::Solid(scaled))
        }
        Paint::Server(handle) => {
            let server = server_ref(handle)?;
            let own_text = parent_text.child(style);
            if let Some(resolved) = resolve_paint_server(
                walk,
                server.id,
                opacity,
                bbox,
                frame,
                (style, &own_text, font_size),
            ) {
                return Some(resolved);
            }
            let fallback = if server.fallback_current {
                Some(style.color)
            } else {
                server.fallback
            };
            fallback
                .map(|color| color.scale_alpha(opacity))
                .filter(|color| color.alpha > 0)
                .map(FillPaint::Solid)
        }
    }
}

fn parse_unit_coord(value: &str, object_bbox: bool, reference: f32, font_size: f32) -> Option<f32> {
    let trimmed = value.trim();
    if object_bbox {
        if let Some(percent) = trimmed.strip_suffix('%') {
            return parse_number(percent).map(|v| v / 100.0);
        }
        return parse_number(trimmed);
    }
    parse_number(trimmed)
        .or_else(|| crate::css::parse_length(trimmed)?.resolve(reference, font_size))
        .filter(|v| v.is_finite())
}

fn parse_stop_offset(value: &str) -> Option<f32> {
    let trimmed = value.trim();
    let offset = match trimmed.strip_suffix('%') {
        Some(percent) => parse_number(percent)? / 100.0,
        None => parse_number(trimmed)?,
    };
    Some(offset.clamp(0.0, 1.0))
}

fn resolve_paint_server(
    walk: &mut Walk<'_>,
    handle: u32,
    opacity: f32,
    bbox: Option<Extent>,
    frame: Frame,
    parent: (&Style, &SharedText, f32),
) -> Option<FillPaint> {
    let id = ref_name(handle)?;
    note_reference_read();
    let start = walk.document.find_element_by_id(&id)?;
    let start_el = walk
        .document
        .element(start)
        .filter(|el| el.namespace == Namespace::Svg)?;
    match start_el.name.to_ascii_lowercase().as_str() {
        "lineargradient" => resolve_gradient(walk, start, true, opacity, bbox, frame, parent),
        "radialgradient" => resolve_gradient(walk, start, false, opacity, bbox, frame, parent),
        "pattern" => resolve_pattern(walk, start, opacity, bbox, frame, parent),
        _ => None,
    }
}

fn resolve_pattern(
    walk: &mut Walk<'_>,
    start: NodeId,
    opacity: f32,
    bbox: Option<Extent>,
    frame: Frame,
    parent: (&Style, &SharedText, f32),
) -> Option<FillPaint> {
    if walk.patterns.contains(&start) || frame.depth >= MAX_DEPTH {
        return None;
    }
    let document = walk.document;
    // follow href / xlink:href template chain with cycle protection
    let mut chain = vec![start];
    let mut current = start;
    for _ in 0..16 {
        let Some(el) = document.element(current) else {
            break;
        };
        let next = svg_attr(el, "href")
            .or_else(|| svg_attr(el, "xlink:href"))
            .and_then(|href| href.trim().strip_prefix('#'))
            .and_then(|ref_id| document.find_element_by_id(ref_id));
        let Some(next_id) = next else {
            break;
        };
        if chain.contains(&next_id) {
            break;
        }
        let Some(next_el) = document
            .element(next_id)
            .filter(|el| el.namespace == Namespace::Svg && el.name.eq_ignore_ascii_case("pattern"))
        else {
            break;
        };
        let _ = next_el;
        chain.push(next_id);
        current = next_id;
    }
    let attr_in_chain = |name: &str| -> Option<&str> {
        chain
            .iter()
            .find_map(|&node_id| document.element(node_id).and_then(|el| svg_attr(el, name)))
    };
    let children_node = chain.iter().copied().find(|&node_id| {
        document.element_children(node_id).any(|child| {
            document.element(child).is_some_and(|el| {
                el.namespace == Namespace::Svg
                    && !matches!(el.name.as_str(), "title" | "desc" | "metadata")
            })
        })
    })?;
    let object_bbox = !attr_in_chain("patternUnits")
        .is_some_and(|u| u.trim().eq_ignore_ascii_case("userSpaceOnUse"));
    let (vw, vh) = frame.size;
    let (tile_x, tile_y, tile_w, tile_h) = if object_bbox {
        let [bx, by, bx2, by2] = bbox?;
        let bw = bx2 - bx;
        let bh = by2 - by;
        if bw <= 0.0 || bh <= 0.0 {
            return None;
        }
        let raw_x = attr_in_chain("x")
            .and_then(|v| parse_unit_coord(v, true, vw, parent.2))
            .unwrap_or(0.0);
        let raw_y = attr_in_chain("y")
            .and_then(|v| parse_unit_coord(v, true, vh, parent.2))
            .unwrap_or(0.0);
        let raw_w = attr_in_chain("width").and_then(|v| parse_unit_coord(v, true, vw, parent.2))?;
        let raw_h =
            attr_in_chain("height").and_then(|v| parse_unit_coord(v, true, vh, parent.2))?;
        if raw_w <= 0.0 || raw_h <= 0.0 {
            return None;
        }
        (bx + raw_x * bw, by + raw_y * bh, raw_w * bw, raw_h * bh)
    } else {
        let tx = attr_in_chain("x")
            .and_then(|v| parse_unit_coord(v, false, vw, parent.2))
            .unwrap_or(0.0);
        let ty = attr_in_chain("y")
            .and_then(|v| parse_unit_coord(v, false, vh, parent.2))
            .unwrap_or(0.0);
        let tw = attr_in_chain("width").and_then(|v| parse_unit_coord(v, false, vw, parent.2))?;
        let th = attr_in_chain("height").and_then(|v| parse_unit_coord(v, false, vh, parent.2))?;
        if tw <= 0.0 || th <= 0.0 {
            return None;
        }
        (tx, ty, tw, th)
    };
    let to_user = attr_in_chain("patternTransform")
        .and_then(parse_transform)
        .unwrap_or(IDENTITY);
    let vb = attr_in_chain("viewBox").and_then(|raw| match parse_numbers(raw)?.as_slice() {
        &[vx, vy, vbw, vbh] => Some((vx, vy, vbw, vbh)),
        _ => None,
    });
    let (content_to_tile, child_size) = if let Some(view) = vb {
        if view.2 <= 0.0 || view.3 <= 0.0 {
            return None;
        }
        let aspect = attr_in_chain("preserveAspectRatio").unwrap_or("");
        (fit(view, (tile_w, tile_h), aspect), (view.2, view.3))
    } else if attr_in_chain("patternContentUnits")
        .is_some_and(|u| u.trim().eq_ignore_ascii_case("objectBoundingBox"))
    {
        let [bx, by, bx2, by2] = bbox?;
        let bw = bx2 - bx;
        let bh = by2 - by;
        if bw <= 0.0 || bh <= 0.0 {
            return None;
        }
        ([bw, 0.0, 0.0, bh, 0.0, 0.0], (1.0, 1.0))
    } else {
        (IDENTITY, (tile_w, tile_h))
    };
    let (pat_style, pat_font) = (walk.style_of)(children_node, parent.0, parent.1, parent.2);
    let pat_text = parent.1.child(&pat_style);
    let extents_len = walk.extents.len();
    let frames_len = walk.frames.len();
    let outlines_len = walk.outlines.len();
    let hits_len = walk.hits.len();
    let characters_len = walk.characters.len();
    let saved_owner = walk.use_owner;
    walk.use_owner = None;
    walk.patterns.push(start);
    let mut tile_items = Vec::new();
    let pat_frame = Frame {
        transform: IDENTITY,
        size: child_size,
        depth: frame.depth + 1,
    };
    render_children(
        walk,
        children_node,
        (&pat_style, &pat_text, pat_font),
        pat_frame,
        &mut tile_items,
    );
    walk.patterns.pop();
    walk.use_owner = saved_owner;
    walk.extents.truncate(extents_len);
    walk.frames.truncate(frames_len);
    walk.outlines.truncate(outlines_len);
    walk.hits.truncate(hits_len);
    walk.characters.truncate(characters_len);
    if tile_items.is_empty() {
        return None;
    }
    Some(FillPaint::Pattern(Box::new(ResolvedPattern {
        to_user,
        x: tile_x,
        y: tile_y,
        width: tile_w,
        height: tile_h,
        content_to_tile,
        items: tile_items,
        opacity,
    })))
}

fn resolve_gradient(
    walk: &mut Walk<'_>,
    start: NodeId,
    is_linear: bool,
    opacity: f32,
    bbox: Option<Extent>,
    frame: Frame,
    parent: (&Style, &SharedText, f32),
) -> Option<FillPaint> {
    let document = walk.document;
    // follow href / xlink:href template chain with cycle protection
    let mut chain = vec![start];
    let mut current = start;
    for _ in 0..16 {
        let Some(el) = document.element(current) else {
            break;
        };
        let next = svg_attr(el, "href")
            .or_else(|| svg_attr(el, "xlink:href"))
            .and_then(|href| href.trim().strip_prefix('#'))
            .and_then(|ref_id| document.find_element_by_id(ref_id));
        let Some(next_id) = next else {
            break;
        };
        if chain.contains(&next_id) {
            break;
        }
        let Some(next_el) = document
            .element(next_id)
            .filter(|el| el.namespace == Namespace::Svg)
        else {
            break;
        };
        let next_tag = next_el.name.to_ascii_lowercase();
        if !matches!(next_tag.as_str(), "lineargradient" | "radialgradient") {
            break;
        }
        chain.push(next_id);
        current = next_id;
    }
    let attr_in_chain = |name: &str| -> Option<&str> {
        chain
            .iter()
            .find_map(|&node_id| document.element(node_id).and_then(|el| svg_attr(el, name)))
    };
    let object_bbox = !attr_in_chain("gradientUnits")
        .is_some_and(|u| u.trim().eq_ignore_ascii_case("userSpaceOnUse"));
    let spread = match attr_in_chain("spreadMethod")
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("reflect") => SpreadMethod::Reflect,
        Some("repeat") => SpreadMethod::Repeat,
        _ => SpreadMethod::Pad,
    };
    let grad_transform = attr_in_chain("gradientTransform")
        .and_then(parse_transform)
        .unwrap_or(IDENTITY);

    // stops come from the first gradient in the href chain that declares any <stop> child
    let mut stops = Vec::new();
    for &grad_node in &chain {
        let stop_nodes = document
            .element_children(grad_node)
            .filter(|&child| {
                document.element(child).is_some_and(|el| {
                    el.namespace == Namespace::Svg && el.name.eq_ignore_ascii_case("stop")
                })
            })
            .collect::<Vec<_>>();
        if stop_nodes.is_empty() {
            continue;
        }
        let (grad_style, grad_font) = (walk.style_of)(grad_node, parent.0, parent.1, parent.2);
        let grad_text = parent.1.child(&grad_style);
        let mut prev_offset = 0.0_f32;
        for stop_node in stop_nodes {
            let Some(stop_el) = document.element(stop_node) else {
                continue;
            };
            let offset = svg_attr(stop_el, "offset")
                .and_then(parse_stop_offset)
                .unwrap_or(0.0)
                .max(prev_offset);
            prev_offset = offset;
            let (stop_style, _) = (walk.style_of)(stop_node, &grad_style, &grad_text, grad_font);
            let stop_extras = stop_style.svg.extras();
            let base = match stop_extras.stop_color {
                Paint::None => Color::transparent(),
                Paint::Color(color) => color,
                Paint::CurrentColor => stop_style.color,
                Paint::Server(handle) => server_ref(handle)
                    .and_then(|server| {
                        if server.fallback_current {
                            Some(stop_style.color)
                        } else {
                            server.fallback
                        }
                    })
                    .unwrap_or(Color::BLACK),
            };
            stops.push((offset, base.scale_alpha(stop_extras.stop_opacity)));
        }
        break;
    }
    if stops.is_empty() {
        return None;
    }
    if stops.len() == 1 {
        let solid = stops[0].1.scale_alpha(opacity);
        return (solid.alpha > 0).then_some(FillPaint::Solid(solid));
    }
    let to_user = if object_bbox {
        let [bx, by, bx2, by2] = bbox?;
        let bw = bx2 - bx;
        let bh = by2 - by;
        if bw <= 0.0 && bh <= 0.0 {
            let solid = stops.last()?.1.scale_alpha(opacity);
            return (solid.alpha > 0).then_some(FillPaint::Solid(solid));
        }
        let sx = if bw > 0.0 { bw } else { 1e-4 };
        let sy = if bh > 0.0 { bh } else { 1e-4 };
        multiply([sx, 0.0, 0.0, sy, bx, by], grad_transform)
    } else {
        grad_transform
    };
    let (vw, vh) = frame.size;
    let diag = vw.hypot(vh) / std::f32::consts::SQRT_2;
    let coord = |name: &str, reference: f32, default_bbox: f32, default_user: f32| {
        attr_in_chain(name)
            .and_then(|v| parse_unit_coord(v, object_bbox, reference, parent.2))
            .unwrap_or(if object_bbox {
                default_bbox
            } else {
                default_user
            })
    };
    let kind = if is_linear {
        GradientKind::Linear {
            x1: coord("x1", vw, 0.0, 0.0),
            y1: coord("y1", vh, 0.0, 0.0),
            x2: coord("x2", vw, 1.0, vw),
            y2: coord("y2", vh, 0.0, 0.0),
        }
    } else {
        let cx = coord("cx", vw, 0.5, vw * 0.5);
        let cy = coord("cy", vh, 0.5, vh * 0.5);
        let r = coord("r", diag, 0.5, diag * 0.5).max(0.0);
        let fx = coord("fx", vw, cx, cx);
        let fy = coord("fy", vh, cy, cy);
        let fr = coord("fr", diag, 0.0, 0.0).max(0.0);
        GradientKind::Radial {
            cx,
            cy,
            r,
            fx,
            fy,
            fr,
        }
    };
    Some(FillPaint::Gradient(Box::new(ResolvedGradient {
        kind,
        to_user,
        spread,
        stops,
        opacity,
    })))
}

fn collect_clip_shapes(
    walk: &mut Walk<'_>,
    node: NodeId,
    parent_style: (&Style, &SharedText, f32),
    frame: Frame,
    out: &mut Vec<(Rc<[Segment]>, Affine, bool)>,
) {
    if walk.budget == 0 || frame.depth >= MAX_DEPTH {
        return;
    }
    let document = walk.document;
    for child in document.element_children(node) {
        let Some(element) = walk
            .document
            .element(child)
            .filter(|el| el.namespace == Namespace::Svg)
        else {
            continue;
        };
        let (style, font_size) =
            (walk.style_of)(child, parent_style.0, parent_style.1, parent_style.2);
        if style.display == Display::None || style.visibility != Visibility::Visible {
            continue;
        }
        let local = local_transform(
            walk,
            (child, element),
            (&style, font_size),
            parent_style,
            frame,
        );
        let child_frame = Frame {
            transform: multiply(frame.transform, local),
            depth: frame.depth + 1,
            ..frame
        };
        let tag = element.name.to_ascii_lowercase();
        if tag == "use" {
            note_reference_read();
            if let Some(target) = svg_attr(element, "href")
                .or_else(|| svg_attr(element, "xlink:href"))
                .and_then(|href| href.trim().strip_prefix('#'))
                .and_then(|id| walk.document.find_element_by_id(id))
                && !walk.using.contains(&target)
            {
                let x =
                    length_attribute(element, "x", child_frame.size.0, font_size).unwrap_or(0.0);
                let y =
                    length_attribute(element, "y", child_frame.size.1, font_size).unwrap_or(0.0);
                let use_frame = Frame {
                    transform: multiply(child_frame.transform, translation(x, y)),
                    ..child_frame
                };
                walk.using.push(target);
                if let Some(target_el) = walk
                    .document
                    .element(target)
                    .filter(|el| el.namespace == Namespace::Svg)
                {
                    let use_text = parent_style.1.child(&style);
                    let (t_style, t_font) = (walk.style_of)(target, &style, &use_text, font_size);
                    if t_style.display != Display::None && t_style.visibility == Visibility::Visible
                    {
                        let local = local_transform(
                            walk,
                            (target, target_el),
                            (&t_style, t_font),
                            (&style, &use_text, font_size),
                            use_frame,
                        );
                        let t_frame = Frame {
                            transform: multiply(use_frame.transform, local),
                            depth: use_frame.depth + 1,
                            ..use_frame
                        };
                        let t_tag = target_el.name.to_ascii_lowercase();
                        if t_tag == "g" {
                            let t_text = use_text.child(&t_style);
                            collect_clip_shapes(
                                walk,
                                target,
                                (&t_style, &t_text, t_font),
                                t_frame,
                                out,
                            );
                        } else {
                            let path = if t_tag == "text" {
                                text_path(
                                    walk.document,
                                    target,
                                    target_el,
                                    &t_style,
                                    t_font,
                                    t_frame,
                                )
                                .map(|outline| outline.path)
                                .filter(|path| !path.is_empty())
                            } else {
                                shape_path(target_el, Some(&*t_style), t_frame.size, t_font)
                                    .map(|(p, _)| p)
                            };
                            if let Some(path) = path {
                                out.push((
                                    path,
                                    t_frame.transform,
                                    t_style.svg.extras().clip_rule_even_odd,
                                ));
                            }
                        }
                    }
                }
                walk.using.pop();
            }
            continue;
        }
        let path = if tag == "text" {
            text_path(
                walk.document,
                child,
                element,
                &style,
                font_size,
                child_frame,
            )
            .map(|outline| outline.path)
            .filter(|path| !path.is_empty())
        } else {
            shape_path(element, Some(&*style), child_frame.size, font_size).map(|(p, _)| p)
        };
        if let Some(path) = path {
            out.push((
                path,
                child_frame.transform,
                style.svg.extras().clip_rule_even_odd,
            ));
        }
    }
}

fn build_clip_region(
    walk: &mut Walk<'_>,
    handle: u32,
    frame: Frame,
    local_bbox: Option<Extent>,
    parent_style: (&Style, &SharedText, f32),
) -> Option<ClipRegion> {
    let id = ref_name(handle)?;
    note_reference_read();
    let clip_node = walk.document.find_element_by_id(&id)?;
    if walk.using.contains(&clip_node) {
        return None;
    }
    let clip_el = walk
        .document
        .element(clip_node)
        .filter(|el| el.namespace == Namespace::Svg && el.name.eq_ignore_ascii_case("clippath"))?;
    let (clip_style, clip_font) =
        (walk.style_of)(clip_node, parent_style.0, parent_style.1, parent_style.2);
    let clip_text = parent_style.1.child(&clip_style);
    let object_bbox = svg_attr(clip_el, "clipPathUnits")
        .is_some_and(|u| u.trim().eq_ignore_ascii_case("objectBoundingBox"));
    let base_transform = if object_bbox {
        let Some([bx, by, bx2, by2]) = local_bbox else {
            return Some(ClipRegion {
                shapes: Vec::new(),
                nested: None,
            });
        };
        let (bw, bh) = (bx2 - bx, by2 - by);
        if bw <= 0.0 || bh <= 0.0 {
            return Some(ClipRegion {
                shapes: Vec::new(),
                nested: None,
            });
        }
        multiply(frame.transform, [bw, 0.0, 0.0, bh, bx, by])
    } else {
        frame.transform
    };
    let local = local_transform(
        walk,
        (clip_node, clip_el),
        (&clip_style, clip_font),
        parent_style,
        frame,
    );
    let clip_frame = Frame {
        transform: multiply(base_transform, local),
        size: if object_bbox { (1.0, 1.0) } else { frame.size },
        depth: frame.depth + 1,
    };
    walk.using.push(clip_node);
    let mut shapes = Vec::new();
    collect_clip_shapes(
        walk,
        clip_node,
        (&clip_style, &clip_text, clip_font),
        clip_frame,
        &mut shapes,
    );
    let nested = if clip_style.svg.clip_path_url() != 0 {
        build_clip_region(
            walk,
            clip_style.svg.clip_path_url(),
            frame,
            local_bbox,
            (&clip_style, &clip_text, clip_font),
        )
        .map(Box::new)
    } else {
        None
    };
    walk.using.pop();
    Some(ClipRegion { shapes, nested })
}

fn parse_box_region(
    element: &Element,
    units_attr: &str,
    frame: Frame,
    local_bbox: Option<Extent>,
    font_size: f32,
) -> Option<(Extent, Affine)> {
    let object_bbox = !svg_attr(element, units_attr)
        .is_some_and(|u| u.trim().eq_ignore_ascii_case("userSpaceOnUse"));
    let coord = |name: &str, reference: f32, def_bbox: f32, def_user: f32| {
        svg_attr(element, name)
            .and_then(|v| parse_unit_coord(v, object_bbox, reference, font_size))
            .unwrap_or(if object_bbox { def_bbox } else { def_user })
    };
    if object_bbox {
        let [bx, by, bx2, by2] = local_bbox?;
        let (bw, bh) = (bx2 - bx, by2 - by);
        let x = coord("x", 1.0, -0.1, -0.1);
        let y = coord("y", 1.0, -0.1, -0.1);
        let w = coord("width", 1.0, 1.2, 1.2);
        let h = coord("height", 1.0, 1.2, 1.2);
        // keep degenerate zero-size axes unclipped so stroked axis-aligned lines remain visible
        let (x0, x1) = if bw > 0.0 {
            (bx + x * bw, bx + (x + w) * bw)
        } else {
            (f32::NEG_INFINITY, f32::INFINITY)
        };
        let (y0, y1) = if bh > 0.0 {
            (by + y * bh, by + (y + h) * bh)
        } else {
            (f32::NEG_INFINITY, f32::INFINITY)
        };
        Some(([x0, y0, x1, y1], frame.transform))
    } else {
        let (vw, vh) = frame.size;
        let x = coord("x", vw, -0.1, -0.1 * vw);
        let y = coord("y", vh, -0.1, -0.1 * vh);
        let w = coord("width", vw, 1.2, 1.2 * vw);
        let h = coord("height", vh, 1.2, 1.2 * vh);
        Some(([x, y, x + w, y + h], frame.transform))
    }
}

type MaskParts = (bool, Option<(Extent, Affine)>, Vec<Item>);

fn build_mask_parts(
    walk: &mut Walk<'_>,
    handle: u32,
    frame: Frame,
    local_bbox: Option<Extent>,
    parent_style: (&Style, &SharedText, f32),
) -> Option<MaskParts> {
    let id = ref_name(handle)?;
    note_reference_read();
    let mask_node = walk.document.find_element_by_id(&id)?;
    if walk.using.contains(&mask_node) {
        return None;
    }
    let mask_el = walk
        .document
        .element(mask_node)
        .filter(|el| el.namespace == Namespace::Svg && el.name.eq_ignore_ascii_case("mask"))?;
    let (mask_style, mask_font) =
        (walk.style_of)(mask_node, parent_style.0, parent_style.1, parent_style.2);
    let mask_text = parent_style.1.child(&mask_style);
    let region = parse_box_region(mask_el, "maskUnits", frame, local_bbox, mask_font);
    let content_bbox = svg_attr(mask_el, "maskContentUnits")
        .is_some_and(|u| u.trim().eq_ignore_ascii_case("objectBoundingBox"));
    let content_transform = if content_bbox {
        let [bx, by, bx2, by2] = local_bbox?;
        multiply(frame.transform, [bx2 - bx, 0.0, 0.0, by2 - by, bx, by])
    } else {
        frame.transform
    };
    let mask_frame = Frame {
        transform: content_transform,
        size: if content_bbox { (1.0, 1.0) } else { frame.size },
        depth: frame.depth + 1,
    };
    walk.using.push(mask_node);
    let hits_len = walk.hits.len();
    let mut mask_items = Vec::new();
    render_children(
        walk,
        mask_node,
        (&mask_style, &mask_text, mask_font),
        mask_frame,
        &mut mask_items,
    );
    walk.using.pop();
    walk.hits.truncate(hits_len);
    Some((mask_style.svg.extras().mask_type_alpha, region, mask_items))
}

fn build_mask(
    walk: &mut Walk<'_>,
    handle: u32,
    frame: Frame,
    local_bbox: Option<Extent>,
    parent_style: (&Style, &SharedText, f32),
    children: Vec<Item>,
) -> Option<Item> {
    let (alpha_mode, region, mask) =
        build_mask_parts(walk, handle, frame, local_bbox, parent_style)?;
    Some(Item::Mask {
        alpha_mode,
        region,
        mask,
        children,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn build_css_mask(
    walk: &mut Walk<'_>,
    frame: Frame,
    local_bbox: Option<Extent>,
    parent_style: (&Style, &SharedText, f32),
    children: Vec<Item>,
) -> Option<Item> {
    let css_layers = parent_style.0.mask_layers();
    if css_layers.is_empty() {
        return None;
    }
    let stroke_pad = if parent_style.0.svg.stroke != Paint::None {
        parent_style
            .0
            .svg
            .stroke_width
            .resolve(frame.size.0, parent_style.2)
            .unwrap_or(1.0)
            .max(0.0)
            * 0.5
    } else {
        0.0
    };
    let stroke_bbox = local_bbox.map(|[x0, y0, x1, y1]| {
        [
            x0 - stroke_pad,
            y0 - stroke_pad,
            x1 + stroke_pad,
            y1 + stroke_pad,
        ]
    });
    let mut layers = Vec::with_capacity(css_layers.len());
    for layer in css_layers {
        let mode = layer.mode;
        let composite = layer.composite;
        let clip = layer.clip;
        let origin = layer.origin;
        let source = match &layer.image {
            crate::css::LayerImage::None | crate::css::LayerImage::SvgMaskScene(_) => {
                SvgMaskSource::Empty
            }
            crate::css::LayerImage::SvgMask(handle) => {
                if let Some((alpha_mode, region, items)) =
                    build_mask_parts(walk, *handle, frame, local_bbox, parent_style)
                {
                    SvgMaskSource::Svg {
                        alpha_mode,
                        region,
                        items,
                    }
                } else {
                    SvgMaskSource::Empty
                }
            }
            crate::css::LayerImage::Gradient(_) => SvgMaskSource::Css(layer),
            crate::css::LayerImage::Url(src) => {
                if let Some(url) = crate::image::image_source_url(*src)
                    && let Some((mime, bytes)) = crate::image::decode_data_url(&url)
                    && let Ok(img) = crate::image::decode_image(&bytes, &mime)
                {
                    SvgMaskSource::DataImage(std::sync::Arc::new(img), layer)
                } else {
                    SvgMaskSource::Empty
                }
            }
        };
        layers.push(SvgMaskLayer {
            source,
            mode,
            composite,
            clip,
            origin,
        });
    }
    Some(Item::CssMask(Box::new(CssMaskItem {
        layers,
        fill_bbox: local_bbox,
        stroke_bbox,
        view_box: frame.size,
        user_to_scene: frame.transform,
        font_size: parent_style.2,
        children,
    })))
}

// builds an svg <mask id="..."> scene referenced from an html box via url(#id)
#[cfg_attr(debug_assertions, inline(never))]
pub(crate) fn build_html_mask(
    document: &Document,
    handle: u32,
    box_size: (f32, f32),
    parent_style: (&Style, &SharedText, f32),
    style_of: StyleOfRc<'_>,
    pictures: Pictures<'_>,
) -> Option<MaskScene> {
    let id = ref_name(handle)?;
    note_reference_read();
    let mask_node = document.find_element_by_id(&id)?;
    let mask_el = document
        .element(mask_node)
        .filter(|el| el.namespace == Namespace::Svg && el.name.eq_ignore_ascii_case("mask"))?;
    let (mask_style, mask_font) =
        style_of(mask_node, parent_style.0, parent_style.1, parent_style.2);
    let mask_text = parent_style.1.child(&mask_style);
    let mask_units_bbox = !svg_attr(mask_el, "maskUnits")
        .is_some_and(|u| u.trim().eq_ignore_ascii_case("userSpaceOnUse"));
    let content_units_bbox = svg_attr(mask_el, "maskContentUnits")
        .is_some_and(|u| u.trim().eq_ignore_ascii_case("objectBoundingBox"));
    let coord = |name: &str, reference: f32, def_bbox: f32, def_user: f32| {
        svg_attr(mask_el, name)
            .and_then(|v| parse_unit_coord(v, mask_units_bbox, reference, mask_font))
            .unwrap_or(if mask_units_bbox { def_bbox } else { def_user })
    };
    let region = if mask_units_bbox {
        [
            coord("x", 1.0, -0.1, -0.1),
            coord("y", 1.0, -0.1, -0.1),
            coord("width", 1.0, 1.2, 1.2),
            coord("height", 1.0, 1.2, 1.2),
        ]
    } else {
        let (vw, vh) = box_size;
        [
            coord("x", vw, -0.1, -0.1 * vw),
            coord("y", vh, -0.1, -0.1 * vh),
            coord("width", vw, 1.2, 1.2 * vw),
            coord("height", vh, 1.2, 1.2 * vh),
        ]
    };
    let mut walk = Walk {
        document,
        style_of,
        foreign_layout: None,
        pictures,
        reuse: None,
        budget: MAX_SCENE_ELEMENTS,
        using: vec![mask_node],
        patterns: Vec::new(),
        markers: Vec::new(),
        extents: Vec::new(),
        frames: Vec::new(),
        outlines: Vec::new(),
        characters: Vec::new(),
        foreign_objects: Vec::new(),
        hits: Vec::new(),
        use_owner: None,
        measuring: None,
        boxes: Default::default(),
    };
    let mask_frame = Frame {
        transform: IDENTITY,
        size: if content_units_bbox {
            (1.0, 1.0)
        } else {
            box_size
        },
        depth: 1,
    };
    let mut items = Vec::new();
    render_children(
        &mut walk,
        mask_node,
        (&mask_style, &mask_text, mask_font),
        mask_frame,
        &mut items,
    );
    Some(MaskScene {
        alpha_mode: mask_style.svg.extras().mask_type_alpha,
        mask_units_bbox,
        content_units_bbox,
        region,
        items,
    })
}

// rasterizes a built html svg <mask> scene into straight rgba device pixels over [left, top, w, h]
#[cfg_attr(debug_assertions, inline(never))]
pub(crate) fn rasterize_mask_scene(
    scene: &MaskScene,
    origin_rect: crate::layout::Rect,
    bounds: (u32, u32, u32, u32),
    scale: f32,
) -> Image {
    let (left, top, width, height) = bounds;
    let mut out = Image::new(width, height);
    if width == 0 || height == 0 {
        return out;
    }
    let content_xform = if scene.content_units_bbox {
        [
            origin_rect.width * scale,
            0.0,
            0.0,
            origin_rect.height * scale,
            origin_rect.x * scale - left as f32,
            origin_rect.y * scale - top as f32,
        ]
    } else {
        [
            scale,
            0.0,
            0.0,
            scale,
            origin_rect.x * scale - left as f32,
            origin_rect.y * scale - top as f32,
        ]
    };
    paint_items(&scene.items, &mut out, content_xform, 1.0, 0);
    // clip to maskUnits region (default -10%..110% of the reference box)
    let [rx, ry, rw, rh] = scene.region;
    let (reg_x0, reg_y0, reg_x1, reg_y1) = if scene.mask_units_bbox {
        (
            origin_rect.x + rx * origin_rect.width,
            origin_rect.y + ry * origin_rect.height,
            origin_rect.x + (rx + rw) * origin_rect.width,
            origin_rect.y + (ry + rh) * origin_rect.height,
        )
    } else {
        (
            origin_rect.x + rx,
            origin_rect.y + ry,
            origin_rect.x + rx + rw,
            origin_rect.y + ry + rh,
        )
    };
    let dev_x0 = reg_x0 * scale - left as f32;
    let dev_y0 = reg_y0 * scale - top as f32;
    let dev_x1 = reg_x1 * scale - left as f32;
    let dev_y1 = reg_y1 * scale - top as f32;
    let w = width as usize;
    for row in 0..height as usize {
        let py = row as f32 + 0.5;
        let row_out = py < dev_y0 || py > dev_y1;
        let start = row * w;
        if row_out {
            out.pixels[start..start + w].fill(Color::transparent());
            continue;
        }
        for col in 0..w {
            let px = col as f32 + 0.5;
            if px < dev_x0 || px > dev_x1 {
                out.pixels[start + col] = Color::transparent();
            }
        }
    }
    out
}

pub(crate) fn combine_mask_alpha(
    acc: &mut [f32],
    src: &[f32],
    first: bool,
    composite: crate::css::MaskComposite,
) {
    if first {
        acc.copy_from_slice(src);
        return;
    }
    match composite {
        crate::css::MaskComposite::Add => {
            for (d, &s) in acc.iter_mut().zip(src) {
                *d = (s + *d * (1.0 - s)).clamp(0.0, 1.0);
            }
        }
        crate::css::MaskComposite::Subtract => {
            for (d, &s) in acc.iter_mut().zip(src) {
                *d = (s * (1.0 - *d)).clamp(0.0, 1.0);
            }
        }
        crate::css::MaskComposite::Intersect => {
            for (d, &s) in acc.iter_mut().zip(src) {
                *d = (s * *d).clamp(0.0, 1.0);
            }
        }
        crate::css::MaskComposite::Exclude => {
            for (d, &s) in acc.iter_mut().zip(src) {
                *d = (s * (1.0 - *d) + *d * (1.0 - s)).clamp(0.0, 1.0);
            }
        }
    }
}

fn parse_filter_color(element: &Element, style: &Style) -> Color {
    let extras = style.svg.extras();
    let style_flood = match extras.flood_color {
        Paint::Color(c) => Some(c),
        Paint::CurrentColor => Some(style.color),
        Paint::None => Some(Color::transparent()),
        Paint::Server(_) => None,
    };
    let base = svg_attr(element, "flood-color")
        .and_then(|v| {
            let trimmed = v.trim();
            if trimmed.eq_ignore_ascii_case("currentcolor") {
                Some(style.color)
            } else {
                crate::css::parse_color_with_current(trimmed, style.color)
            }
        })
        .or(style_flood)
        .unwrap_or(Color::BLACK);
    let opacity = svg_attr(element, "flood-opacity")
        .and_then(|v| {
            let trimmed = v.trim();
            match trimmed.strip_suffix('%') {
                Some(p) => parse_number(p).map(|n| n / 100.0),
                None => parse_number(trimmed),
            }
        })
        .unwrap_or(extras.flood_opacity)
        .clamp(0.0, 1.0);
    base.scale_alpha(opacity)
}

fn svg_saturate_matrix(s: f32) -> [f32; 20] {
    [
        0.213 + 0.787 * s,
        0.715 - 0.715 * s,
        0.072 - 0.072 * s,
        0.0,
        0.0,
        0.213 - 0.213 * s,
        0.715 + 0.285 * s,
        0.072 - 0.072 * s,
        0.0,
        0.0,
        0.213 - 0.213 * s,
        0.715 - 0.715 * s,
        0.072 + 0.928 * s,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        1.0,
        0.0,
    ]
}

fn svg_hue_rotate_matrix(degrees: f32) -> [f32; 20] {
    let (sin, cos) = crate::transform::turn(degrees.to_radians());
    [
        0.213 + cos * 0.787 - sin * 0.213,
        0.715 - cos * 0.715 - sin * 0.715,
        0.072 - cos * 0.072 + sin * 0.928,
        0.0,
        0.0,
        0.213 - cos * 0.213 + sin * 0.143,
        0.715 + cos * 0.285 + sin * 0.140,
        0.072 - cos * 0.072 - sin * 0.283,
        0.0,
        0.0,
        0.213 - cos * 0.213 - sin * 0.787,
        0.715 - cos * 0.715 + sin * 0.715,
        0.072 + cos * 0.928 + sin * 0.072,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        1.0,
        0.0,
    ]
}

type BuiltFilter = (Vec<FilterPrimitive>, Option<(Extent, Affine)>);

fn parse_primitive_subregion(
    element: &Element,
    primitive_bbox: bool,
    frame: Frame,
    local_bbox: Option<Extent>,
    font_size: f32,
) -> Option<(Extent, Affine)> {
    if svg_attr(element, "x").is_none()
        && svg_attr(element, "y").is_none()
        && svg_attr(element, "width").is_none()
        && svg_attr(element, "height").is_none()
    {
        return None;
    }
    if primitive_bbox {
        let bbox = local_bbox?;
        let bw = (bbox[2] - bbox[0]).max(0.0);
        let bh = (bbox[3] - bbox[1]).max(0.0);
        let x = svg_attr(element, "x")
            .and_then(|v| parse_unit_coord(v, true, 1.0, font_size))
            .unwrap_or(0.0);
        let y = svg_attr(element, "y")
            .and_then(|v| parse_unit_coord(v, true, 1.0, font_size))
            .unwrap_or(0.0);
        let w = svg_attr(element, "width")
            .and_then(|v| parse_unit_coord(v, true, 1.0, font_size))
            .unwrap_or(1.0)
            .max(0.0);
        let h = svg_attr(element, "height")
            .and_then(|v| parse_unit_coord(v, true, 1.0, font_size))
            .unwrap_or(1.0)
            .max(0.0);
        Some((
            [
                bbox[0] + x * bw,
                bbox[1] + y * bh,
                bbox[0] + (x + w) * bw,
                bbox[1] + (y + h) * bh,
            ],
            frame.transform,
        ))
    } else {
        let x = svg_attr(element, "x")
            .and_then(|v| parse_unit_coord(v, false, frame.size.0, font_size))
            .unwrap_or(f32::NEG_INFINITY);
        let y = svg_attr(element, "y")
            .and_then(|v| parse_unit_coord(v, false, frame.size.1, font_size))
            .unwrap_or(f32::NEG_INFINITY);
        let x1 = svg_attr(element, "width")
            .and_then(|v| parse_unit_coord(v, false, frame.size.0, font_size))
            .map(|w| {
                if x.is_finite() {
                    x + w.max(0.0)
                } else {
                    f32::INFINITY
                }
            })
            .unwrap_or(f32::INFINITY);
        let y1 = svg_attr(element, "height")
            .and_then(|v| parse_unit_coord(v, false, frame.size.1, font_size))
            .map(|h| {
                if y.is_finite() {
                    y + h.max(0.0)
                } else {
                    f32::INFINITY
                }
            })
            .unwrap_or(f32::INFINITY);
        Some(([x, y, x1, y1], frame.transform))
    }
}

fn build_filter(
    walk: &mut Walk<'_>,
    handle: u32,
    frame: Frame,
    local_bbox: Option<Extent>,
    parent_style: (&Style, &SharedText, f32),
) -> Option<BuiltFilter> {
    let id = ref_name(handle)?;
    note_reference_read();
    let filter_node = walk.document.find_element_by_id(&id)?;
    if walk.using.contains(&filter_node) {
        return None;
    }
    let filter_el = walk
        .document
        .element(filter_node)
        .filter(|el| el.namespace == Namespace::Svg && el.name.eq_ignore_ascii_case("filter"))?;
    let (filter_style, filter_font) =
        (walk.style_of)(filter_node, parent_style.0, parent_style.1, parent_style.2);
    let filter_text = parent_style.1.child(&filter_style);
    let filter_cif = svg_attr(filter_el, "color-interpolation-filters")
        .and_then(ColorInterpolation::parse_attr)
        .unwrap_or_else(|| {
            ColorInterpolation::from_code(filter_style.svg.extras().color_interpolation_filters)
        });
    let primitive_bbox = svg_attr(filter_el, "primitiveUnits")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("objectboundingbox"));
    let region = parse_box_region(filter_el, "filterUnits", frame, local_bbox, filter_font);
    let mut primitives = Vec::new();
    for child in walk.document.element_children(filter_node) {
        if primitives.len() == MAX_FILTER_PRIMITIVES {
            break;
        }
        let Some(el) = walk
            .document
            .element(child)
            .filter(|el| el.namespace == Namespace::Svg)
        else {
            continue;
        };
        let (prim_style, prim_font) =
            (walk.style_of)(child, &filter_style, &filter_text, filter_font);
        let prim_cif = svg_attr(el, "color-interpolation-filters")
            .and_then(ColorInterpolation::parse_attr)
            .unwrap_or_else(|| {
                let code = prim_style.svg.extras().color_interpolation_filters;
                if code != 0 {
                    ColorInterpolation::from_code(code)
                } else {
                    filter_cif
                }
            });
        let subregion = parse_primitive_subregion(el, primitive_bbox, frame, local_bbox, prim_font);
        let input = svg_attr(el, "in").map(|s| s.trim().to_string());
        let result = svg_attr(el, "result").map(|s| s.trim().to_string());
        let tag = el.name.to_ascii_lowercase();
        let op = match tag.as_str() {
            "fegaussianblur" => {
                let nums = svg_attr(el, "stdDeviation")
                    .and_then(parse_numbers)
                    .unwrap_or_default();
                let (sx, sy) = match nums.as_slice() {
                    &[s] => (s.max(0.0), s.max(0.0)),
                    &[sx, sy, ..] => (sx.max(0.0), sy.max(0.0)),
                    [] => (0.0, 0.0),
                };
                let edge_mode = match svg_attr(el, "edgeMode")
                    .map(|s| s.trim().to_ascii_lowercase())
                    .as_deref()
                {
                    Some("duplicate") => crate::filter::EdgeMode::Duplicate,
                    Some("wrap") => crate::filter::EdgeMode::Wrap,
                    _ => crate::filter::EdgeMode::None,
                };
                FilterOp::GaussianBlur {
                    sigma_x: sx,
                    sigma_y: sy,
                    edge_mode,
                }
            }
            "fedropshadow" => {
                let dx = svg_attr(el, "dx").and_then(parse_number).unwrap_or(2.0);
                let dy = svg_attr(el, "dy").and_then(parse_number).unwrap_or(2.0);
                let nums = svg_attr(el, "stdDeviation")
                    .and_then(parse_numbers)
                    .unwrap_or_default();
                let (sigma_x, sigma_y) = match nums.as_slice() {
                    &[s] => (s.max(0.0), s.max(0.0)),
                    &[sx, sy, ..] => (sx.max(0.0), sy.max(0.0)),
                    [] => (2.0, 2.0),
                };
                let color = parse_filter_color(el, &prim_style);
                FilterOp::DropShadow {
                    dx,
                    dy,
                    sigma_x,
                    sigma_y,
                    color,
                }
            }
            "feoffset" => FilterOp::Offset {
                dx: svg_attr(el, "dx").and_then(parse_number).unwrap_or(0.0),
                dy: svg_attr(el, "dy").and_then(parse_number).unwrap_or(0.0),
            },
            "feflood" => FilterOp::Flood {
                color: parse_filter_color(el, &prim_style),
            },
            "fecolormatrix" => {
                let kind = svg_attr(el, "type")
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_else(|| "matrix".to_string());
                let nums = svg_attr(el, "values")
                    .and_then(parse_numbers)
                    .unwrap_or_default();
                let matrix = match kind.as_str() {
                    "saturate" => svg_saturate_matrix(nums.first().copied().unwrap_or(1.0)),
                    "huerotate" => svg_hue_rotate_matrix(nums.first().copied().unwrap_or(0.0)),
                    "luminancetoalpha" => [
                        0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
                        0.2126, 0.7152, 0.0722, 0.0, 0.0,
                    ],
                    _ if nums.len() == 20 => nums.try_into().unwrap_or([0.0; 20]),
                    _ => [
                        1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0,
                        0.0, 0.0, 0.0, 1.0, 0.0,
                    ],
                };
                FilterOp::ColorMatrix(matrix)
            }
            "fecomposite" => {
                let in2 = svg_attr(el, "in2").map(|s| s.trim().to_string());
                let op = match svg_attr(el, "operator")
                    .map(|s| s.trim().to_ascii_lowercase())
                    .as_deref()
                {
                    Some("in") => CompositeOp::In,
                    Some("out") => CompositeOp::Out,
                    Some("atop") => CompositeOp::Atop,
                    Some("xor") => CompositeOp::Xor,
                    Some("arithmetic") => CompositeOp::Arithmetic,
                    _ => CompositeOp::Over,
                };
                let k = [
                    svg_attr(el, "k1").and_then(parse_number).unwrap_or(0.0),
                    svg_attr(el, "k2").and_then(parse_number).unwrap_or(0.0),
                    svg_attr(el, "k3").and_then(parse_number).unwrap_or(0.0),
                    svg_attr(el, "k4").and_then(parse_number).unwrap_or(0.0),
                ];
                FilterOp::Composite { in2, op, k }
            }
            "feblend" => {
                let in2 = svg_attr(el, "in2").map(|s| s.trim().to_string());
                let mode = match svg_attr(el, "mode")
                    .map(|s| s.trim().to_ascii_lowercase())
                    .as_deref()
                {
                    Some("multiply") => BlendMode::Multiply,
                    Some("screen") => BlendMode::Screen,
                    Some("darken") => BlendMode::Darken,
                    Some("lighten") => BlendMode::Lighten,
                    Some("overlay") => BlendMode::Overlay,
                    Some("color-dodge") => BlendMode::ColorDodge,
                    Some("color-burn") => BlendMode::ColorBurn,
                    Some("hard-light") => BlendMode::HardLight,
                    Some("soft-light") => BlendMode::SoftLight,
                    Some("difference") => BlendMode::Difference,
                    Some("exclusion") => BlendMode::Exclusion,
                    _ => BlendMode::Normal,
                };
                FilterOp::Blend { in2, mode }
            }
            "femerge" => {
                let nodes = walk
                    .document
                    .element_children(child)
                    .filter_map(|node_id| {
                        let node_el = walk.document.element(node_id)?;
                        (node_el.namespace == Namespace::Svg
                            && node_el.name.eq_ignore_ascii_case("femergenode"))
                        .then(|| svg_attr(node_el, "in").map(|s| s.trim().to_string()))
                    })
                    .collect::<Vec<_>>();
                FilterOp::Merge(nodes)
            }
            _ => continue,
        };
        primitives.push(FilterPrimitive {
            input,
            result,
            color_interpolation: prim_cif,
            subregion,
            op,
        });
    }
    (!primitives.is_empty()).then_some((primitives, region))
}

impl Scene {
    pub(crate) fn label_count(&self) -> usize {
        self.items
            .iter()
            .rev()
            .take_while(|item| matches!(item, Item::Shape(shape) if shape.label.is_some()))
            .count()
    }

    pub(crate) fn labels(&self, count: usize) -> impl Iterator<Item = &Label> {
        self.items[self.items.len() - count..]
            .iter()
            .filter_map(|item| match item {
                Item::Shape(shape) => shape.label.as_deref(),
                _ => None,
            })
    }

    pub(crate) fn has_graphics(&self, labels: usize) -> bool {
        labels < self.items.len()
    }
    pub(crate) fn rasterize_below_labels(
        &self,
        image: &mut Image,
        transform: Affine,
        labels: usize,
    ) {
        paint_items(
            &self.items[..self.items.len() - labels],
            image,
            transform,
            1.0,
            0,
        );
    }
}

// whether both rasterize alike, whichever elements they were built from
pub(crate) fn draws_same(one: &Scene, other: &Scene) -> bool {
    one.items == other.items
}

// paints the scene into the image, with `transform` mapping the scene's border box space to
// image pixels
pub(crate) fn rasterize(scene: &Scene, image: &mut Image, transform: Affine) {
    scene.rasterize_below_labels(image, transform, 0);
}

fn paint_items(items: &[Item], image: &mut Image, transform: Affine, fade: f32, layers: usize) {
    for item in items {
        match item {
            Item::Shape(shape) => paint_shape(shape, image, transform, fade, layers),
            Item::Group(opacity, children) if layers >= MAX_LAYERS => {
                paint_items(children, image, transform, fade * opacity, layers);
            }
            Item::Group(opacity, children) => {
                let mut layer = Image::new(image.width, image.height);
                paint_items(children, &mut layer, transform, 1.0, layers + 1);
                for (index, color) in layer.pixels.iter().enumerate() {
                    if color.alpha > 0 {
                        let x = (index % image.width as usize) as i32;
                        let y = (index / image.width as usize) as i32;
                        image.blend_pixel(x, y, color.scale_alpha(fade * opacity));
                    }
                }
            }
            Item::Clip { children, .. } if layers >= MAX_LAYERS => {
                paint_items(children, image, transform, fade, layers);
            }
            Item::Clip { region, children } => {
                let size = (image.width, image.height);
                let Some(mask) = rasterize_clip_region(region, transform, size) else {
                    continue;
                };
                let mut layer = Image::new(image.width, image.height);
                paint_items(children, &mut layer, transform, 1.0, layers + 1);
                for (index, color) in layer.pixels.iter().enumerate() {
                    let cov = mask[index];
                    if color.alpha > 0 && cov > 0 {
                        let x = (index % image.width as usize) as i32;
                        let y = (index / image.width as usize) as i32;
                        let alpha = fade * (f32::from(cov) / 255.0);
                        image.blend_pixel(x, y, color.scale_alpha(alpha));
                    }
                }
            }
            Item::Mask { children, .. } if layers >= MAX_LAYERS => {
                paint_items(children, image, transform, fade, layers);
            }
            Item::Mask {
                alpha_mode,
                region,
                mask,
                children,
            } => {
                let mut layer = Image::new(image.width, image.height);
                paint_items(children, &mut layer, transform, 1.0, layers + 1);
                let mut mask_image = Image::new(image.width, image.height);
                paint_items(mask, &mut mask_image, transform, 1.0, layers + 1);
                let region_inv = region.and_then(|(ext, xform)| {
                    invert(multiply(transform, xform)).map(|inv| (ext, inv))
                });
                let width = image.width as usize;
                for (index, color) in layer.pixels.iter().enumerate() {
                    if color.alpha == 0 {
                        continue;
                    }
                    let x = (index % width) as i32;
                    let y = (index / width) as i32;
                    if let Some((ext, inv)) = region_inv {
                        let p = map(inv, (x as f32 + 0.5, y as f32 + 0.5));
                        if p.0 < ext[0] || p.0 > ext[2] || p.1 < ext[1] || p.1 > ext[3] {
                            continue;
                        }
                    }
                    let m = mask_image.pixels[index];
                    if m.alpha == 0 {
                        continue;
                    }
                    let ma = f32::from(m.alpha) / 255.0;
                    let factor = if *alpha_mode {
                        ma
                    } else {
                        let lum = (0.2126 * f32::from(m.red)
                            + 0.7152 * f32::from(m.green)
                            + 0.0722 * f32::from(m.blue))
                            / 255.0;
                        (lum * ma).clamp(0.0, 1.0)
                    };
                    if factor > 0.0 {
                        image.blend_pixel(x, y, color.scale_alpha(fade * factor));
                    }
                }
            }
            Item::CssMask(cm) if layers >= MAX_LAYERS => {
                paint_items(&cm.children, image, transform, fade, layers);
            }
            Item::CssMask(cm) => {
                paint_css_mask(cm, image, transform, fade, layers);
            }
            Item::Filter { children, .. } if layers >= MAX_LAYERS => {
                paint_items(children, image, transform, fade, layers);
            }
            Item::Filter {
                primitives,
                region,
                user_to_scene,
                children,
            } => {
                let mut layer = Image::new(image.width, image.height);
                paint_items(children, &mut layer, transform, 1.0, layers + 1);
                let full = multiply(transform, *user_to_scene);
                let scale_x = full[0].hypot(full[1]).max(1e-3);
                let scale_y = full[2].hypot(full[3]).max(1e-3);
                let filtered = run_svg_filter(
                    primitives,
                    &layer,
                    (scale_x, scale_y),
                    transform,
                    region.and_then(|(ext, xform)| {
                        invert(multiply(transform, xform)).map(|inv| (ext, inv))
                    }),
                );
                blend_premul_onto_image(&filtered, image, fade);
            }
            Item::ForeignObject(fo) => {
                paint_foreign_object(fo, image, transform, fade);
            }
            Item::Picture(picture) => paint_picture(picture, image, transform, fade),
        }
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn paint_css_mask(
    cm: &CssMaskItem,
    image: &mut Image,
    transform: Affine,
    fade: f32,
    layers: usize,
) {
    let pixel_count = image.width as usize * image.height as usize;
    if pixel_count == 0 || fade <= 0.0 {
        return;
    }
    let mut content = Image::new(image.width, image.height);
    paint_items(&cm.children, &mut content, transform, 1.0, layers + 1);
    let mut acc = vec![0.0_f32; pixel_count];
    let full = multiply(transform, cm.user_to_scene);
    let width = image.width as usize;
    let svg_box = |kind: crate::css::MaskBox| -> Option<Extent> {
        match kind {
            crate::css::MaskBox::FillBox
            | crate::css::MaskBox::ContentBox
            | crate::css::MaskBox::PaddingBox => cm.fill_bbox,
            crate::css::MaskBox::StrokeBox | crate::css::MaskBox::BorderBox => {
                cm.stroke_bbox.or(cm.fill_bbox)
            }
            crate::css::MaskBox::ViewBox => Some([0.0, 0.0, cm.view_box.0, cm.view_box.1]),
            crate::css::MaskBox::NoClip => None,
        }
    };
    for (rev_idx, layer) in cm.layers.iter().rev().enumerate() {
        let src = match &layer.source {
            SvgMaskSource::Empty => vec![0.0_f32; pixel_count],
            SvgMaskSource::Svg {
                alpha_mode,
                region,
                items,
            } => {
                let mut mask_img = Image::new(image.width, image.height);
                paint_items(items, &mut mask_img, transform, 1.0, layers + 1);
                let use_alpha = match layer.mode {
                    crate::css::MaskMode::Alpha => true,
                    crate::css::MaskMode::Luminance => false,
                    crate::css::MaskMode::MatchSource => *alpha_mode,
                };
                let region_inv = region.and_then(|(ext, xform)| {
                    invert(multiply(transform, xform)).map(|inv| (ext, inv))
                });
                let mut cov = vec![0.0_f32; pixel_count];
                for (index, m) in mask_img.pixels.iter().enumerate() {
                    if m.alpha == 0 {
                        continue;
                    }
                    if let Some((ext, inv)) = region_inv {
                        let x = (index % width) as f32 + 0.5;
                        let y = (index / width) as f32 + 0.5;
                        let p = map(inv, (x, y));
                        if p.0 < ext[0] || p.0 > ext[2] || p.1 < ext[1] || p.1 > ext[3] {
                            continue;
                        }
                    }
                    let ma = f32::from(m.alpha) / 255.0;
                    cov[index] = if use_alpha {
                        ma
                    } else {
                        let lum = (0.2126 * f32::from(m.red)
                            + 0.7152 * f32::from(m.green)
                            + 0.0722 * f32::from(m.blue))
                            / 255.0;
                        (lum * ma).clamp(0.0, 1.0)
                    };
                }
                cov
            }
            SvgMaskSource::Css(bg_layer) => {
                let origin =
                    svg_box(layer.origin).unwrap_or([0.0, 0.0, cm.view_box.0, cm.view_box.1]);
                let clip = if layer.clip == crate::css::MaskBox::NoClip {
                    None
                } else {
                    svg_box(layer.clip)
                };
                crate::paint::rasterize_css_mask_layer_for_svg(
                    bg_layer,
                    None,
                    origin,
                    clip,
                    full,
                    (image.width, image.height),
                    cm.font_size,
                )
            }
            SvgMaskSource::DataImage(img, bg_layer) => {
                let origin =
                    svg_box(layer.origin).unwrap_or([0.0, 0.0, cm.view_box.0, cm.view_box.1]);
                let clip = if layer.clip == crate::css::MaskBox::NoClip {
                    None
                } else {
                    svg_box(layer.clip)
                };
                crate::paint::rasterize_css_mask_layer_for_svg(
                    bg_layer,
                    Some(img.as_ref()),
                    origin,
                    clip,
                    full,
                    (image.width, image.height),
                    cm.font_size,
                )
            }
        };
        combine_mask_alpha(&mut acc, &src, rev_idx == 0, layer.composite);
    }
    for (index, color) in content.pixels.iter().enumerate() {
        if color.alpha == 0 {
            continue;
        }
        let factor = acc[index];
        if factor > 0.0 {
            let x = (index % width) as i32;
            let y = (index / width) as i32;
            image.blend_pixel(x, y, color.scale_alpha(fade * factor));
        }
    }
}

fn has_visible_descendant(layout: &crate::layout::LayoutBox) -> bool {
    layout.visible
        || layout
            .children
            .iter()
            .any(|child| has_visible_descendant(child))
}

#[cfg_attr(debug_assertions, inline(never))]
fn paint_picture(item: &PictureItem, image: &mut Image, transform: Affine, fade: f32) {
    use crate::paint::Tap;
    let full = multiply(transform, item.transform);
    let shown = multiply(full, item.fitted);
    let Some(coverage) = path_coverage(
        &item.covered,
        full,
        None,
        false,
        (image.width, image.height),
    ) else {
        return;
    };
    let (left, top) = (coverage.left, coverage.top);
    let mut blend = |sample: &dyn Fn(i32, i32) -> Color| {
        for (y, row) in (top..).zip(coverage.values.chunks_exact(coverage.width)) {
            for (x, &covered) in (left..).zip(row) {
                if covered > 0 {
                    let share = fade * f32::from(covered) / 255.0;
                    image.blend_pixel(x, y, sample(x, y).scale_alpha(share));
                }
            }
        }
    };
    let picture = &item.picture.0;
    if let Some(vector) = &picture.vector {
        let Some(scene) = crate::paint::vector_scene(vector, item.size) else {
            return;
        };
        let rows = coverage.values.len() / coverage.width;
        let mut layer = Image::new(coverage.width as u32, rows as u32);
        let corner = translation(-left as f32, -top as f32);
        rasterize(&scene, &mut layer, multiply(corner, shown));
        blend(&|x, y| layer.pixel((x - left) as u32, (y - top) as u32));
        return;
    }
    let Some(back) = invert(shown) else {
        return;
    };
    let texels = (
        picture.width as f32 / item.size.0,
        picture.height as f32 / item.size.1,
    );
    // how many texels one device pixel spans each way, which past two asks for a smaller mip
    let step = (back[0].hypot(back[2]) * texels.0).min(back[1].hypot(back[3]) * texels.1);
    let level = step.log2().floor().max(0.0);
    let mip = match item.pixelated {
        true => picture,
        false => picture.level(level as usize),
    };
    let scale = (
        mip.width as f32 / item.size.0,
        mip.height as f32 / item.size.1,
    );
    blend(&|x, y| {
        let at = map(back, (x as f32 + 0.5, y as f32 + 0.5));
        let taps = [
            Tap::at(at.0 * scale.0 - 0.5, mip.width, false),
            Tap::at(at.1 * scale.1 - 0.5, mip.height, false),
        ];
        let [across, down] = match item.pixelated {
            true => taps.map(Tap::nearest),
            false => taps,
        };
        crate::paint::blend_taps(mip, across, down)
    });
}

fn paint_foreign_object(fo: &ForeignObjectItem, image: &mut Image, transform: Affine, fade: f32) {
    if image.width == 0 || image.height == 0 || fo.width <= 0.0 || fo.height <= 0.0 || fade <= 0.0 {
        return;
    }
    let full = multiply(transform, fo.transform);
    let (origin, render_w, render_h) = if fo.clip {
        ((0.0_f32, 0.0_f32), fo.width, fo.height)
    } else {
        let mut min_x = 0.0_f32;
        let mut min_y = 0.0_f32;
        let mut max_x = fo.width;
        let mut max_y = fo.height;
        fn expand_bounds(
            b: &crate::layout::LayoutBox,
            min_x: &mut f32,
            min_y: &mut f32,
            max_x: &mut f32,
            max_y: &mut f32,
        ) {
            *min_x = min_x.min(b.rect.x);
            *min_y = min_y.min(b.rect.y);
            *max_x = max_x.max(b.rect.x + b.rect.width);
            *max_y = max_y.max(b.rect.y + b.rect.height);
            for child in &b.children {
                expand_bounds(child, min_x, min_y, max_x, max_y);
            }
        }
        expand_bounds(&fo.layout, &mut min_x, &mut min_y, &mut max_x, &mut max_y);
        let pad_limit = 512.0;
        min_x = min_x.clamp(-pad_limit, 0.0).floor();
        min_y = min_y.clamp(-pad_limit, 0.0).floor();
        max_x = max_x.clamp(fo.width, fo.width + pad_limit).ceil();
        max_y = max_y.clamp(fo.height, fo.height + pad_limit).ceil();
        (
            (min_x, min_y),
            (max_x - min_x).max(1.0),
            (max_y - min_y).max(1.0),
        )
    };

    let sx = full[0].hypot(full[1]);
    let sy = full[2].hypot(full[3]);
    let is_unit_translate = (full[0] - 1.0).abs() < 1e-4
        && full[1].abs() < 1e-4
        && full[2].abs() < 1e-4
        && (full[3] - 1.0).abs() < 1e-4;
    if is_unit_translate {
        let rendered =
            crate::paint::paint_subtree_image(&fo.layout, origin, render_w, render_h, 1.0);
        let off_x = (full[4] + origin.0).round() as i32;
        let off_y = (full[5] + origin.1).round() as i32;
        let rw = rendered.width as usize;
        for ry in 0..rendered.height as usize {
            let dy = off_y + ry as i32;
            if dy < 0 || dy >= image.height as i32 {
                continue;
            }
            for rx in 0..rw {
                let dx = off_x + rx as i32;
                if dx < 0 || dx >= image.width as i32 {
                    continue;
                }
                let color = rendered.pixels[ry * rw + rx];
                if color.alpha > 0 {
                    image.blend_pixel(dx, dy, color.scale_alpha(fade));
                }
            }
        }
        return;
    }

    let Some(inv) = invert(full) else {
        return;
    };
    let render_scale = sx.max(sy).clamp(1.0, 4.0);
    let rendered =
        crate::paint::paint_subtree_image(&fo.layout, origin, render_w, render_h, render_scale);
    if rendered.width == 0 || rendered.height == 0 {
        return;
    }
    let corners = [
        map(full, (origin.0, origin.1)),
        map(full, (origin.0 + render_w, origin.1)),
        map(full, (origin.0, origin.1 + render_h)),
        map(full, (origin.0 + render_w, origin.1 + render_h)),
    ];
    let x0 = (corners
        .iter()
        .map(|p| p.0)
        .fold(f32::INFINITY, f32::min)
        .floor() as i32)
        .max(0);
    let y0 = (corners
        .iter()
        .map(|p| p.1)
        .fold(f32::INFINITY, f32::min)
        .floor() as i32)
        .max(0);
    let x1 = (corners
        .iter()
        .map(|p| p.0)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil() as i32)
        .min(image.width as i32);
    let y1 = (corners
        .iter()
        .map(|p| p.1)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil() as i32)
        .min(image.height as i32);
    let rw = rendered.width as usize;
    let rh = rendered.height as usize;
    let sample_premul = |ix: usize, iy: usize| -> [f32; 4] {
        let c = rendered.pixels[iy * rw + ix];
        let a = f32::from(c.alpha) * (1.0 / 255.0);
        [
            f32::from(c.red) * (1.0 / 255.0) * a,
            f32::from(c.green) * (1.0 / 255.0) * a,
            f32::from(c.blue) * (1.0 / 255.0) * a,
            a,
        ]
    };
    for y in y0..y1 {
        for x in x0..x1 {
            let local = map(inv, (x as f32 + 0.5, y as f32 + 0.5));
            let lx = local.0 - origin.0;
            let ly = local.1 - origin.1;
            if lx < 0.0 || ly < 0.0 || lx >= render_w || ly >= render_h {
                continue;
            }
            let fx = (lx * render_scale - 0.5).clamp(0.0, (rw - 1) as f32);
            let fy = (ly * render_scale - 0.5).clamp(0.0, (rh - 1) as f32);
            let ix0 = fx.floor() as usize;
            let iy0 = fy.floor() as usize;
            let ix1 = (ix0 + 1).min(rw - 1);
            let iy1 = (iy0 + 1).min(rh - 1);
            let tx = fx - ix0 as f32;
            let ty = fy - iy0 as f32;
            let p00 = sample_premul(ix0, iy0);
            let p10 = sample_premul(ix1, iy0);
            let p01 = sample_premul(ix0, iy1);
            let p11 = sample_premul(ix1, iy1);
            let mut out = [0.0_f32; 4];
            for c in 0..4 {
                let top = p00[c] + (p10[c] - p00[c]) * tx;
                let bot = p01[c] + (p11[c] - p01[c]) * tx;
                out[c] = top + (bot - top) * ty;
            }
            if out[3] <= 1e-5 {
                continue;
            }
            let inv_a = 1.0 / out[3];
            let straight = Color {
                red: (out[0] * inv_a * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                green: (out[1] * inv_a * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                blue: (out[2] * inv_a * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
                alpha: (out[3] * 255.0 + 0.5).clamp(0.0, 255.0) as u8,
            };
            image.blend_pixel(x, y, straight.scale_alpha(fade));
        }
    }
}

fn rasterize_clip_region(
    region: &ClipRegion,
    transform: Affine,
    size: (u32, u32),
) -> Option<Vec<u8>> {
    if region.shapes.is_empty() {
        return None;
    }
    let width = size.0 as usize;
    let total = width.checked_mul(size.1 as usize)?;
    let mut mask = vec![0_u8; total];
    let mut any = false;
    for (path, shape_xform, even_odd) in &region.shapes {
        let matrix = multiply(transform, *shape_xform);
        let Some(cov) = path_coverage(path, matrix, None, *even_odd, size) else {
            continue;
        };
        any = true;
        for (i, &val) in cov.values.iter().enumerate() {
            if val == 0 {
                continue;
            }
            let x = cov.left + (i % cov.width) as i32;
            let y = cov.top + (i / cov.width) as i32;
            if x < 0 || y < 0 || x >= size.0 as i32 || y >= size.1 as i32 {
                continue;
            }
            let idx = y as usize * width + x as usize;
            let cur = u32::from(mask[idx]);
            let add = u32::from(val);
            mask[idx] = (cur + add - (cur * add + 127) / 255).min(255) as u8;
        }
    }
    if !any {
        return None;
    }
    if let Some(nested) = &region.nested {
        let nested_mask = rasterize_clip_region(nested, transform, size)?;
        for (dst, src) in mask.iter_mut().zip(nested_mask) {
            *dst = ((u32::from(*dst) * u32::from(src) + 127) / 255) as u8;
        }
    }
    Some(mask)
}

fn image_to_premul(image: &Image) -> Vec<u8> {
    let mut out = Vec::with_capacity(image.pixels.len() * 4);
    for color in &image.pixels {
        let a = u32::from(color.alpha);
        out.push(((u32::from(color.red) * a + 127) / 255) as u8);
        out.push(((u32::from(color.green) * a + 127) / 255) as u8);
        out.push(((u32::from(color.blue) * a + 127) / 255) as u8);
        out.push(color.alpha);
    }
    out
}

fn blend_premul_onto_image(premul: &[u8], image: &mut Image, fade: f32) {
    let width = image.width as usize;
    for (index, pixel) in premul.as_chunks::<4>().0.iter().enumerate() {
        let a = pixel[3];
        if a == 0 {
            continue;
        }
        let inv = 255.0 / f32::from(a);
        let straight = Color {
            red: (f32::from(pixel[0]) * inv).round().clamp(0.0, 255.0) as u8,
            green: (f32::from(pixel[1]) * inv).round().clamp(0.0, 255.0) as u8,
            blue: (f32::from(pixel[2]) * inv).round().clamp(0.0, 255.0) as u8,
            alpha: a,
        };
        let x = (index % width) as i32;
        let y = (index / width) as i32;
        image.blend_pixel(x, y, straight.scale_alpha(fade));
    }
}

fn source_alpha_of(source_graphic: &[u8]) -> Vec<u8> {
    let mut out = vec![0_u8; source_graphic.len()];
    for (dst, src) in out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(source_graphic.as_chunks::<4>().0)
    {
        dst[3] = src[3];
    }
    out
}

fn blend_channel_separable(mode: BlendMode, cs: f32, cb: f32) -> f32 {
    match mode {
        BlendMode::Normal => cs,
        BlendMode::Multiply => cs * cb,
        BlendMode::Screen => cs + cb - cs * cb,
        BlendMode::Darken => cs.min(cb),
        BlendMode::Lighten => cs.max(cb),
        BlendMode::Overlay => {
            if cb <= 0.5 {
                2.0 * cb * cs
            } else {
                1.0 - 2.0 * (1.0 - cb) * (1.0 - cs)
            }
        }
        BlendMode::HardLight => {
            if cs <= 0.5 {
                2.0 * cb * cs
            } else {
                1.0 - 2.0 * (1.0 - cb) * (1.0 - cs)
            }
        }
        BlendMode::ColorDodge => {
            if cb <= 0.0 {
                0.0
            } else if cs >= 1.0 {
                1.0
            } else {
                (cb / (1.0 - cs)).min(1.0)
            }
        }
        BlendMode::ColorBurn => {
            if cb >= 1.0 {
                1.0
            } else if cs <= 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - cb) / cs).min(1.0)
            }
        }
        BlendMode::SoftLight => {
            if cs <= 0.5 {
                cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
            } else {
                let d = if cb <= 0.25 {
                    ((16.0 * cb - 12.0) * cb + 4.0) * cb
                } else {
                    cb.sqrt()
                };
                cb + (2.0 * cs - 1.0) * (d - cb)
            }
        }
        BlendMode::Difference => (cb - cs).abs(),
        BlendMode::Exclusion => cb + cs - 2.0 * cb * cs,
    }
}

fn blend_premul_pixel(mode: BlendMode, p1: [f32; 4], p2: [f32; 4]) -> [f32; 4] {
    let a1 = p1[3].clamp(0.0, 1.0);
    let a2 = p2[3].clamp(0.0, 1.0);
    let out_a = (a1 + a2 - a1 * a2).clamp(0.0, 1.0);
    let mut out = [0.0_f32; 4];
    for c in 0..3 {
        let c1 = p1[c].clamp(0.0, 1.0);
        let c2 = p2[c].clamp(0.0, 1.0);
        let v = match mode {
            BlendMode::Normal => c1 + c2 * (1.0 - a1),
            BlendMode::Multiply => (1.0 - a1) * c2 + (1.0 - a2) * c1 + c1 * c2,
            BlendMode::Screen => c1 + c2 - c1 * c2,
            BlendMode::Darken => (c1 + (1.0 - a1) * c2).min(c2 + (1.0 - a2) * c1),
            BlendMode::Lighten => (c1 + (1.0 - a1) * c2).max(c2 + (1.0 - a2) * c1),
            _ => {
                let cs = if a1 > 1e-6 {
                    (c1 / a1).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let cb = if a2 > 1e-6 {
                    (c2 / a2).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let b = blend_channel_separable(mode, cs, cb);
                (1.0 - a1) * c2 + (1.0 - a2) * c1 + a1 * a2 * b
            }
        };
        out[c] = v.clamp(0.0, 1.0);
    }
    out[3] = out_a;
    out
}

fn clip_buffer_to_region(buf: &mut [u8], width: usize, height: usize, region: (Extent, Affine)) {
    let (ext, inv) = region;
    for y in 0..height {
        for x in 0..width {
            let p = map(inv, (x as f32 + 0.5, y as f32 + 0.5));
            if p.0 < ext[0] || p.0 > ext[2] || p.1 < ext[1] || p.1 > ext[3] {
                let i = (y * width + x) * 4;
                buf[i..i + 4].fill(0);
            }
        }
    }
}

fn region_pixel_bounds(
    region: Option<(Extent, Affine)>,
    width: usize,
    height: usize,
) -> (usize, usize, usize, usize) {
    let Some((ext, inv)) = region else {
        return (0, 0, width, height);
    };
    let Some(fwd) = invert(inv) else {
        return (0, 0, width, height);
    };
    let corners = [
        map(fwd, (ext[0], ext[1])),
        map(fwd, (ext[2], ext[1])),
        map(fwd, (ext[0], ext[3])),
        map(fwd, (ext[2], ext[3])),
    ];
    let x0 = (corners
        .iter()
        .map(|p| p.0)
        .fold(f32::INFINITY, f32::min)
        .floor() as isize)
        .clamp(0, width as isize) as usize;
    let y0 = (corners
        .iter()
        .map(|p| p.1)
        .fold(f32::INFINITY, f32::min)
        .floor() as isize)
        .clamp(0, height as isize) as usize;
    let x1 = (corners
        .iter()
        .map(|p| p.0)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil() as isize)
        .clamp(x0 as isize, width as isize) as usize;
    let y1 = (corners
        .iter()
        .map(|p| p.1)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil() as isize)
        .clamp(y0 as isize, height as isize) as usize;
    (x0, y0, x1, y1)
}

// the last step that reads the result of the one at an index by name, until a step after it
// gives that name to its own
fn last_reader(primitives: &[FilterPrimitive], at: usize) -> Option<usize> {
    let name = primitives[at].result.as_deref()?;
    let mut last = None;
    for (index, later) in primitives.iter().enumerate().skip(at + 1) {
        if later.reads(name) {
            last = Some(index);
        }
        if later.result.as_deref() == Some(name) {
            break;
        }
    }
    last
}

#[cfg_attr(debug_assertions, inline(never))]
fn run_svg_filter(
    primitives: &[FilterPrimitive],
    source: &Image,
    (scale_x, scale_y): (f32, f32),
    scene_transform: Affine,
    region_inv: Option<(Extent, Affine)>,
) -> Vec<u8> {
    let width = source.width as usize;
    let height = source.height as usize;
    let total_bytes = width * height * 4;
    let source_graphic = image_to_premul(source);
    let mut named: HashMap<String, Vec<u8>> = HashMap::default();
    let mut readers: HashMap<String, usize> = HashMap::default();
    let mut last = source_graphic.clone();
    let resolve_input =
        |name: Option<&str>, last: &[u8], named: &HashMap<String, Vec<u8>>| -> Vec<u8> {
            match name {
                None | Some("") => last.to_vec(),
                Some("SourceGraphic") => source_graphic.clone(),
                Some("SourceAlpha") => source_alpha_of(&source_graphic),
                Some(key) => named.get(key).cloned().unwrap_or_else(|| last.to_vec()),
            }
        };
    for (at, primitive) in primitives.iter().enumerate() {
        let use_linear = primitive.color_interpolation == ColorInterpolation::LinearRgb;
        let prim_region_inv = primitive.subregion.and_then(|(ext, xform)| {
            invert(multiply(scene_transform, xform)).map(|inv| (ext, inv))
        });
        let mut out = match &primitive.op {
            FilterOp::GaussianBlur {
                sigma_x,
                sigma_y,
                edge_mode,
            } => {
                let mut buf = resolve_input(primitive.input.as_deref(), &last, &named);
                let sx = sigma_x * scale_x;
                let sy = sigma_y * scale_y;
                if *edge_mode != crate::filter::EdgeMode::None {
                    let (x0, y0, x1, y1) =
                        region_pixel_bounds(prim_region_inv.or(region_inv), width, height);
                    let rw = x1 - x0;
                    let rh = y1 - y0;
                    if rw > 0 && rh > 0 {
                        let mut sub = vec![0_u8; rw * rh * 4];
                        for y in 0..rh {
                            let src_start = ((y0 + y) * width + x0) * 4;
                            let dst_start = y * rw * 4;
                            sub[dst_start..dst_start + rw * 4]
                                .copy_from_slice(&buf[src_start..src_start + rw * 4]);
                        }
                        if use_linear {
                            let mut lin = crate::filter::premul_srgb_to_linear_f32(&sub);
                            crate::filter::blur_xy_linear(&mut lin, (rw, rh), sx, sy, *edge_mode);
                            sub = crate::filter::premul_linear_f32_to_srgb(&lin);
                        } else {
                            crate::filter::blur_xy_edge(&mut sub, (rw, rh), sx, sy, *edge_mode);
                        }
                        buf.fill(0);
                        for y in 0..rh {
                            let dst_start = ((y0 + y) * width + x0) * 4;
                            let src_start = y * rw * 4;
                            buf[dst_start..dst_start + rw * 4]
                                .copy_from_slice(&sub[src_start..src_start + rw * 4]);
                        }
                    }
                } else if use_linear {
                    let mut lin = crate::filter::premul_srgb_to_linear_f32(&buf);
                    crate::filter::blur_xy_linear(&mut lin, (width, height), sx, sy, *edge_mode);
                    buf = crate::filter::premul_linear_f32_to_srgb(&lin);
                } else {
                    crate::filter::blur_xy_edge(&mut buf, (width, height), sx, sy, *edge_mode);
                }
                buf
            }
            FilterOp::DropShadow {
                dx,
                dy,
                sigma_x,
                sigma_y,
                color,
            } => {
                let mut buf = resolve_input(primitive.input.as_deref(), &last, &named);
                let shift = (
                    (dx * scale_x).round() as isize,
                    (dy * scale_y).round() as isize,
                );
                if use_linear {
                    let mut lin = crate::filter::premul_srgb_to_linear_f32(&buf);
                    crate::filter::apply_drop_shadow_linear(
                        &mut lin,
                        (width, height),
                        shift,
                        sigma_x * scale_x,
                        sigma_y * scale_y,
                        *color,
                    );
                    buf = crate::filter::premul_linear_f32_to_srgb(&lin);
                } else {
                    crate::filter::apply_drop_shadow_xy(
                        &mut buf,
                        (width, height),
                        shift,
                        sigma_x * scale_x,
                        sigma_y * scale_y,
                        *color,
                    );
                }
                buf
            }
            FilterOp::Offset { dx, dy } => {
                let src = resolve_input(primitive.input.as_deref(), &last, &named);
                let shift_x = (dx * scale_x).round() as isize;
                let shift_y = (dy * scale_y).round() as isize;
                let mut buf = vec![0_u8; total_bytes];
                for y in 0..height {
                    let sy = y as isize - shift_y;
                    if !(0..height as isize).contains(&sy) {
                        continue;
                    }
                    for x in 0..width {
                        let sx = x as isize - shift_x;
                        if !(0..width as isize).contains(&sx) {
                            continue;
                        }
                        let dst_i = (y * width + x) * 4;
                        let src_i = (sy as usize * width + sx as usize) * 4;
                        buf[dst_i..dst_i + 4].copy_from_slice(&src[src_i..src_i + 4]);
                    }
                }
                buf
            }
            FilterOp::Flood { color } => {
                let a = u32::from(color.alpha);
                let px = [
                    ((u32::from(color.red) * a + 127) / 255) as u8,
                    ((u32::from(color.green) * a + 127) / 255) as u8,
                    ((u32::from(color.blue) * a + 127) / 255) as u8,
                    color.alpha,
                ];
                let mut buf = vec![0_u8; total_bytes];
                for dst in buf.as_chunks_mut::<4>().0 {
                    *dst = px;
                }
                buf
            }
            FilterOp::ColorMatrix(matrix) => {
                let mut buf = resolve_input(primitive.input.as_deref(), &last, &named);
                if use_linear {
                    let mut lin = crate::filter::premul_srgb_to_linear_f32(&buf);
                    crate::filter::apply_color_matrix_linear(&mut lin, matrix);
                    buf = crate::filter::premul_linear_f32_to_srgb(&lin);
                } else {
                    crate::filter::apply_color_matrix(&mut buf, matrix);
                }
                buf
            }
            FilterOp::Composite { in2, op, k } => {
                let in1 = resolve_input(primitive.input.as_deref(), &last, &named);
                let in2 = resolve_input(in2.as_deref(), &last, &named);
                if use_linear {
                    let l1 = crate::filter::premul_srgb_to_linear_f32(&in1);
                    let l2 = crate::filter::premul_srgb_to_linear_f32(&in2);
                    let mut out_lin = vec![[0.0_f32; 4]; l1.len()];
                    for ((dst, p1), p2) in out_lin.iter_mut().zip(&l1).zip(&l2) {
                        let a1 = p1[3];
                        let a2 = p2[3];
                        for c in 0..4 {
                            let c1 = p1[c];
                            let c2 = p2[c];
                            dst[c] = match op {
                                CompositeOp::Over => c1 + c2 * (1.0 - a1),
                                CompositeOp::In => c1 * a2,
                                CompositeOp::Out => c1 * (1.0 - a2),
                                CompositeOp::Atop => c1 * a2 + c2 * (1.0 - a1),
                                CompositeOp::Xor => c1 * (1.0 - a2) + c2 * (1.0 - a1),
                                CompositeOp::Arithmetic => {
                                    k[0] * c1 * c2 + k[1] * c1 + k[2] * c2 + k[3]
                                }
                            }
                            .clamp(0.0, 1.0);
                        }
                    }
                    crate::filter::premul_linear_f32_to_srgb(&out_lin)
                } else {
                    let mut buf = vec![0_u8; total_bytes];
                    for ((dst, p1), p2) in buf
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(in1.as_chunks::<4>().0)
                        .zip(in2.as_chunks::<4>().0)
                    {
                        let a1 = f32::from(p1[3]) / 255.0;
                        let a2 = f32::from(p2[3]) / 255.0;
                        for c in 0..4 {
                            let c1 = f32::from(p1[c]) / 255.0;
                            let c2 = f32::from(p2[c]) / 255.0;
                            let v = match op {
                                CompositeOp::Over => c1 + c2 * (1.0 - a1),
                                CompositeOp::In => c1 * a2,
                                CompositeOp::Out => c1 * (1.0 - a2),
                                CompositeOp::Atop => c1 * a2 + c2 * (1.0 - a1),
                                CompositeOp::Xor => c1 * (1.0 - a2) + c2 * (1.0 - a1),
                                CompositeOp::Arithmetic => {
                                    k[0] * c1 * c2 + k[1] * c1 + k[2] * c2 + k[3]
                                }
                            };
                            dst[c] = (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        }
                    }
                    buf
                }
            }
            FilterOp::Blend { in2, mode } => {
                let in1 = resolve_input(primitive.input.as_deref(), &last, &named);
                let in2 = resolve_input(in2.as_deref(), &last, &named);
                if use_linear {
                    let l1 = crate::filter::premul_srgb_to_linear_f32(&in1);
                    let l2 = crate::filter::premul_srgb_to_linear_f32(&in2);
                    let mut out_lin = vec![[0.0_f32; 4]; l1.len()];
                    for ((dst, &p1), &p2) in out_lin.iter_mut().zip(&l1).zip(&l2) {
                        *dst = blend_premul_pixel(*mode, p1, p2);
                    }
                    crate::filter::premul_linear_f32_to_srgb(&out_lin)
                } else {
                    let mut buf = vec![0_u8; total_bytes];
                    for ((dst, p1), p2) in buf
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(in1.as_chunks::<4>().0)
                        .zip(in2.as_chunks::<4>().0)
                    {
                        let f1 = [
                            f32::from(p1[0]) / 255.0,
                            f32::from(p1[1]) / 255.0,
                            f32::from(p1[2]) / 255.0,
                            f32::from(p1[3]) / 255.0,
                        ];
                        let f2 = [
                            f32::from(p2[0]) / 255.0,
                            f32::from(p2[1]) / 255.0,
                            f32::from(p2[2]) / 255.0,
                            f32::from(p2[3]) / 255.0,
                        ];
                        let res = blend_premul_pixel(*mode, f1, f2);
                        for c in 0..4 {
                            dst[c] = (res[c] * 255.0 + 0.5) as u8;
                        }
                    }
                    buf
                }
            }
            FilterOp::Merge(nodes) => {
                if use_linear {
                    let mut acc = vec![[0.0_f32; 4]; width * height];
                    for node_in in nodes {
                        let src = resolve_input(node_in.as_deref(), &last, &named);
                        let lin = crate::filter::premul_srgb_to_linear_f32(&src);
                        for (dst, p) in acc.iter_mut().zip(&lin) {
                            let inv = 1.0 - p[3];
                            for c in 0..4 {
                                dst[c] = (p[c] + dst[c] * inv).clamp(0.0, 1.0);
                            }
                        }
                    }
                    crate::filter::premul_linear_f32_to_srgb(&acc)
                } else {
                    let mut buf = vec![0_u8; total_bytes];
                    for node_in in nodes {
                        let src = resolve_input(node_in.as_deref(), &last, &named);
                        for (dst, p) in buf
                            .as_chunks_mut::<4>()
                            .0
                            .iter_mut()
                            .zip(src.as_chunks::<4>().0)
                        {
                            let sa = u32::from(p[3]);
                            if sa == 0 {
                                continue;
                            }
                            let inv = 255 - sa;
                            for c in 0..4 {
                                dst[c] = (u32::from(p[c]) + (u32::from(dst[c]) * inv + 127) / 255)
                                    .min(255) as u8;
                            }
                        }
                    }
                    buf
                }
            }
        };
        if let Some(sub) = primitive.subregion
            && let Some(inv) = invert(multiply(scene_transform, sub.1))
        {
            clip_buffer_to_region(&mut out, width, height, (sub.0, inv));
        }
        if let Some(region) = region_inv {
            clip_buffer_to_region(&mut out, width, height, region);
        }
        readers.retain(|name, reader| {
            let wanted = *reader > at;
            if !wanted {
                named.remove(name);
            }
            wanted
        });
        if let Some(name) = &primitive.result {
            named.remove(name);
            readers.remove(name);
            // each result is as large as the picture, so only those that are read again are kept
            if let Some(reader) = last_reader(primitives, at)
                && (named.len() + 1) * total_bytes <= MAX_FILTER_RESULTS
            {
                named.insert(name.clone(), out.clone());
                readers.insert(name.clone(), reader);
            }
        }
        last = out;
    }
    last
}

fn sample_gradient(gradient: &ResolvedGradient, device_to_grad: Affine, x: i32, y: i32) -> Color {
    let (gx, gy) = map(device_to_grad, (x as f32 + 0.5, y as f32 + 0.5));
    let raw_t = match gradient.kind {
        GradientKind::Linear { x1, y1, x2, y2 } => {
            let (dx, dy) = (x2 - x1, y2 - y1);
            let len2 = dx * dx + dy * dy;
            if len2 <= 1e-12 {
                1.0
            } else {
                ((gx - x1) * dx + (gy - y1) * dy) / len2
            }
        }
        GradientKind::Radial {
            cx,
            cy,
            r,
            fx,
            fy,
            fr,
        } => {
            if (fx - cx).abs() < 1e-6 && (fy - cy).abs() < 1e-6 && fr.abs() < 1e-6 {
                if r <= 1e-6 {
                    1.0
                } else {
                    (gx - cx).hypot(gy - cy) / r
                }
            } else {
                let (dr, dcx, dcy) = (r - fr, cx - fx, cy - fy);
                let (px, py) = (gx - fx, gy - fy);
                let a = dcx * dcx + dcy * dcy - dr * dr;
                let b = -2.0 * (px * dcx + py * dcy + fr * dr);
                let c = px * px + py * py - fr * fr;
                if a.abs() < 1e-9 {
                    if b.abs() < 1e-9 { 1.0 } else { -c / b }
                } else {
                    let disc = b * b - 4.0 * a * c;
                    if disc < 0.0 {
                        return Color::transparent();
                    }
                    let root = disc.sqrt();
                    let t1 = (-b + root) / (2.0 * a);
                    let t2 = (-b - root) / (2.0 * a);
                    let (hi, lo) = (t1.max(t2), t1.min(t2));
                    if fr + hi * dr >= 0.0 {
                        hi
                    } else if fr + lo * dr >= 0.0 {
                        lo
                    } else {
                        return Color::transparent();
                    }
                }
            }
        }
    };
    let t = match gradient.spread {
        SpreadMethod::Pad => raw_t.clamp(0.0, 1.0),
        SpreadMethod::Repeat => raw_t.rem_euclid(1.0),
        SpreadMethod::Reflect => {
            let m = raw_t.rem_euclid(2.0);
            if m > 1.0 { 2.0 - m } else { m }
        }
    };
    let stops = &gradient.stops;
    let color = if t <= stops[0].0 {
        stops[0].1
    } else if t >= stops[stops.len() - 1].0 {
        stops[stops.len() - 1].1
    } else {
        let mut chosen = stops[stops.len() - 1].1;
        for window in stops.windows(2) {
            let ((o0, c0), (o1, c1)) = (window[0], window[1]);
            if t >= o0 && t <= o1 {
                let span = o1 - o0;
                let u = if span <= 1e-6 { 1.0 } else { (t - o0) / span };
                let lerp = |a: u8, b: u8| -> u8 {
                    (f32::from(a) + (f32::from(b) - f32::from(a)) * u)
                        .round()
                        .clamp(0.0, 255.0) as u8
                };
                chosen = Color {
                    red: lerp(c0.red, c1.red),
                    green: lerp(c0.green, c1.green),
                    blue: lerp(c0.blue, c1.blue),
                    alpha: lerp(c0.alpha, c1.alpha),
                };
                break;
            }
        }
        chosen
    };
    color.scale_alpha(gradient.opacity)
}

fn sample_tile_bilinear(tile: &Image, fx: f32, fy: f32) -> Color {
    let w = tile.width as i32;
    let h = tile.height as i32;
    if w <= 0 || h <= 0 {
        return Color::transparent();
    }
    let sx = fx - 0.5;
    let sy = fy - 0.5;
    let x0 = sx.floor() as i32;
    let y0 = sy.floor() as i32;
    let tx = sx - x0 as f32;
    let ty = sy - y0 as f32;
    let at = |ix: i32, iy: i32| -> [f32; 4] {
        let wx = ix.rem_euclid(w) as u32;
        let wy = iy.rem_euclid(h) as u32;
        let c = tile.pixel(wx, wy);
        let a = f32::from(c.alpha) / 255.0;
        [
            f32::from(c.red) * a,
            f32::from(c.green) * a,
            f32::from(c.blue) * a,
            a,
        ]
    };
    let c00 = at(x0, y0);
    let c10 = at(x0 + 1, y0);
    let c01 = at(x0, y0 + 1);
    let c11 = at(x0 + 1, y0 + 1);
    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;
    let a = (c00[3] * w00 + c10[3] * w10 + c01[3] * w01 + c11[3] * w11).clamp(0.0, 1.0);
    if a <= 1e-6 {
        return Color::transparent();
    }
    let r = (c00[0] * w00 + c10[0] * w10 + c01[0] * w01 + c11[0] * w11) / a;
    let g = (c00[1] * w00 + c10[1] * w10 + c01[1] * w01 + c11[1] * w11) / a;
    let b = (c00[2] * w00 + c10[2] * w10 + c01[2] * w01 + c11[2] * w11) / a;
    Color {
        red: r.round().clamp(0.0, 255.0) as u8,
        green: g.round().clamp(0.0, 255.0) as u8,
        blue: b.round().clamp(0.0, 255.0) as u8,
        alpha: (a * 255.0).round().clamp(0.0, 255.0) as u8,
    }
}

fn fill_edges_paint(
    image: &mut Image,
    edges: &[crate::font::Segment],
    even_odd: bool,
    paint: &FillPaint,
    shape_to_device: Affine,
    fade: f32,
    layers: usize,
) {
    match paint {
        FillPaint::Solid(color) => fill_edges(image, edges, even_odd, color.scale_alpha(fade)),
        FillPaint::Gradient(gradient) => {
            if edges.is_empty() || fade <= 0.0 || gradient.opacity <= 0.0 {
                return;
            }
            let Some(device_to_grad) = invert(multiply(shape_to_device, gradient.to_user)) else {
                return;
            };
            let Some(cov) = edge_coverage(edges, even_odd, (image.width, image.height)) else {
                return;
            };
            for (index, &value) in cov.values.iter().enumerate() {
                if value == 0 {
                    continue;
                }
                let x = cov.left + (index % cov.width) as i32;
                let y = cov.top + (index / cov.width) as i32;
                let color = sample_gradient(gradient, device_to_grad, x, y);
                if color.alpha > 0 {
                    image.blend_pixel(x, y, color.scale_alpha(fade * f32::from(value) / 255.0));
                }
            }
        }
        FillPaint::Pattern(pattern) => {
            if edges.is_empty()
                || fade <= 0.0
                || pattern.opacity <= 0.0
                || pattern.width <= 0.0
                || pattern.height <= 0.0
                || layers >= MAX_LAYERS
            {
                return;
            }
            let pattern_to_device = multiply(shape_to_device, pattern.to_user);
            let Some(device_to_pattern) = invert(pattern_to_device) else {
                return;
            };
            let Some(cov) = edge_coverage(edges, even_odd, (image.width, image.height)) else {
                return;
            };
            let sx_dev = pattern_to_device[0].hypot(pattern_to_device[1]).max(0.25);
            let sy_dev = pattern_to_device[2].hypot(pattern_to_device[3]).max(0.25);
            let tile_px_w = (pattern.width * sx_dev).ceil().clamp(1.0, 1024.0) as u32;
            let tile_px_h = (pattern.height * sy_dev).ceil().clamp(1.0, 1024.0) as u32;
            let scale_x = tile_px_w as f32 / pattern.width;
            let scale_y = tile_px_h as f32 / pattern.height;
            let mut tile = Image::new(tile_px_w, tile_px_h);
            let tile_xform = multiply(
                [scale_x, 0.0, 0.0, scale_y, 0.0, 0.0],
                pattern.content_to_tile,
            );
            paint_items(&pattern.items, &mut tile, tile_xform, 1.0, layers + 1);
            let axis_aligned_int = pattern_to_device[1].abs() < 1e-4
                && pattern_to_device[2].abs() < 1e-4
                && (pattern.width * sx_dev - tile_px_w as f32).abs() < 1e-3
                && (pattern.height * sy_dev - tile_px_h as f32).abs() < 1e-3;
            for (index, &value) in cov.values.iter().enumerate() {
                if value == 0 {
                    continue;
                }
                let x = cov.left + (index % cov.width) as i32;
                let y = cov.top + (index / cov.width) as i32;
                let (ux, uy) = map(device_to_pattern, (x as f32 + 0.5, y as f32 + 0.5));
                let tx = (ux - pattern.x).rem_euclid(pattern.width);
                let ty = (uy - pattern.y).rem_euclid(pattern.height);
                let fx = tx * scale_x;
                let fy = ty * scale_y;
                let color = if axis_aligned_int {
                    let ix = (fx.floor() as u32).min(tile_px_w - 1);
                    let iy = (fy.floor() as u32).min(tile_px_h - 1);
                    tile.pixel(ix, iy)
                } else {
                    sample_tile_bilinear(&tile, fx, fy)
                };
                if color.alpha > 0 {
                    image.blend_pixel(
                        x,
                        y,
                        color.scale_alpha(pattern.opacity * fade * f32::from(value) / 255.0),
                    );
                }
            }
        }
    }
}

fn paint_shape(shape: &Shape, image: &mut Image, transform: Affine, fade: f32, layers: usize) {
    let matrix = multiply(transform, shape.transform);
    if let Some(stroke) = shape.stroke.as_ref().filter(|stroke| stroke.under) {
        let mut stroke = stroke.clone();
        stroke.under = false;
        let line = Shape {
            fill: None,
            stroke: Some(stroke),
            ..shape.clone()
        };
        let area = Shape {
            stroke: None,
            ..shape.clone()
        };
        paint_shape(&line, image, transform, fade, layers);
        paint_shape(&area, image, transform, fade, layers);
        return;
    }
    let subpaths = flatten(&shape.path, matrix);
    if let Some((paint, even_odd)) = &shape.fill {
        let mut edges = Vec::new();
        for (points, _) in &subpaths {
            let device = points.iter().map(|&point| map(matrix, point));
            let next = device.clone().cycle().skip(1);
            edges.extend(device.zip(next));
        }
        fill_edges_paint(image, &edges, *even_odd, paint, matrix, fade, layers);
    }
    if let Some(stroke) = &shape.stroke {
        // a non-scaling stroke is outlined around the path as it lands on the image
        let (stroke_local, subpaths, stroke_matrix) = if stroke.non_scaling {
            let landed = subpaths
                .iter()
                .map(|(points, closed)| {
                    let points = points.iter().map(|&point| map(matrix, point));
                    (points.collect::<Vec<_>>(), *closed)
                })
                .collect::<Vec<_>>();
            let scale = scale_of(transform);
            let mut scaled = stroke.clone();
            scaled.width *= scale;
            scaled.dash.iter_mut().for_each(|v| *v *= scale);
            scaled.dash_offset *= scale;
            (scaled, landed, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0])
        } else {
            (stroke.clone(), subpaths, matrix)
        };
        let mut edges = Vec::new();
        stroke_outline(&subpaths, &stroke_local, stroke_matrix, |polygon| {
            crate::font::push_polygon(&mut edges, polygon);
        });
        fill_edges_paint(image, &edges, false, &stroke.paint, matrix, fade, layers);
    }
}

// how much of each pixel in a rectangle of a surface a shape covers, out of 255, row by row
#[derive(Clone)]
pub(crate) struct Coverage {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) width: usize,
    pub(crate) values: Vec<u8>,
}

// the pen a path is stroked with, its width and dashes in the path's own units
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Pen<'a> {
    pub(crate) width: f32,
    pub(crate) cap: LineCap,
    pub(crate) join: LineJoin,
    pub(crate) miter_limit: f32,
    // the lengths drawn and skipped in turn, none for a solid line, and how far into the
    // pattern the line starts
    pub(crate) dash: &'a [f32],
    pub(crate) dash_offset: f32,
}

// the pieces of a line that a dash pattern draws, each an open line of its own
fn dashed(points: &[Point], closed: bool, dash: &[f32], offset: f32) -> Vec<Vec<Point>> {
    const MAX_DASH_PIECES: usize = 16_384;
    let period: f32 = dash.iter().sum();
    if points.len() < 2 || dash.is_empty() || !period.is_finite() || period <= 0.0 {
        return vec![points.to_vec()];
    }
    // where in the pattern the line starts: which length, and how far into it
    let mut along = offset.rem_euclid(period);
    let mut index = 0;
    let mut advances = 0;
    while along >= dash[index] && advances < dash.len() {
        along -= dash[index];
        index = (index + 1) % dash.len();
        advances += 1;
    }
    let mut left = dash[index] - along;
    let mut pieces = Vec::new();
    let mut piece: Vec<Point> = Vec::new();
    let ends = points.iter().copied().chain(closed.then(|| points[0]));
    let mut from = points[0];
    for to in ends.skip(1) {
        let mut length = (to.0 - from.0).hypot(to.1 - from.1);
        if !length.is_finite() || length <= 0.0 {
            from = to;
            continue;
        }
        while length > 0.0 && pieces.len() < MAX_DASH_PIECES {
            // skip consecutive zero-length entries without aborting patterns such as "0 0 5 5"
            if left <= 0.0 {
                let mut skipped = 0;
                while left <= 0.0 && skipped < dash.len() {
                    if index % 2 == 0 && !piece.is_empty() {
                        pieces.push(std::mem::take(&mut piece));
                    }
                    index = (index + 1) % dash.len();
                    left = dash[index];
                    skipped += 1;
                }
                if left <= 0.0 {
                    return pieces;
                }
            }
            let drawn = index % 2 == 0;
            if drawn && piece.is_empty() {
                piece.push(from);
            }
            let step = left.min(length);
            let next_length = length - step;
            // guard against tiny dashes underflowing f32 subtraction on huge segments
            if next_length >= length {
                if drawn {
                    piece.push(to);
                    pieces.push(std::mem::take(&mut piece));
                }
                break;
            }
            let share = step / length;
            from = (
                from.0 + (to.0 - from.0) * share,
                from.1 + (to.1 - from.1) * share,
            );
            length = next_length;
            left -= step;
            if drawn {
                piece.push(from);
            }
            if left <= 0.0 {
                if drawn {
                    pieces.push(std::mem::take(&mut piece));
                }
                index = (index + 1) % dash.len();
                left = dash[index];
            }
        }
        if pieces.len() >= MAX_DASH_PIECES {
            break;
        }
        from = to;
    }
    if piece.len() > 1 && pieces.len() < MAX_DASH_PIECES {
        pieces.push(piece);
    }
    pieces
}

// what a path covers on a surface of this size once `matrix` has placed it: its inside by
// the winding rule or the even-odd one, or with a pen the stroke along it
pub(crate) fn path_coverage(
    path: &[Segment],
    matrix: Affine,
    pen: Option<Pen<'_>>,
    even_odd: bool,
    size: (u32, u32),
) -> Option<Coverage> {
    let subpaths = flatten(path, matrix);
    let mut edges = Vec::new();
    match pen {
        None => {
            for (points, _) in &subpaths {
                let device = points.iter().map(|&point| map(matrix, point));
                let next = device.clone().cycle().skip(1);
                edges.extend(device.zip(next));
            }
        }
        Some(pen) => {
            pen_outline(&subpaths, matrix, pen, |polygon| {
                crate::font::push_polygon(&mut edges, polygon);
            });
        }
    }
    edge_coverage(&edges, even_odd && pen.is_none(), size)
}

// calls emit with each polygon of the outline a pen leaves along the lines, as `matrix`
// places it
pub(crate) fn pen_outline(
    subpaths: &[(Vec<Point>, bool)],
    matrix: Affine,
    pen: Pen<'_>,
    emit: impl FnMut(&[Point]),
) {
    let stroke = Stroke {
        paint: FillPaint::Solid(Color::BLACK),
        width: pen.width,
        non_scaling: false,
        cap: pen.cap,
        join: pen.join,
        miter_limit: pen.miter_limit,
        dash: pen.dash.to_vec(),
        dash_offset: pen.dash_offset,
        under: false,
    };
    stroke_outline(subpaths, &stroke, matrix, emit);
}

fn stroke_outline(
    subpaths: &[(Vec<Point>, bool)],
    stroke: &Stroke,
    matrix: Affine,
    mut emit: impl FnMut(&[Point]),
) {
    let half = stroke.width / 2.0;
    let disc = if stroke.join == LineJoin::Round || stroke.cap == LineCap::Round {
        disc(half, disc_steps(half * scale_of(matrix)))
    } else {
        Vec::new()
    };
    let mut device = Vec::new();
    let mut emit = |polygon: &[Point]| {
        device.clear();
        device.extend(polygon.iter().map(|&point| map(matrix, point)));
        emit(&device);
    };
    for (points, closed) in subpaths {
        if stroke.dash.is_empty() || points.len() < 2 {
            stroke_polygons(points, *closed, stroke, &disc, &mut emit);
            continue;
        }
        for piece in dashed(points, *closed, &stroke.dash, stroke.dash_offset) {
            stroke_polygons(&piece, false, stroke, &disc, &mut emit);
        }
    }
}

// the most a transform stretches either axis
fn scale_of(matrix: Affine) -> f32 {
    matrix[0].hypot(matrix[1]).max(matrix[2].hypot(matrix[3]))
}

// how many times a polygon runs around a point
fn polygon_winding(points: &[Point], point: Point) -> i32 {
    let mut winding = 0;
    for i in 0..points.len() {
        let from = points[i];
        let to = points[(i + 1) % points.len()];
        if (from.1 <= point.1) != (to.1 <= point.1)
            && from.0 + (point.1 - from.1) / (to.1 - from.1) * (to.0 - from.0) > point.0
        {
            winding += if to.1 > from.1 { 1 } else { -1 };
        }
    }
    winding
}

// whether a point in the path's own coordinate space lies inside its filled subpaths
pub(crate) fn path_contains(path: &[Segment], even_odd: bool, point: (f32, f32)) -> bool {
    let subpaths = flatten(path, IDENTITY);
    let winding: i32 = subpaths
        .iter()
        .map(|(points, _)| polygon_winding(points, point))
        .sum();
    if even_odd {
        winding % 2 != 0
    } else {
        winding != 0
    }
}

// the sides of a round join or cap fine enough for its radius on the device
fn disc_steps(device_radius: f32) -> usize {
    if device_radius > TOLERANCE {
        (std::f32::consts::PI / (1.0 - TOLERANCE / device_radius).acos()).ceil()
    } else {
        8.0
    }
    .clamp(8.0, 128.0) as usize
}

pub(crate) fn edge_coverage(
    edges: &[crate::font::Segment],
    even_odd: bool,
    size: (u32, u32),
) -> Option<Coverage> {
    if edges.is_empty() {
        return None;
    }
    let (mut left, mut top, mut right, mut bottom) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for &(from, to) in edges {
        for point in [from, to] {
            left = left.min(point.0);
            top = top.min(point.1);
            right = right.max(point.0);
            bottom = bottom.max(point.1);
        }
    }
    if !(left.is_finite() && top.is_finite() && right.is_finite() && bottom.is_finite()) {
        return None;
    }
    let left = left.floor().max(0.0) as i32;
    let top = top.floor().max(0.0) as i32;
    let right = right.ceil().min(size.0 as f32) as i32;
    let bottom = bottom.ceil().min(size.1 as f32) as i32;
    if right <= left || bottom <= top {
        return None;
    }
    let (width, height) = ((right - left) as usize, (bottom - top) as usize);
    let spans = span_edges(edges, (top as f32, bottom as f32), even_odd);
    let values =
        crate::font::coverage_grid(&spans, (left as f32, top as f32), width, height, false);
    Some(Coverage {
        left,
        top,
        width,
        values,
    })
}

fn fill_edges(image: &mut Image, edges: &[crate::font::Segment], even_odd: bool, color: Color) {
    if edges.is_empty() || color.alpha == 0 {
        return;
    }
    let (mut left, mut top, mut right, mut bottom) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for &(from, to) in edges {
        for point in [from, to] {
            left = left.min(point.0);
            top = top.min(point.1);
            right = right.max(point.0);
            bottom = bottom.max(point.1);
        }
    }
    if !(left.is_finite() && top.is_finite() && right.is_finite() && bottom.is_finite()) {
        return;
    }
    let left = left.floor().max(0.0) as i32;
    let top = top.floor().max(0.0) as i32;
    let right = right.ceil().min(image.width as f32) as i32;
    let bottom = bottom.ceil().min(image.height as f32) as i32;
    if right <= left || bottom <= top {
        return;
    }
    let (width, height) = ((right - left) as usize, (bottom - top) as usize);
    let spans = span_edges(edges, (top as f32, bottom as f32), even_odd);
    let coverage =
        crate::font::coverage_grid(&spans, (left as f32, top as f32), width, height, false);
    for (index, &value) in coverage.iter().enumerate() {
        if value > 0 {
            image.blend_pixel(
                left + (index % width) as i32,
                top + (index / width) as i32,
                color.scale_alpha(f32::from(value) / 255.0),
            );
        }
    }
}

// the order that puts lines from the first top to the last, with equal ones as they came
fn by_quarter_row(lines: &[Line], rows: (f32, f32)) -> Vec<u32> {
    let quarters = ((rows.1 - rows.0) * 4.0) as usize;
    let mut order: Vec<u32> = (0..lines.len() as u32).collect();
    // a few lines in a tall shape sort sooner by comparing
    if lines.len() * 4 < quarters {
        order.sort_by(|&a, &b| lines[a as usize].top.total_cmp(&lines[b as usize].top));
        return order;
    }
    let quarter = |line: &Line| ((line.top - rows.0) * 4.0) as usize;
    let mut places = vec![0_u32; quarters + 1];
    for line in lines {
        places[quarter(line) + 1] += 1;
    }
    for index in 0..quarters {
        places[index + 1] += places[index];
    }
    for (index, line) in (0..).zip(lines) {
        let place = &mut places[quarter(line)];
        order[*place as usize] = index;
        *place += 1;
    }
    order
}

// an edge between the quarter rows its ends snap to
#[derive(Clone, Copy)]
pub(crate) struct Line {
    top: f32,
    bottom: f32,
    x: f32,
    slope: f32,
    winding: i32,
}

impl Line {
    // None for an edge that crosses no quarter row between the first and last of `rows`
    pub(crate) fn new((from, to): crate::font::Segment, rows: (f32, f32)) -> Option<Self> {
        let snap = |y: f32| crate::font::floor(y * 4.0 + 0.5) / 4.0;
        let (upper, lower, winding) = if from.1 <= to.1 {
            (from, to, 1)
        } else {
            (to, from, -1)
        };
        let (top, bottom) = (snap(upper.1).max(rows.0), snap(lower.1).min(rows.1));
        let slope = (lower.0 - upper.0) / (lower.1 - upper.1);
        (top < bottom && slope.is_finite()).then_some(Self {
            top,
            bottom,
            x: upper.0 + slope * (top - upper.1),
            slope,
            winding,
        })
    }

    // the columns it reaches, from left to right
    pub(crate) fn columns(&self) -> (f32, f32) {
        let end = self.x + self.slope * (self.bottom - self.top);
        (self.x.min(end), self.x.max(end))
    }
}

// skia's analytic rasterizer snaps edge ends to quarter rows and, per quarter row, keeps only
// the edges where the winding enters or leaves the fill, so overlapping pieces cover once;
// the result is the boundary of disjoint trapezoids
fn span_edges(
    edges: &[crate::font::Segment],
    rows: (f32, f32),
    even_odd: bool,
) -> Vec<crate::font::Segment> {
    let mut lines = Vec::with_capacity(edges.len());
    lines.extend(edges.iter().filter_map(|&edge| Line::new(edge, rows)));
    let mut spans = Vec::with_capacity(lines.len());
    sweep(&lines, rows, even_odd, |span| spans.push(span));
    spans
}

// calls emit with the lines' pieces, a quarter of a row each, where the winding enters or
// leaves the fill, from the first quarter row to the last
pub(crate) fn sweep(
    lines: &[Line],
    rows: (f32, f32),
    even_odd: bool,
    mut emit: impl FnMut(crate::font::Segment),
) {
    struct Crossing {
        line: Line,
        // where it came among the lines, which settles ties
        order: u32,
        upper: f32,
        lower: f32,
    }
    // past this many new lines at once, sorting anew beats moving each into place
    const FEW: usize = 16;
    let inside = |winding: i32| {
        if even_odd {
            winding % 2 != 0
        } else {
            winding != 0
        }
    };
    let sorted = by_quarter_row(lines, rows);
    let mut pending = (0_u32..).zip(&sorted).peekable();
    // the lines at this quarter row, left in the order the one before it had them
    let mut active: Vec<Crossing> = Vec::new();
    let mut soonest_end = f32::MAX;
    let mut y = f32::MIN;
    loop {
        if y >= soonest_end {
            active.retain(|crossing| crossing.line.bottom > y);
            let ends = active.iter().map(|crossing| crossing.line.bottom);
            soonest_end = ends.fold(f32::MAX, f32::min);
        }
        if active.is_empty() {
            match pending.peek() {
                Some((_, index)) => y = y.max(lines[**index as usize].top),
                None => return,
            }
        }
        let before = active.len();
        while let Some((order, &index)) =
            pending.next_if(|(_, index)| lines[**index as usize].top <= y)
        {
            let line = lines[index as usize];
            soonest_end = soonest_end.min(line.bottom);
            active.push(Crossing {
                line,
                order,
                upper: 0.0,
                lower: 0.0,
            });
        }
        let below = y + 0.25;
        for crossing in &mut active {
            let line = &crossing.line;
            crossing.upper = line.x + line.slope * (y - line.top);
            crossing.lower = line.x + line.slope * (below - line.top);
        }
        let compare = |a: &Crossing, b: &Crossing| {
            (a.upper + a.lower)
                .total_cmp(&(b.upper + b.lower))
                .then(a.order.cmp(&b.order))
        };
        if active.len() - before > FEW {
            active.sort_unstable_by(compare);
        } else {
            for index in 1..active.len() {
                let mut at = index;
                while at > 0 && compare(&active[at - 1], &active[at]).is_gt() {
                    active.swap(at - 1, at);
                    at -= 1;
                }
            }
        }
        let mut winding = 0;
        for crossing in &active {
            let was = inside(winding);
            winding += crossing.line.winding;
            match (was, inside(winding)) {
                (false, true) => emit(((crossing.upper, y), (crossing.lower, below))),
                (true, false) => emit(((crossing.lower, below), (crossing.upper, y))),
                _ => {}
            }
        }
        y = below;
    }
}

// subpaths in user space as point lists, each flagged when it closes; curves are cut into
// steps fine enough for the device scale of `matrix`
pub(crate) fn flatten(path: &[Segment], matrix: Affine) -> Vec<(Vec<Point>, bool)> {
    let mut subpaths = Vec::new();
    let mut points: Vec<Point> = Vec::new();
    for segment in path {
        match *segment {
            Segment::Move(point) => {
                if points.len() > 1 {
                    subpaths.push((std::mem::take(&mut points), false));
                }
                points.clear();
                points.push(point);
            }
            Segment::Line(point) => points.push(point),
            Segment::Cubic(first, second, end) => {
                let from = points.last().copied().unwrap_or(first);
                let device = [from, first, second, end].map(|point| map(matrix, point));
                let bend = |a: Point, b: Point, c: Point| {
                    (a.0 - 2.0 * b.0 + c.0).hypot(a.1 - 2.0 * b.1 + c.1)
                };
                let deviation = bend(device[0], device[1], device[2])
                    .max(bend(device[1], device[2], device[3]));
                let steps = (0.75 * deviation / TOLERANCE)
                    .sqrt()
                    .ceil()
                    .clamp(1.0, MAX_CURVE_STEPS);
                let steps = if steps.is_finite() { steps as usize } else { 1 };
                for step in 1..=steps {
                    let t = step as f32 / steps as f32;
                    let u = 1.0 - t;
                    let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
                    points.push((
                        a * from.0 + b * first.0 + c * second.0 + d * end.0,
                        a * from.1 + b * first.1 + c * second.1 + d * end.1,
                    ));
                }
            }
            Segment::Close => {
                if !points.is_empty() {
                    subpaths.push((std::mem::take(&mut points), true));
                }
            }
        }
    }
    if points.len() > 1 {
        subpaths.push((points, false));
    }
    subpaths
}

fn unit(from: Point, to: Point) -> Point {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let length = dx.hypot(dy);
    (dx / length, dy / length)
}

// the corners of a round join or cap around its centre
fn disc(radius: f32, steps: usize) -> Vec<Point> {
    (0..steps)
        .map(|step| {
            let angle = step as f32 * std::f32::consts::TAU / steps as f32;
            (radius * angle.cos(), radius * angle.sin())
        })
        .collect()
}

fn emit_disc(center: Point, disc: &[Point], emit: &mut impl FnMut(&[Point])) {
    let corners = disc
        .iter()
        .map(|corner| (center.0 + corner.0, center.1 + corner.1));
    emit(&corners.collect::<Vec<_>>());
}

// the stroke outline as polygons whose union is the stroked area: a quad per edge, plus
// joins and caps
fn stroke_polygons(
    points: &[Point],
    closed: bool,
    stroke: &Stroke,
    disc: &[Point],
    emit: &mut impl FnMut(&[Point]),
) {
    let half = stroke.width / 2.0;
    let mut points = points.to_vec();
    points.dedup_by(|a, b| (a.0 - b.0).hypot(a.1 - b.1) < 1e-6);
    if closed && points.len() > 1 && points.first() == points.last() {
        points.pop();
    }
    // a zero length subpath shows only its caps
    if let &[point] = points.as_slice() {
        match stroke.cap {
            LineCap::Butt => {}
            LineCap::Round => emit_disc(point, disc, emit),
            LineCap::Square => emit(&[
                (point.0 - half, point.1 - half),
                (point.0 + half, point.1 - half),
                (point.0 + half, point.1 + half),
                (point.0 - half, point.1 + half),
            ]),
        }
        return;
    }
    if points.len() < 2 {
        return;
    }
    let count = points.len();
    let edges = if closed { count } else { count - 1 };
    for index in 0..edges {
        let (from, to) = (points[index], points[(index + 1) % count]);
        let direction = unit(from, to);
        let normal = (-direction.1 * half, direction.0 * half);
        emit(&[
            (from.0 + normal.0, from.1 + normal.1),
            (to.0 + normal.0, to.1 + normal.1),
            (to.0 - normal.0, to.1 - normal.1),
            (from.0 - normal.0, from.1 - normal.1),
        ]);
    }
    let joints = if closed { 0..count } else { 1..count - 1 };
    for index in joints {
        let vertex = points[index];
        let before = points[(index + count - 1) % count];
        let after = points[(index + 1) % count];
        join(
            vertex,
            unit(before, vertex),
            unit(vertex, after),
            stroke,
            disc,
            emit,
        );
    }
    if !closed {
        let start = unit(points[1], points[0]);
        let end = unit(points[count - 2], points[count - 1]);
        cap(points[0], start, stroke, disc, emit);
        cap(points[count - 1], end, stroke, disc, emit);
    }
}

fn join(
    vertex: Point,
    incoming: Point,
    outgoing: Point,
    stroke: &Stroke,
    disc: &[Point],
    emit: &mut impl FnMut(&[Point]),
) {
    let half = stroke.width / 2.0;
    let cross = incoming.0 * outgoing.1 - incoming.1 * outgoing.0;
    let dot = incoming.0 * outgoing.0 + incoming.1 * outgoing.1;
    if cross.abs() < 1e-6 && dot > 0.0 {
        return;
    }
    if stroke.join == LineJoin::Round {
        emit_disc(vertex, disc, emit);
        return;
    }
    // the outer corner lies on the side the path turns away from
    let side = if cross > 0.0 { -half } else { half };
    let first = (vertex.0 - incoming.1 * side, vertex.1 + incoming.0 * side);
    let second = (vertex.0 - outgoing.1 * side, vertex.1 + outgoing.0 * side);
    let ratio = 1.0 / ((1.0 + dot) / 2.0).sqrt();
    if stroke.join == LineJoin::Miter && ratio <= stroke.miter_limit {
        let bisector = unit(
            vertex,
            ((first.0 + second.0) / 2.0, (first.1 + second.1) / 2.0),
        );
        let tip = (
            vertex.0 + bisector.0 * half * ratio,
            vertex.1 + bisector.1 * half * ratio,
        );
        emit(&[vertex, first, tip, second]);
    } else {
        emit(&[vertex, first, second]);
    }
}

fn cap(
    point: Point,
    direction: Point,
    stroke: &Stroke,
    disc: &[Point],
    emit: &mut impl FnMut(&[Point]),
) {
    let half = stroke.width / 2.0;
    match stroke.cap {
        LineCap::Butt => {}
        LineCap::Round => emit_disc(point, disc, emit),
        LineCap::Square => {
            let normal = (-direction.1 * half, direction.0 * half);
            let reach = (direction.0 * half, direction.1 * half);
            emit(&[
                (point.0 + normal.0, point.1 + normal.1),
                (point.0 + normal.0 + reach.0, point.1 + normal.1 + reach.1),
                (point.0 - normal.0 + reach.0, point.1 - normal.1 + reach.1),
                (point.0 - normal.0, point.1 - normal.1),
            ]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Segment::{Close, Cubic, Line, Move};

    fn near(actual: Point, expected: Point) -> bool {
        (actual.0 - expected.0).abs() < 1e-3 && (actual.1 - expected.1).abs() < 1e-3
    }

    fn end_of(segment: Segment) -> Point {
        match segment {
            Move(point) | Line(point) | Cubic(_, _, point) => point,
            Close => panic!("a close has no end point"),
        }
    }

    #[test]
    fn text_keeps_non_breaking_and_typographic_spaces_at_the_edges() {
        let doc = Document::parse(
            "<svg><text id='t'> \t\u{a0}  \n</text><text id='n'>  a \n b\u{2003}\t </text></svg>",
        )
        .unwrap();
        let label = |id| svg_text_content(&doc, doc.find_element_by_id(id).unwrap(), false, true);
        assert_eq!(label("t"), "\u{a0}");
        assert_eq!(label("n"), "a b\u{2003}");
    }

    #[test]
    fn a_filter_keeps_only_the_results_that_are_read_again() {
        let step = |input: Option<&str>, result: Option<&str>| FilterPrimitive {
            input: input.map(str::to_string),
            result: result.map(str::to_string),
            color_interpolation: ColorInterpolation::SRgb,
            subregion: None,
            op: FilterOp::Offset { dx: 0.0, dy: 0.0 },
        };
        let steps = [
            step(None, Some("a")),
            step(None, Some("b")),
            step(Some("a"), Some("a")),
            step(Some("a"), None),
            step(None, Some("c")),
        ];
        let last: Vec<_> = (0..steps.len()).map(|at| last_reader(&steps, at)).collect();
        assert_eq!(last, [Some(2), None, Some(3), None, None]);

        let picture = |steps: &str| {
            let svg = format!(
                "<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'>\
                 <filter id='f' x='0' y='0' width='1' height='1'>{steps}</filter>\
                 <rect width='4' height='4' filter='url(#f)'/></svg>"
            );
            let (_, _, rgba) = crate::decode_rgba(svg.as_bytes()).expect("picture");
            <[u8; 4]>::try_from(&rgba[..4]).unwrap()
        };
        let red = "<feFlood flood-color='red' result='kept'/>";
        let blue = "<feFlood flood-color='blue' result='unread'/>";
        assert_eq!(
            picture(&format!("{red}{blue}<feOffset in='kept'/>")),
            [255, 0, 0, 255]
        );
        assert_eq!(picture(&format!("{red}{blue}")), [0, 0, 255, 255]);
        let many = red.repeat(MAX_FILTER_PRIMITIVES);
        assert_eq!(picture(&format!("{many}{blue}")), [255, 0, 0, 255]);
    }

    #[test]
    fn path_data_takes_compact_numbers_implicit_commands_and_relative_steps() {
        assert_eq!(
            parse_path("M.5.5l9 9M9.5.5l-9 9"),
            vec![
                Move((0.5, 0.5)),
                Line((9.5, 9.5)),
                Move((9.5, 0.5)),
                Line((0.5, 9.5))
            ]
        );
        assert_eq!(
            parse_path("M1-2 3-4 2e1.5m1 1 1 1"),
            vec![
                Move((1.0, -2.0)),
                Line((3.0, -4.0)),
                Line((20.0, 0.5)),
                Move((21.0, 1.5)),
                Line((22.0, 2.5))
            ]
        );
        assert_eq!(
            parse_path("M2.5 2.5V.5h7v7h-2M.5 2.5h7v7h-7z"),
            vec![
                Move((2.5, 2.5)),
                Line((2.5, 0.5)),
                Line((9.5, 0.5)),
                Line((9.5, 7.5)),
                Line((7.5, 7.5)),
                Move((0.5, 2.5)),
                Line((7.5, 2.5)),
                Line((7.5, 9.5)),
                Line((0.5, 9.5)),
                Close
            ]
        );
    }

    #[test]
    fn path_data_stops_at_the_first_error_and_reopens_after_close() {
        assert_eq!(parse_path("M0 0L1"), vec![Move((0.0, 0.0))]);
        assert!(parse_path("L1 1").is_empty());
        assert_eq!(
            parse_path("M0 0L1 1 x 2 2"),
            vec![Move((0.0, 0.0)), Line((1.0, 1.0))]
        );
        assert_eq!(
            parse_path("M1 1h2z l1 1"),
            vec![
                Move((1.0, 1.0)),
                Line((3.0, 1.0)),
                Close,
                Move((1.0, 1.0)),
                Line((2.0, 2.0))
            ]
        );
    }

    #[test]
    fn smooth_curves_reflect_the_previous_control_point() {
        let cubic = parse_path("M0 0C1 0 2 1 3 3S5 6 6 6");
        assert_eq!(cubic[2], Cubic((4.0, 5.0), (5.0, 6.0), (6.0, 6.0)));
        let quadratic = parse_path("M0 0Q3 3 6 0T12 0");
        let Cubic(first, second, end) = quadratic[2] else {
            panic!("a quadratic becomes a cubic");
        };
        assert!(near(first, (8.0, -2.0)));
        assert!(near(second, (10.0, -2.0)));
        assert_eq!(end, (12.0, 0.0));
    }

    #[test]
    fn arcs_follow_the_flags_and_grow_radii_that_cannot_reach() {
        let half_turn = parse_path("M0 0A5 5 0 0 1 10 0");
        assert_eq!(half_turn.len(), 3);
        assert!(near(end_of(half_turn[1]), (5.0, -5.0)));
        assert_eq!(end_of(half_turn[2]), (10.0, 0.0));
        let scaled = parse_path("M0 0a1 1 0 0010 0");
        assert_eq!(scaled.len(), 3);
        assert!(near(end_of(scaled[1]), (5.0, 5.0)));
        let large = parse_path("M0 0A5 5 0 1 1 5 5");
        assert_eq!(large.len(), 4, "three quarters of a turn");
        assert!(near(end_of(large[1]), (5.0, -5.0)));
        assert!(near(end_of(large[2]), (10.0, 0.0)));
        assert_eq!(end_of(large[3]), (5.0, 5.0));
        assert_eq!(parse_path("M1 1A0 3 0 0 0 4 4")[1], Line((4.0, 4.0)));
        assert_eq!(parse_path("M1 1A3 3 0 0 0 1 1").len(), 1);
        let rotated = parse_path("M0 0A10 5 90 0 1 0 20");
        assert!(near(end_of(rotated[1]), (5.0, 10.0)));
    }

    #[test]
    fn view_boxes_align_meet_slice_and_stretch() {
        let view = (0.0, 0.0, 16.0, 16.0);
        assert_eq!(fit(view, (32.0, 16.0), ""), [1.0, 0.0, 0.0, 1.0, 8.0, 0.0]);
        assert_eq!(
            fit(view, (32.0, 16.0), "xMaxYMin meet"),
            [1.0, 0.0, 0.0, 1.0, 16.0, 0.0]
        );
        assert_eq!(
            fit(view, (16.0, 8.0), "xMinYMax slice"),
            [1.0, 0.0, 0.0, 1.0, 0.0, -8.0]
        );
        assert_eq!(
            fit((2.0, 4.0, 8.0, 8.0), (16.0, 8.0), "none"),
            [2.0, 0.0, 0.0, 1.0, -4.0, -4.0]
        );
        assert_eq!(
            fit(view, (32.0, 16.0), "defer xMinYMin"),
            [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
        );
        assert_eq!(
            fit(view, (32.0, 16.0), "bogus slice"),
            fit(view, (32.0, 16.0), "")
        );
    }

    #[test]
    fn transform_attributes_compose_left_to_right() {
        let matrix = parse_transform("translate(10 0) scale(2), rotate(90 1 1)")
            .expect("transform should parse");
        assert!(near(map(matrix, (1.0, 1.0)), (12.0, 2.0)));
        assert!(near(map(matrix, (2.0, 1.0)), (12.0, 4.0)));
        let skew = parse_transform("skewX(45)").expect("skew should parse");
        assert!(near(map(skew, (0.0, 2.0)), (2.0, 2.0)));
        assert!(parse_transform("translate(1 2").is_none());
        assert!(parse_transform("spin(4)").is_none());
    }
    #[test]
    fn overlapping_pieces_cover_once_on_quarter_snapped_rows() {
        let coverage = |polygons: &[&[Point]], width: usize, height: usize| {
            let mut edges = Vec::new();
            for polygon in polygons {
                crate::font::push_polygon(&mut edges, polygon);
            }
            let spans = span_edges(&edges, (0.0, height as f32), false);
            crate::font::coverage_grid(&spans, (0.0, 0.0), width, height, false)
        };
        let half: &[Point] = &[(0.5, 0.0), (1.5, 0.0), (1.5, 1.0), (0.5, 1.0)];
        assert_eq!(coverage(&[half, half], 2, 1), vec![128, 128]);
        let band: &[Point] = &[(0.0, 0.85), (1.0, 0.85), (1.0, 2.15), (0.0, 2.15)];
        assert_eq!(coverage(&[band], 1, 3), vec![64, 255, 64]);
    }

    #[test]
    fn parses_url_refs_dasharrays_and_gradient_spread_methods() {
        let id = parse_url_ref("url(#MyGrad)").expect("unquoted url ref");
        assert_eq!(ref_name(id).as_deref(), Some("MyGrad"));
        assert_eq!(parse_url_ref("url('#MyGrad')"), Some(id));
        assert_eq!(parse_url_ref("url(\"#MyGrad\")"), Some(id));
        assert_eq!(parse_url_ref("url(image.png)"), None);
        assert_eq!(parse_url_ref("url(#MyGrad) red"), None);

        // odd-length stroke-dasharray doubles per svg 2
        let odd = parse_dasharray("5, 2, 1").expect("odd dasharray");
        assert_eq!(
            dash_values(odd).as_deref(),
            Some(&[5.0, 2.0, 1.0, 5.0, 2.0, 1.0][..])
        );
        assert_eq!(parse_dasharray("none"), Some(0));
        assert_eq!(parse_dasharray("-4 4"), None);

        let grad = ResolvedGradient {
            kind: GradientKind::Linear {
                x1: 0.0,
                y1: 0.0,
                x2: 10.0,
                y2: 0.0,
            },
            to_user: IDENTITY,
            spread: SpreadMethod::Reflect,
            stops: vec![
                (0.0, Color::opaque(255, 0, 0)),
                (1.0, Color::opaque(0, 0, 255)),
            ],
            opacity: 1.0,
        };
        // at x = 15 (t = 1.55), reflect maps 1.55 -> 0.45 (midpoint blend)
        let reflected = sample_gradient(&grad, IDENTITY, 15, 0);
        assert!(reflected.red > 100 && reflected.blue > 100, "{reflected:?}");
        // at x = 19 (t = 1.95), reflect maps back near red
        let back_red = sample_gradient(&grad, IDENTITY, 19, 0);
        assert!(back_red.red > 220 && back_red.blue < 35, "{back_red:?}");
    }

    #[test]
    fn dashed_handles_consecutive_zeros_and_tiny_dash_on_huge_segment() {
        let pieces = dashed(
            &[(0.0, 0.0), (20.0, 0.0)],
            false,
            &[0.0, 0.0, 5.0, 5.0],
            0.0,
        );
        assert_eq!(pieces.len(), 2, "0 0 5 5 should draw two 5px dashes");
        assert!((pieces[0][0].0 - 0.0).abs() < 1e-4 && (pieces[0][1].0 - 5.0).abs() < 1e-4);
        assert!((pieces[1][0].0 - 10.0).abs() < 1e-4 && (pieces[1][1].0 - 15.0).abs() < 1e-4);

        // tiny dash on a huge segment terminates without spinning or oom
        let huge = dashed(&[(0.0, 0.0), (1e12, 0.0)], false, &[1.0, 1.0], 0.0);
        assert!(!huge.is_empty() && huge.len() <= 16_384);
    }

    #[test]
    fn object_bbox_region_keeps_axis_aligned_lines_visible_and_caps_layer_depth() {
        let mut el = Element::new("filter");
        el.attrs.insert("id".to_string(), "f".to_string());
        let frame = Frame {
            transform: IDENTITY,
            size: (100.0, 100.0),
            depth: 0,
        };
        let (ext, _) = parse_box_region(
            &el,
            "filterUnits",
            frame,
            Some([10.0, 20.0, 90.0, 20.0]),
            16.0,
        )
        .expect("degenerate y bbox should still return a region");
        assert!(ext[0] < 10.0 && ext[2] > 90.0);
        assert!(ext[1].is_infinite() && ext[1].is_sign_negative());
        assert!(ext[3].is_infinite() && ext[3].is_sign_positive());

        // deeply nested clips/masks/filters terminate and still paint leaf shapes at MAX_LAYERS
        let leaf = Item::Shape(Shape {
            label: None,
            path: Rc::from([
                Segment::Move((2.0, 2.0)),
                Segment::Line((8.0, 2.0)),
                Segment::Line((8.0, 8.0)),
                Segment::Line((2.0, 8.0)),
                Segment::Close,
            ]),
            transform: IDENTITY,
            fill: Some((FillPaint::Solid(Color::opaque(255, 0, 0)), false)),
            stroke: None,
        });
        let mut wrapped = vec![leaf];
        for _ in 0..8 {
            wrapped = vec![Item::Filter {
                primitives: Vec::new(),
                region: None,
                user_to_scene: IDENTITY,
                children: wrapped,
            }];
        }
        let mut image = Image::new(10, 10);
        paint_items(&wrapped, &mut image, IDENTITY, 1.0, 0);
        let px = image.pixels[5 * 10 + 5];
        assert_eq!(px, Color::opaque(255, 0, 0));
    }
}
