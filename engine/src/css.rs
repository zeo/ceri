use crate::border::{BorderSide, BorderStyle, CornerLengths, OutlineStyle, SQUARE_CORNERS};
use crate::dom::{Document, Element, Namespace, NodeId};
use crate::grid::{Areas, GridLine, GridPlacement, Tracks, parse_line, parse_placement};
use crate::hashing::HashMap;
use crate::media::{ContainerQuery, MediaQueryList};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Display {
    Block,
    Flex,
    Grid,
    Inline,
    // laid out as a block, then placed on the line like a word
    InlineBlock,
    // a flex or grid container that sits on the line like an inline-block
    InlineFlex,
    InlineGrid,
    // a block that contains its floats
    FlowRoot,
    // a block with a marker before its first line
    ListItem,
    Table,
    InlineTable,
    TableRowGroup,
    TableHeaderGroup,
    TableFooterGroup,
    TableRow,
    TableCell,
    TableCaption,
    TableColumn,
    TableColumnGroup,
    None,
}

impl Display {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::Flex => "flex",
            Self::Grid => "grid",
            Self::Inline => "inline",
            Self::InlineBlock => "inline-block",
            Self::InlineFlex => "inline-flex",
            Self::InlineGrid => "inline-grid",
            Self::FlowRoot => "flow-root",
            Self::ListItem => "list-item",
            Self::Table => "table",
            Self::InlineTable => "inline-table",
            Self::TableRowGroup => "table-row-group",
            Self::TableHeaderGroup => "table-header-group",
            Self::TableFooterGroup => "table-footer-group",
            Self::TableRow => "table-row",
            Self::TableCell => "table-cell",
            Self::TableCaption => "table-caption",
            Self::TableColumn => "table-column",
            Self::TableColumnGroup => "table-column-group",
            Self::None => "none",
        }
    }

    // boxes that sit on a line like a word, rather than stacking as blocks
    pub(crate) fn is_inline_level(self) -> bool {
        matches!(
            self,
            Self::Inline
                | Self::InlineBlock
                | Self::InlineFlex
                | Self::InlineGrid
                | Self::InlineTable
        )
    }
}

// lines drawn through text, which an element's descendants draw too, and the text's shadow
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TextDecoration {
    pub(crate) underline: bool,
    pub(crate) overline: bool,
    pub(crate) line_through: bool,
    pub(crate) style: DecorationStyle,
    // none follows the text's color
    pub(crate) color: Option<Color>,
    pub(crate) thickness: Option<f32>,
    pub(crate) shadows: TextShadowList,
    pub(crate) stroke: TextStroke,
}

impl TextDecoration {
    pub(crate) fn has_lines(&self) -> bool {
        self.underline || self.overline || self.line_through
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DecorationStyle {
    #[default]
    Solid,
    Double,
    Dotted,
    Dashed,
    Wavy,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextShadow {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) blur: f32,
    // none follows the element's currentcolor at paint time
    pub(crate) color: Option<Color>,
}

// interned handle to a comma-separated text-shadow list (0 = none)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct TextShadowList(u32);

type TextShadowKey = Vec<(u32, u32, u32, Option<[u8; 4]>)>;

#[derive(Default)]
struct TextShadowTable {
    entries: Vec<Rc<[TextShadow]>>,
    index: HashMap<TextShadowKey, u32>,
}

thread_local! {
    static TEXT_SHADOW_LISTS: RefCell<TextShadowTable> = RefCell::new(TextShadowTable::default());
}

impl TextShadowList {
    #[inline]
    pub(crate) fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(crate) fn intern(shadows: Vec<TextShadow>) -> Self {
        if shadows.is_empty() {
            return Self(0);
        }
        let key: TextShadowKey = shadows
            .iter()
            .map(|s| {
                (
                    if s.x == 0.0 { 0 } else { s.x.to_bits() },
                    if s.y == 0.0 { 0 } else { s.y.to_bits() },
                    if s.blur == 0.0 { 0 } else { s.blur.to_bits() },
                    s.color.map(|c| [c.red, c.green, c.blue, c.alpha]),
                )
            })
            .collect();
        TEXT_SHADOW_LISTS.with(|cell| {
            let mut table = cell.borrow_mut();
            if let Some(&id) = table.index.get(&key) {
                return Self(id);
            }
            let id = (table.entries.len() + 1) as u32;
            table.entries.push(Rc::from(shadows));
            table.index.insert(key, id);
            Self(id)
        })
    }

    pub(crate) fn list(self) -> Rc<[TextShadow]> {
        if self.0 == 0 {
            return Rc::from([]);
        }
        TEXT_SHADOW_LISTS.with(|cell| {
            cell.borrow()
                .entries
                .get(self.0 as usize - 1)
                .cloned()
                .unwrap_or_else(|| Rc::from([]))
        })
    }

    pub(crate) fn with_slice<R>(self, f: impl FnOnce(&[TextShadow]) -> R) -> R {
        if self.0 == 0 {
            return f(&[]);
        }
        TEXT_SHADOW_LISTS.with(|cell| {
            let table = cell.borrow();
            match table.entries.get(self.0 as usize - 1) {
                Some(list) => f(list),
                None => f(&[]),
            }
        })
    }
}

// -webkit-text-stroke, drawn along each glyph's outline over its fill
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TextStroke {
    pub(crate) width: f32,
    // none follows the text's color
    pub(crate) color: Option<Color>,
}

fn parse_stroke_width(value: &str) -> Option<f32> {
    match value.trim().to_ascii_lowercase().as_str() {
        "thin" => Some(1.0),
        "medium" => Some(3.0),
        "thick" => Some(5.0),
        other => parse_length(other)?
            .resolve(0.0, 16.0)
            .map(|width| width.max(0.0)),
    }
}

fn parse_stroke_color(value: &str) -> Option<Option<Color>> {
    if value.trim().eq_ignore_ascii_case("currentcolor") {
        return Some(None);
    }
    parse_color(value).map(Some)
}

fn apply_text_stroke(stroke: &mut TextStroke, value: &str) {
    let mut parsed = TextStroke::default();
    for word in split_words(value) {
        if let Some(width) = parse_stroke_width(word) {
            parsed.width = width;
        } else if let Some(color) = parse_stroke_color(word) {
            parsed.color = color;
        } else {
            return;
        }
    }
    *stroke = parsed;
}

// the decoration keywords of text-decoration and its longhands, added to what the element
// already draws, since an element cannot take back a line its ancestor draws
fn apply_decoration(
    decoration: &mut TextDecoration,
    value: &str,
    color: &dyn Fn(&str) -> Option<Color>,
) {
    for word in split_words(value) {
        match word.to_ascii_lowercase().as_str() {
            "underline" => decoration.underline = true,
            "overline" => decoration.overline = true,
            "line-through" => decoration.line_through = true,
            "none" | "auto" | "from-font" => {}
            "solid" => decoration.style = DecorationStyle::Solid,
            "double" => decoration.style = DecorationStyle::Double,
            "dotted" => decoration.style = DecorationStyle::Dotted,
            "dashed" => decoration.style = DecorationStyle::Dashed,
            "wavy" => decoration.style = DecorationStyle::Wavy,
            other => {
                if let Some(parsed) = color(other) {
                    decoration.color = Some(parsed);
                } else if let Some(thickness) =
                    parse_length(other).and_then(|length| length.resolve(0.0, 16.0))
                {
                    decoration.thickness = Some(thickness.max(0.0));
                }
            }
        }
    }
}

// parses a comma-separated text-shadow list per css text decoration 3: offsets, optional
// non-negative blur, and optional color (none = currentcolor) in front or back
fn parse_text_shadows(value: &str) -> Option<TextShadowList> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(TextShadowList::default());
    }
    let mut shadows = Vec::new();
    for part in split_top_level(trimmed) {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        let mut lengths = Vec::new();
        let mut shadow_color: Option<Option<Color>> = None;
        let mut saw_length = false;
        let mut color_after_length = false;
        for word in split_words(part) {
            if word.eq_ignore_ascii_case("inset") {
                return None;
            }
            if let Some(length) = parse_length(word) {
                if color_after_length || length == Length::Auto || length.has_percent() {
                    return None;
                }
                let px = length.resolve(0.0, 16.0)?;
                lengths.push(px);
                saw_length = true;
            } else {
                if shadow_color.is_some() {
                    return None;
                }
                let parsed = if word.eq_ignore_ascii_case("currentcolor") {
                    None
                } else {
                    Some(parse_color(word)?)
                };
                shadow_color = Some(parsed);
                if saw_length {
                    color_after_length = true;
                }
            }
        }
        if !(2..=3).contains(&lengths.len()) {
            return None;
        }
        let blur = lengths.get(2).copied().unwrap_or(0.0);
        if blur < 0.0 {
            return None;
        }
        shadows.push(TextShadow {
            x: lengths[0],
            y: lengths[1],
            blur,
            color: shadow_color.flatten(),
        });
    }
    (!shadows.is_empty()).then(|| TextShadowList::intern(shadows))
}

// how white space in text is kept (white-space-collapse)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpaceCollapse {
    Collapse,
    // spaces and newlines stay
    Preserve,
    // spaces collapse, newlines stay
    PreserveBreaks,
    // spaces stay and each may start a new line
    BreakSpaces,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OverflowWrap {
    Normal,
    // a word too long for its line breaks anywhere, and its pieces count toward min-content
    Anywhere,
    // as anywhere, but the word's full width still counts toward min-content
    BreakWord,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum TextWrapStyle {
    #[default]
    Auto = 0,
    Balance = 1,
    Pretty = 2,
    Stable = 3,
}

impl TextWrapStyle {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "balance" => Some(Self::Balance),
            "pretty" => Some(Self::Pretty),
            "stable" => Some(Self::Stable),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Hyphens {
    None = 0,
    #[default]
    Manual = 1,
    Auto = 2,
}

impl Hyphens {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "manual" => Some(Self::Manual),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

fn parse_text_wrap_shorthand(value: &str) -> Option<(bool, TextWrapStyle)> {
    let mut mode: Option<bool> = None;
    let mut style: Option<TextWrapStyle> = None;
    let mut count = 0usize;
    for token in value.split_ascii_whitespace() {
        count += 1;
        if count > 2 {
            return None;
        }
        match token.to_ascii_lowercase().as_str() {
            "wrap" if mode.is_none() => mode = Some(true),
            "nowrap" if mode.is_none() => mode = Some(false),
            "auto" if style.is_none() => style = Some(TextWrapStyle::Auto),
            "balance" if style.is_none() => style = Some(TextWrapStyle::Balance),
            "pretty" if style.is_none() => style = Some(TextWrapStyle::Pretty),
            "stable" if style.is_none() => style = Some(TextWrapStyle::Stable),
            _ => return None,
        }
    }
    if count == 0 {
        return None;
    }
    Some((mode.unwrap_or(true), style.unwrap_or(TextWrapStyle::Auto)))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum VerticalAlign {
    Baseline,
    Top,
    Middle,
    Bottom,
    TextTop,
    TextBottom,
    Sub,
    Super,
    // a raise above the parent's baseline, percentages of the box's own line height
    Raise(Length),
}

#[derive(Default)]
struct CssStringInterner {
    entries: Vec<String>,
    index: HashMap<String, u32>,
}

thread_local! {
    static CSS_STRINGS: RefCell<CssStringInterner> = RefCell::new(CssStringInterner::default());
}

pub(crate) fn intern_css_string(text: &str) -> u32 {
    CSS_STRINGS.with(|table| {
        let mut table = table.borrow_mut();
        if let Some(&id) = table.index.get(text) {
            return id;
        }
        let id = table.entries.len() as u32 + 1;
        table.entries.push(text.to_string());
        table.index.insert(text.to_string(), id);
        id
    })
}

pub(crate) fn css_string(id: u32) -> Option<String> {
    if id == 0 {
        return None;
    }
    CSS_STRINGS.with(|table| table.borrow().entries.get(id as usize - 1).cloned())
}

// unescapes a quoted css string including hex codepoint escapes per css syntax level 3
fn parse_css_string(token: &str) -> Option<String> {
    let token = token.trim();
    let quote = token.as_bytes().first().copied()?;
    if (quote != b'"' && quote != b'\'')
        || token.len() < 2
        || token.as_bytes().last().copied() != Some(quote)
    {
        return None;
    }
    let inner = &token[1..token.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(&next) = chars.peek() else {
            break;
        };
        if next.is_ascii_hexdigit() {
            let mut value = 0u32;
            let mut digits = 0usize;
            while digits < 6 {
                let Some(&d) = chars.peek() else { break };
                let Some(hex) = d.to_digit(16) else { break };
                value = (value << 4) | hex;
                chars.next();
                digits += 1;
            }
            if let Some(&ws) = chars.peek()
                && ws.is_ascii_whitespace()
            {
                chars.next();
            }
            let decoded = char::from_u32(value).unwrap_or('\u{FFFD}');
            out.push(if value == 0 { '\u{FFFD}' } else { decoded });
        } else {
            chars.next();
            if next != '\n' {
                out.push(next);
            }
        }
    }
    Some(out)
}

// splits a css value into top-level tokens without breaking quoted strings or parenthesized args
fn split_css_tokens(value: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let mut depth = 0usize;
        let mut quote: Option<u8> = None;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            match b {
                b'"' | b'\'' => quote = Some(b),
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                _ if b.is_ascii_whitespace() && depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
        tokens.push(&value[start..i]);
    }
    tokens
}

fn is_valid_custom_ident(token: &str) -> bool {
    let token = token.trim();
    if token.is_empty()
        || token.contains(['(', ')', '"', '\'', ',', ';', ':'])
        || token.chars().any(char::is_whitespace)
    {
        return false;
    }
    let lower = token.to_ascii_lowercase();
    !matches!(
        lower.as_str(),
        "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ListStyleType {
    None,
    Disc,
    Circle,
    Square,
    DisclosureOpen,
    DisclosureClosed,
    Decimal,
    DecimalLeadingZero,
    LowerAlpha,
    UpperAlpha,
    LowerRoman,
    UpperRoman,
    LowerGreek,
    Georgian,
    Armenian,
    LowerArmenian,
    Hebrew,
    CjkDecimal,
    Custom(u32),
    Literal(u32),
}

impl ListStyleType {
    #[inline]
    fn hash_key(self) -> u64 {
        match self {
            Self::None => 0,
            Self::Disc => 1,
            Self::Circle => 2,
            Self::Square => 3,
            Self::DisclosureOpen => 4,
            Self::DisclosureClosed => 5,
            Self::Decimal => 6,
            Self::DecimalLeadingZero => 7,
            Self::LowerAlpha => 8,
            Self::UpperAlpha => 9,
            Self::LowerRoman => 10,
            Self::UpperRoman => 11,
            Self::LowerGreek => 12,
            Self::Georgian => 13,
            Self::Armenian => 14,
            Self::LowerArmenian => 15,
            Self::Hebrew => 16,
            Self::CjkDecimal => 17,
            Self::Custom(id) => (18 << 32) | u64::from(id),
            Self::Literal(id) => (19 << 32) | u64::from(id),
        }
    }

    pub(crate) fn builtin_name(self) -> Option<&'static str> {
        Some(match self {
            Self::None => "none",
            Self::Disc => "disc",
            Self::Circle => "circle",
            Self::Square => "square",
            Self::DisclosureOpen => "disclosure-open",
            Self::DisclosureClosed => "disclosure-closed",
            Self::Decimal => "decimal",
            Self::DecimalLeadingZero => "decimal-leading-zero",
            Self::LowerAlpha => "lower-alpha",
            Self::UpperAlpha => "upper-alpha",
            Self::LowerRoman => "lower-roman",
            Self::UpperRoman => "upper-roman",
            Self::LowerGreek => "lower-greek",
            Self::Georgian => "georgian",
            Self::Armenian => "armenian",
            Self::LowerArmenian => "lower-armenian",
            Self::Hebrew => "hebrew",
            Self::CjkDecimal => "cjk-decimal",
            Self::Custom(_) | Self::Literal(_) => return None,
        })
    }

    fn parse(word: &str) -> Option<Self> {
        let trimmed = word.trim();
        if let Some(literal) = parse_css_string(trimmed) {
            return Some(Self::Literal(intern_css_string(&literal)));
        }
        Some(match trimmed.to_ascii_lowercase().as_str() {
            "none" => Self::None,
            "disc" => Self::Disc,
            "circle" => Self::Circle,
            "square" => Self::Square,
            "disclosure-open" => Self::DisclosureOpen,
            "disclosure-closed" => Self::DisclosureClosed,
            "decimal" => Self::Decimal,
            "decimal-leading-zero" => Self::DecimalLeadingZero,
            "lower-alpha" | "lower-latin" => Self::LowerAlpha,
            "upper-alpha" | "upper-latin" => Self::UpperAlpha,
            "lower-roman" => Self::LowerRoman,
            "upper-roman" => Self::UpperRoman,
            "lower-greek" => Self::LowerGreek,
            "georgian" => Self::Georgian,
            "armenian" | "upper-armenian" => Self::Armenian,
            "lower-armenian" => Self::LowerArmenian,
            "hebrew" => Self::Hebrew,
            "cjk-decimal" => Self::CjkDecimal,
            other => {
                if matches!(other, "inside" | "outside") || !is_valid_custom_ident(trimmed) {
                    return None;
                }
                Self::Custom(intern_css_string(trimmed))
            }
        })
    }

    // the text a numbered marker shows, with its suffix; bullets are drawn as shapes
    pub(crate) fn marker_text(self, ordinal: i32) -> Option<String> {
        let body = match self {
            Self::None | Self::Disc | Self::Circle | Self::Square => return None,
            Self::Literal(id) => return css_string(id),
            Self::DisclosureOpen => return Some("\u{25BE}".to_string()),
            Self::DisclosureClosed => return Some("\u{25B8}".to_string()),
            Self::Custom(_) => ordinal.to_string(),
            _ => format_predefined_counter(self.builtin_name()?, ordinal, false)?,
        };
        Some(format!("{body}."))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WritingMode {
    #[default]
    HorizontalTb,
    VerticalRl,
    VerticalLr,
}

impl WritingMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "horizontal-tb" | "lr" | "lr-tb" | "rl" | "rl-tb" => Some(Self::HorizontalTb),
            "vertical-rl" | "tb" | "tb-rl" => Some(Self::VerticalRl),
            "vertical-lr" => Some(Self::VerticalLr),
            _ => None,
        }
    }

    pub const fn is_vertical(self) -> bool {
        !matches!(self, Self::HorizontalTb)
    }

    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::HorizontalTb)
    }

    pub const fn is_vertical_rl(self) -> bool {
        matches!(self, Self::VerticalRl)
    }

    pub const fn inline_start_side(self, rtl: bool) -> usize {
        match self {
            Self::HorizontalTb => {
                if rtl {
                    1
                } else {
                    3
                }
            }
            Self::VerticalRl | Self::VerticalLr => {
                if rtl {
                    2
                } else {
                    0
                }
            }
        }
    }

    pub const fn inline_end_side(self, rtl: bool) -> usize {
        match self {
            Self::HorizontalTb => {
                if rtl {
                    3
                } else {
                    1
                }
            }
            Self::VerticalRl | Self::VerticalLr => {
                if rtl {
                    0
                } else {
                    2
                }
            }
        }
    }

    pub const fn block_start_side(self) -> usize {
        match self {
            Self::HorizontalTb => 0,
            Self::VerticalRl => 1,
            Self::VerticalLr => 3,
        }
    }

    pub const fn block_end_side(self) -> usize {
        match self {
            Self::HorizontalTb => 2,
            Self::VerticalRl => 3,
            Self::VerticalLr => 1,
        }
    }

    // top-left=0, top-right=1, bottom-right=2, bottom-left=3
    pub const fn corner_index(self, rtl: bool, block_end: bool, inline_end: bool) -> usize {
        let block = if block_end {
            self.block_end_side()
        } else {
            self.block_start_side()
        };
        let inline = if inline_end {
            self.inline_end_side(rtl)
        } else {
            self.inline_start_side(rtl)
        };
        match (block, inline) {
            (0, 3) | (3, 0) => 0,
            (0, 1) | (1, 0) => 1,
            (2, 1) | (1, 2) => 2,
            _ => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextOrientation {
    #[default]
    Mixed,
    Upright,
    Sideways,
}

impl TextOrientation {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "mixed" => Some(Self::Mixed),
            "upright" => Some(Self::Upright),
            "sideways" | "sideways-right" => Some(Self::Sideways),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum UnicodeBidi {
    #[default]
    Normal,
    Embed,
    Isolate,
    BidiOverride,
    IsolateOverride,
    Plaintext,
}

impl UnicodeBidi {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "normal" => Some(Self::Normal),
            "embed" => Some(Self::Embed),
            "isolate" => Some(Self::Isolate),
            "bidi-override" => Some(Self::BidiOverride),
            "isolate-override" => Some(Self::IsolateOverride),
            "plaintext" => Some(Self::Plaintext),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Float {
    None,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Clear {
    None,
    Left,
    Right,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Position {
    Static,
    Relative,
    Sticky,
    Absolute,
    Fixed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Overlay {
    #[default]
    None,
    Auto,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TransitionBehavior {
    #[default]
    Normal,
    AllowDiscrete,
}

impl Position {
    pub(crate) fn is_out_of_flow(self) -> bool {
        matches!(self, Self::Absolute | Self::Fixed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScrollbarWidth {
    Auto,
    Thin,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Overflow {
    Visible,
    Hidden,
    // clips like hidden, but never scrolls, even from script
    Clip,
    Auto,
}

impl Overflow {
    fn parse(word: &str) -> Option<Self> {
        Some(match word.to_ascii_lowercase().as_str() {
            "visible" => Self::Visible,
            "hidden" => Self::Hidden,
            "clip" => Self::Clip,
            "auto" | "scroll" | "overlay" => Self::Auto,
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Hidden => "hidden",
            Self::Clip => "clip",
            Self::Auto => "auto",
        }
    }

    pub(crate) fn clips(self) -> bool {
        self != Self::Visible
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Visibility {
    Visible,
    Hidden,
    Collapse,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ContentVisibility {
    #[default]
    Visible,
    Hidden,
    Auto,
}

impl ContentVisibility {
    fn parse(word: &str) -> Option<Self> {
        Some(match word.trim().to_ascii_lowercase().as_str() {
            "visible" => Self::Visible,
            "hidden" => Self::Hidden,
            "auto" => Self::Auto,
            _ => return None,
        })
    }
}

// one axis of contain-intrinsic-size; auto length represents none
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ContainIntrinsic {
    pub(crate) auto: bool,
    pub(crate) length: Length,
}

impl Default for ContainIntrinsic {
    fn default() -> Self {
        Self {
            auto: false,
            length: Length::Auto,
        }
    }
}

// compact handle keeping contain-intrinsic-size pairs outside style
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ContainIntrinsicSize(std::num::NonZeroU32);

thread_local! {
    static CONTAIN_INTRINSIC_SIZES: RefCell<Vec<[ContainIntrinsic; 2]>> =
        const { RefCell::new(Vec::new()) };
}

impl ContainIntrinsicSize {
    fn intern(pair: [ContainIntrinsic; 2]) -> Option<Self> {
        if pair == [ContainIntrinsic::default(); 2] {
            return None;
        }
        CONTAIN_INTRINSIC_SIZES.with(|table| {
            let mut table = table.borrow_mut();
            if let Some(index) = table.iter().position(|existing| *existing == pair) {
                return std::num::NonZeroU32::new(index as u32 + 1).map(Self);
            }
            table.push(pair);
            std::num::NonZeroU32::new(table.len() as u32).map(Self)
        })
    }

    pub(crate) fn axes(self) -> [ContainIntrinsic; 2] {
        CONTAIN_INTRINSIC_SIZES.with(|table| {
            table
                .borrow()
                .get(self.0.get() as usize - 1)
                .copied()
                .unwrap_or_default()
        })
    }
}

fn parse_intrinsic_length(token: &str) -> Option<Length> {
    if token.eq_ignore_ascii_case("auto") {
        return None;
    }
    if token != "0" && token.parse::<f64>().is_ok() {
        return None;
    }
    let length = parse_length(token)?;
    if length == Length::Auto || length.has_percent() {
        return None;
    }
    // negative lengths are invalid for contain-intrinsic-*
    if length.resolve(0.0, 16.0).is_some_and(|value| value < 0.0) {
        return None;
    }
    Some(length)
}

fn parse_contain_intrinsic_axis(words: &[&str]) -> Option<(ContainIntrinsic, usize)> {
    let first = *words.first()?;
    if first.eq_ignore_ascii_case("none") {
        return Some((ContainIntrinsic::default(), 1));
    }
    if first.eq_ignore_ascii_case("auto") {
        let second = *words.get(1)?;
        if second.eq_ignore_ascii_case("none") {
            return Some((
                ContainIntrinsic {
                    auto: true,
                    length: Length::Auto,
                },
                2,
            ));
        }
        let length = parse_intrinsic_length(second)?;
        return Some((ContainIntrinsic { auto: true, length }, 2));
    }
    let length = parse_intrinsic_length(first)?;
    Some((
        ContainIntrinsic {
            auto: false,
            length,
        },
        1,
    ))
}

fn parse_contain_intrinsic_one(value: &str) -> Option<ContainIntrinsic> {
    let words = split_words(value);
    let (axis, consumed) = parse_contain_intrinsic_axis(&words)?;
    (consumed == words.len()).then_some(axis)
}

fn parse_contain_intrinsic_size(value: &str) -> Option<[ContainIntrinsic; 2]> {
    let words = split_words(value);
    let (first, used1) = parse_contain_intrinsic_axis(&words)?;
    if used1 == words.len() {
        return Some([first, first]);
    }
    let (second, used2) = parse_contain_intrinsic_axis(&words[used1..])?;
    (used1 + used2 == words.len()).then_some([first, second])
}

// the css cursor keywords, which hosts map to their own pointer shapes
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cursor {
    #[default]
    Auto,
    Default,
    None,
    ContextMenu,
    Help,
    Pointer,
    Progress,
    Wait,
    Cell,
    Crosshair,
    Text,
    VerticalText,
    Alias,
    Copy,
    Move,
    NoDrop,
    NotAllowed,
    Grab,
    Grabbing,
    EResize,
    NResize,
    NeResize,
    NwResize,
    SResize,
    SeResize,
    SwResize,
    WResize,
    EwResize,
    NsResize,
    NeswResize,
    NwseResize,
    ColResize,
    RowResize,
    AllScroll,
    ZoomIn,
    ZoomOut,
}

const CURSOR_NAMES: [(Cursor, &str); 36] = [
    (Cursor::Auto, "auto"),
    (Cursor::Default, "default"),
    (Cursor::None, "none"),
    (Cursor::ContextMenu, "context-menu"),
    (Cursor::Help, "help"),
    (Cursor::Pointer, "pointer"),
    (Cursor::Progress, "progress"),
    (Cursor::Wait, "wait"),
    (Cursor::Cell, "cell"),
    (Cursor::Crosshair, "crosshair"),
    (Cursor::Text, "text"),
    (Cursor::VerticalText, "vertical-text"),
    (Cursor::Alias, "alias"),
    (Cursor::Copy, "copy"),
    (Cursor::Move, "move"),
    (Cursor::NoDrop, "no-drop"),
    (Cursor::NotAllowed, "not-allowed"),
    (Cursor::Grab, "grab"),
    (Cursor::Grabbing, "grabbing"),
    (Cursor::EResize, "e-resize"),
    (Cursor::NResize, "n-resize"),
    (Cursor::NeResize, "ne-resize"),
    (Cursor::NwResize, "nw-resize"),
    (Cursor::SResize, "s-resize"),
    (Cursor::SeResize, "se-resize"),
    (Cursor::SwResize, "sw-resize"),
    (Cursor::WResize, "w-resize"),
    (Cursor::EwResize, "ew-resize"),
    (Cursor::NsResize, "ns-resize"),
    (Cursor::NeswResize, "nesw-resize"),
    (Cursor::NwseResize, "nwse-resize"),
    (Cursor::ColResize, "col-resize"),
    (Cursor::RowResize, "row-resize"),
    (Cursor::AllScroll, "all-scroll"),
    (Cursor::ZoomIn, "zoom-in"),
    (Cursor::ZoomOut, "zoom-out"),
];

impl Cursor {
    // image cursors are not loaded, so the keyword fallback after them is used
    fn parse(value: &str) -> Option<Self> {
        let keyword = split_top_level(value).last()?.trim().to_ascii_lowercase();
        let keyword = keyword.strip_prefix("-webkit-").unwrap_or(&keyword);
        CURSOR_NAMES
            .iter()
            .find(|(_, name)| *name == keyword)
            .map(|(cursor, _)| *cursor)
    }

    pub fn name(self) -> &'static str {
        CURSOR_NAMES
            .iter()
            .find(|(cursor, _)| *cursor == self)
            .map_or("auto", |(_, name)| name)
    }
}

// four bytes in this order, so a frame of colours uploads as RGBA pixels
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
pub struct Color {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
}

impl Color {
    pub const BLACK: Self = Self::opaque(0, 0, 0);
    pub const WHITE: Self = Self::opaque(255, 255, 255);

    pub fn mix(self, other: Self, ratio: f32) -> Self {
        let ratio = ratio.clamp(0.0, 1.0);
        let blend = |from: u8, to: u8| {
            (f32::from(from) + (f32::from(to) - f32::from(from)) * ratio).round() as u8
        };
        Self {
            red: blend(self.red, other.red),
            green: blend(self.green, other.green),
            blue: blend(self.blue, other.blue),
            alpha: blend(self.alpha, other.alpha),
        }
    }

    pub fn scale_alpha(self, factor: f32) -> Self {
        Self {
            alpha: (f32::from(self.alpha) * factor.clamp(0.0, 1.0)).round() as u8,
            ..self
        }
    }

    pub const fn rgba(red: u8, green: u8, blue: u8, alpha: u8) -> Self {
        Self {
            red,
            green,
            blue,
            alpha,
        }
    }

    pub const fn opaque(red: u8, green: u8, blue: u8) -> Self {
        Self {
            red,
            green,
            blue,
            alpha: 255,
        }
    }

    pub const fn transparent() -> Self {
        Self {
            red: 0,
            green: 0,
            blue: 0,
            alpha: 0,
        }
    }

    // a color that needs no element: currentColor has nothing to stand for here
    pub fn parse(input: &str) -> Option<Self> {
        if input.trim().eq_ignore_ascii_case("currentcolor") {
            return None;
        }
        crate::colors::parse(input, Self::BLACK)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Length {
    Auto,
    Px(f32),
    Percent(f32),
    Em(f32),
    Rem(f32),
    Vw(f32),
    Vh(f32),
    Ch(f32),
    Calc(TermsList),
    Clamp(TermsList),
    Smallest(TermsList),
    Largest(TermsList),
}

impl PartialEq for Length {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::Auto, Self::Auto) => true,
            (Self::Px(a), Self::Px(b))
            | (Self::Percent(a), Self::Percent(b))
            | (Self::Em(a), Self::Em(b))
            | (Self::Rem(a), Self::Rem(b))
            | (Self::Vw(a), Self::Vw(b))
            | (Self::Vh(a), Self::Vh(b))
            | (Self::Ch(a), Self::Ch(b)) => a == b,
            (Self::Calc(a), Self::Calc(b))
            | (Self::Clamp(a), Self::Clamp(b))
            | (Self::Smallest(a), Self::Smallest(b))
            | (Self::Largest(a), Self::Largest(b)) => a.0 == b.0,
            _ => false,
        }
    }
}

// the arguments of a clamp(), min() or max(), kept in a table so every length in a style stays
// as small as one sum of terms
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TermsList(u32);

thread_local! {
    static TERMS_LISTS: RefCell<crate::intern::Table<[LengthTerms]>> =
        RefCell::new(crate::intern::Table::new());
}

impl TermsList {
    fn new(terms: Vec<LengthTerms>) -> Self {
        // keyed by value, so equal arguments written differently still make equal lengths
        let key = format!("{terms:?}");
        Self(TERMS_LISTS.with(|lists| lists.borrow_mut().insert(&key, Rc::from(terms))))
    }

    fn terms(self) -> Rc<[LengthTerms]> {
        TERMS_LISTS
            .with(|lists| lists.borrow().get(self.0))
            .unwrap_or_else(|| Rc::from(Vec::new()))
    }
}

// a length is a sum of unit terms, so calc() and plain values share one resolver
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LengthTerms {
    pub(crate) px: f32,
    pub(crate) em: f32,
    pub(crate) rem: f32,
    pub(crate) percent: f32,
    pub(crate) viewport_width: f32,
    pub(crate) viewport_height: f32,
    pub(crate) zero_width: f32,
}

impl PartialEq for LengthTerms {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.px == other.px
            && self.em == other.em
            && self.rem == other.rem
            && self.percent == other.percent
            && self.viewport_width == other.viewport_width
            && self.viewport_height == other.viewport_height
            && self.zero_width == other.zero_width
    }
}

impl LengthTerms {
    fn scaled(self, factor: f32) -> Self {
        Self {
            px: self.px * factor,
            em: self.em * factor,
            rem: self.rem * factor,
            percent: self.percent * factor,
            viewport_width: self.viewport_width * factor,
            viewport_height: self.viewport_height * factor,
            zero_width: self.zero_width * factor,
        }
    }

    fn plus(self, other: Self) -> Self {
        Self {
            px: self.px + other.px,
            em: self.em + other.em,
            rem: self.rem + other.rem,
            percent: self.percent + other.percent,
            viewport_width: self.viewport_width + other.viewport_width,
            viewport_height: self.viewport_height + other.viewport_height,
            zero_width: self.zero_width + other.zero_width,
        }
    }

    #[inline(always)]
    fn resolve(self, containing: f32, font_size: f32) -> f32 {
        let env_bits = (self.rem.to_bits()
            | self.viewport_width.to_bits()
            | self.viewport_height.to_bits()
            | self.zero_width.to_bits())
            & 0x7fff_ffff;
        if env_bits == 0 {
            if ((self.em.to_bits() | self.percent.to_bits()) & 0x7fff_ffff) == 0 {
                return self.px;
            }
            return self.px + self.em * font_size + self.percent * containing / 100.0;
        }
        self.resolve_env(containing, font_size)
    }

    #[cold]
    #[inline(never)]
    fn resolve_env(self, containing: f32, font_size: f32) -> f32 {
        let base = self.px + self.em * font_size + self.percent * containing / 100.0;
        let environment = layout_environment();
        base + self.rem * environment.root_font_size
            + self.viewport_width * environment.viewport.width / 100.0
            + self.viewport_height * environment.viewport.height / 100.0
            // the width of a zero is a font lookup, made only for a length that has ch in it
            + if self.zero_width == 0.0 {
                0.0
            } else {
                self.zero_width * zero_advance(font_size)
            }
    }

    fn is_finite(self) -> bool {
        [
            self.px,
            self.em,
            self.rem,
            self.percent,
            self.viewport_width,
            self.viewport_height,
            self.zero_width,
        ]
        .iter()
        .all(|value| value.is_finite())
    }
}

impl Length {
    pub(crate) fn from_terms(terms: LengthTerms) -> Self {
        let non_zero = usize::from(terms.px != 0.0)
            + usize::from(terms.em != 0.0)
            + usize::from(terms.rem != 0.0)
            + usize::from(terms.percent != 0.0)
            + usize::from(terms.viewport_width != 0.0)
            + usize::from(terms.viewport_height != 0.0)
            + usize::from(terms.zero_width != 0.0);
        if non_zero == 0 {
            Self::Px(0.0)
        } else if non_zero == 1 {
            if terms.px != 0.0 {
                Self::Px(terms.px)
            } else if terms.percent != 0.0 {
                Self::Percent(terms.percent)
            } else if terms.em != 0.0 {
                Self::Em(terms.em)
            } else if terms.rem != 0.0 {
                Self::Rem(terms.rem)
            } else if terms.viewport_width != 0.0 {
                Self::Vw(terms.viewport_width)
            } else if terms.viewport_height != 0.0 {
                Self::Vh(terms.viewport_height)
            } else {
                Self::Ch(terms.zero_width)
            }
        } else {
            let clean = |v: f32| if v == 0.0 { 0.0 } else { v };
            Self::Calc(TermsList::new(vec![LengthTerms {
                px: clean(terms.px),
                em: clean(terms.em),
                rem: clean(terms.rem),
                percent: clean(terms.percent),
                viewport_width: clean(terms.viewport_width),
                viewport_height: clean(terms.viewport_height),
                zero_width: clean(terms.zero_width),
            }]))
        }
    }

    pub(crate) fn as_terms(self) -> Option<LengthTerms> {
        Some(match self {
            Self::Px(px) => LengthTerms {
                px,
                ..LengthTerms::default()
            },
            Self::Percent(percent) => LengthTerms {
                percent,
                ..LengthTerms::default()
            },
            Self::Em(em) => LengthTerms {
                em,
                ..LengthTerms::default()
            },
            Self::Rem(rem) => LengthTerms {
                rem,
                ..LengthTerms::default()
            },
            Self::Vw(viewport_width) => LengthTerms {
                viewport_width,
                ..LengthTerms::default()
            },
            Self::Vh(viewport_height) => LengthTerms {
                viewport_height,
                ..LengthTerms::default()
            },
            Self::Ch(zero_width) => LengthTerms {
                zero_width,
                ..LengthTerms::default()
            },
            Self::Calc(list) => *list.terms().first()?,
            Self::Auto | Self::Clamp(_) | Self::Smallest(_) | Self::Largest(_) => return None,
        })
    }

    #[inline]
    pub(crate) fn hash_key(self) -> u64 {
        let f = |v: f32| if v == 0.0 { 0_u32 } else { v.to_bits() };
        match self {
            Self::Auto => 0,
            Self::Px(v) => (1_u64 << 32) | u64::from(f(v)),
            Self::Percent(v) => (2_u64 << 32) | u64::from(f(v)),
            Self::Em(v) => (3_u64 << 32) | u64::from(f(v)),
            Self::Rem(v) => (4_u64 << 32) | u64::from(f(v)),
            Self::Vw(v) => (5_u64 << 32) | u64::from(f(v)),
            Self::Vh(v) => (6_u64 << 32) | u64::from(f(v)),
            Self::Ch(v) => (7_u64 << 32) | u64::from(f(v)),
            Self::Calc(l) => (8_u64 << 32) | u64::from(l.0),
            Self::Clamp(l) => (9_u64 << 32) | u64::from(l.0),
            Self::Smallest(l) => (10_u64 << 32) | u64::from(l.0),
            Self::Largest(l) => (11_u64 << 32) | u64::from(l.0),
        }
    }

    // a percentage needs a definite basis, which an auto-height parent does not give
    #[inline]
    pub(crate) fn has_percent(self) -> bool {
        match self {
            Self::Percent(v) => v != 0.0,
            Self::Auto
            | Self::Px(_)
            | Self::Em(_)
            | Self::Rem(_)
            | Self::Vw(_)
            | Self::Vh(_)
            | Self::Ch(_) => false,
            Self::Calc(list) | Self::Clamp(list) | Self::Smallest(list) | Self::Largest(list) => {
                list.terms().iter().any(|terms| terms.percent != 0.0)
            }
        }
    }

    pub(crate) const fn px(value: f32) -> Self {
        Self::Px(value)
    }

    pub(crate) const fn percent(value: f32) -> Self {
        if value == 0.0 {
            Self::Px(0.0)
        } else {
            Self::Percent(value)
        }
    }

    pub(crate) const fn em(value: f32) -> Self {
        if value == 0.0 {
            Self::Px(0.0)
        } else {
            Self::Em(value)
        }
    }

    #[inline(always)]
    pub(crate) fn resolve(self, containing: f32, font_size: f32) -> Option<f32> {
        match self {
            Self::Px(px) => Some(px),
            Self::Auto => None,
            Self::Percent(percent) => Some(percent * containing / 100.0),
            Self::Em(em) => Some(em * font_size),
            other => other.resolve_function(containing, font_size),
        }
    }

    #[cold]
    #[inline(never)]
    fn resolve_function(self, containing: f32, font_size: f32) -> Option<f32> {
        match self {
            Self::Auto | Self::Px(_) | Self::Percent(_) | Self::Em(_) => unreachable!(),
            Self::Rem(rem) => Some(rem * layout_environment().root_font_size),
            Self::Vw(vw) => Some(vw * layout_environment().viewport.width / 100.0),
            Self::Vh(vh) => Some(vh * layout_environment().viewport.height / 100.0),
            Self::Ch(ch) => Some(ch * zero_advance(font_size)),
            Self::Calc(list) => list
                .terms()
                .first()
                .map(|terms| terms.resolve(containing, font_size)),
            Self::Clamp(list) => match *list.terms() {
                [minimum, preferred, maximum] => {
                    let minimum = minimum.resolve(containing, font_size);
                    let maximum = maximum.resolve(containing, font_size);
                    Some(
                        preferred
                            .resolve(containing, font_size)
                            .clamp(minimum.min(maximum), maximum.max(minimum)),
                    )
                }
                _ => None,
            },
            Self::Smallest(list) => match *list.terms() {
                [first, second] => Some(
                    first
                        .resolve(containing, font_size)
                        .min(second.resolve(containing, font_size)),
                ),
                _ => None,
            },
            Self::Largest(list) => match *list.terms() {
                [first, second] => Some(
                    first
                        .resolve(containing, font_size)
                        .max(second.resolve(containing, font_size)),
                ),
                _ => None,
            },
        }
    }

    #[inline]
    fn hash_bits(self, hasher: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        self.hash_key().hash(hasher);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LayoutEnvironment {
    pub(crate) viewport: crate::layout::Size,
    pub(crate) root_font_size: f32,
}

impl Default for LayoutEnvironment {
    fn default() -> Self {
        Self {
            viewport: crate::layout::Size {
                width: 800.0,
                height: 600.0,
            },
            root_font_size: 16.0,
        }
    }
}

thread_local! {
    // the soonest milliseconds until an animation the cascade applied changes what it shows
    static ANIMATION_WAKE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn take_animation_wake() -> Option<u64> {
    ANIMATION_WAKE.with(std::cell::Cell::take)
}

// puts back what a caller took to read on its own, so a layout run in between adds to it
pub(crate) fn restore_animation_wake(wake: Option<u64>) {
    ANIMATION_WAKE.with(|current| current.set(wake));
}

// everything a cascade reads besides the element, so a layout pass computes each style once
#[derive(Clone, PartialEq)]
struct StyleInputs {
    stylesheet: *const Stylesheet,
    document: *const Document,
    state: *const StyleState,
    parent: (f32, Color, FontWeight, SharedText),
    environment: LayoutEnvironment,
    zero_font: (crate::font::FontStack, crate::font::FontStyle),
}

// inputs that uniquely determine a pure style computed from a shared cascade
#[derive(PartialEq)]
struct CascadeStyleKey {
    stylesheet: *const Stylesheet,
    state: *const StyleState,
    cascade: *const Cascade,
    custom_properties: *const BTreeMap<String, String>,
    default_display: Display,
    default_tag: u8,
    hidden: bool,
    color_scheme: ColorScheme,
    reduced_motion: bool,
    parent: (f32, Color, FontWeight, SharedText),
    environment: LayoutEnvironment,
    zero_font: (crate::font::FontStack, crate::font::FontStyle),
}

impl CascadeStyleKey {
    fn hash_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = crate::hashing::Fast::default();
        (self.cascade as usize).hash(&mut hasher);
        (self.custom_properties as usize).hash(&mut hasher);
        std::mem::discriminant(&self.default_display).hash(&mut hasher);
        self.default_tag.hash(&mut hasher);
        self.hidden.hash(&mut hasher);
        (self.parent.0 + 0.0).to_bits().hash(&mut hasher);
        let color = self.parent.1;
        [color.red, color.green, color.blue, color.alpha].hash(&mut hasher);
        self.parent.2.0.hash(&mut hasher);
        hasher.finish()
    }
}

fn default_tag_kind(name: &str) -> u8 {
    match name {
        "td" | "th" | "tr" | "tbody" | "thead" | "tfoot" => 1,
        "body" => 2,
        "table" => 3,
        "foreignObject" => 4,
        _ => 0,
    }
}

fn has_node_transition(state: &StyleState, node: NodeId) -> bool {
    if state.transitions.is_empty() || state.reduced_motion {
        return false;
    }
    let range = (node, AnimatableProperty::FIRST)..=(node, AnimatableProperty::LAST);
    state.transitions.range(range).next().is_some()
}

// a style worked out under some inputs, with when it next changes and whether it moves
type MemoizedStyle = (StyleInputs, Rc<Style>, Option<u64>, bool);
type CascadeStyleEntry = (CascadeStyleKey, Rc<Cascade>, Rc<Style>);

#[derive(Default)]
struct StyleMemo {
    entries: HashMap<(NodeId, Option<PseudoElement>), Vec<MemoizedStyle>>,
    // keeps the Rc<Cascade> alive so its pointer stays unique for the duration of the pass
    by_cascade: HashMap<u64, Vec<CascadeStyleEntry>>,
    // the distinct styles of the pass by a hash of a few fields, so the many elements a page
    // styles alike hold one style between them
    shared: HashMap<u64, Vec<Rc<Style>>>,
}

impl StyleMemo {
    fn share(&mut self, style: Style) -> Rc<Style> {
        use std::hash::{Hash, Hasher};
        let mut hasher = crate::hashing::Fast::default();
        std::mem::discriminant(&style.display).hash(&mut hasher);
        std::mem::discriminant(&style.position).hash(&mut hasher);
        std::mem::discriminant(&style.overflow).hash(&mut hasher);
        std::mem::discriminant(&style.overflow_x).hash(&mut hasher);
        std::mem::discriminant(&style.overflow_y).hash(&mut hasher);
        std::mem::discriminant(&style.visibility).hash(&mut hasher);
        std::mem::discriminant(&style.text_align).hash(&mut hasher);
        std::mem::discriminant(&style.box_sizing).hash(&mut hasher);
        std::mem::discriminant(&style.flex_direction).hash(&mut hasher);
        std::mem::discriminant(&style.justify_content).hash(&mut hasher);
        std::mem::discriminant(&style.align_items).hash(&mut hasher);
        for color in [style.color, style.background] {
            [color.red, color.green, color.blue, color.alpha].hash(&mut hasher);
        }
        style.font_weight.0.hash(&mut hasher);
        (style.opacity + 0.0).to_bits().hash(&mut hasher);
        (style.flex_grow + 0.0).to_bits().hash(&mut hasher);
        (style.flex_shrink + 0.0).to_bits().hash(&mut hasher);
        for length in [
            style.width,
            style.height,
            style.min_width,
            style.max_width,
            style.font_size,
            style.line_height,
            style.margin.top,
            style.margin.right,
            style.margin.bottom,
            style.margin.left,
            style.padding.top,
            style.padding.right,
            style.padding.bottom,
            style.padding.left,
            style.gap,
            style.row_gap,
        ] {
            length.hash_bits(&mut hasher);
        }
        for side in style.border {
            std::mem::discriminant(&side.style).hash(&mut hasher);
            (side.width + 0.0).to_bits().hash(&mut hasher);
        }
        let alike = self.shared.entry(hasher.finish()).or_default();
        if let Some(known) = alike.iter().find(|known| ***known == style) {
            return known.clone();
        }
        let style = Rc::new(style);
        alike.push(style.clone());
        style
    }
}

// the content string of each generated box asked about, which layout asks on every visit
type ContentMemo = HashMap<(NodeId, Option<PseudoElement>), Option<String>>;

// the declaration that won each property of an element, with its rank and place in the order
type Cascade = HashMap<String, (Specificity, usize, String)>;

// what selectors and rule conditions read besides the sheet: the tree and its attributes, by
// the document's selector version, and these parts of the state; the hovered element is
// followed apart, since a pointer move restyles little
thread_local! {
    static PRINT_MEDIA: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) struct PrintMediaGuard {
    previous: bool,
}

impl Drop for PrintMediaGuard {
    fn drop(&mut self) {
        PRINT_MEDIA.with(|flag| flag.set(self.previous));
    }
}

pub(crate) fn use_print_media(enabled: bool) -> PrintMediaGuard {
    let previous = PRINT_MEDIA.with(|flag| flag.replace(enabled));
    PrintMediaGuard { previous }
}

#[inline]
pub(crate) fn is_print_media() -> bool {
    PRINT_MEDIA.with(std::cell::Cell::get)
}

#[derive(Clone, Debug, PartialEq)]
struct Matching {
    document: u64,
    selector_version: u64,
    hovered_part: Option<(NodeId, PseudoElement)>,
    focused: Option<NodeId>,
    focus_visible: bool,
    active: Option<NodeId>,
    checked: Shared<BTreeSet<NodeId>>,
    unchecked: Shared<BTreeSet<NodeId>>,
    disabled: Shared<BTreeSet<NodeId>>,
    control_values: Shared<BTreeMap<NodeId, String>>,
    // what each of the sheets' media query lists answers, which is all of the viewport a
    // cascade reads
    media: Vec<bool>,
    print_media: bool,
    color_scheme: ColorScheme,
    forced_colors: Option<SystemColors>,
    reduced_motion: bool,
    root: Option<NodeId>,
    container_sizes: Shared<BTreeMap<NodeId, crate::media::ContainerSize>>,
    top_layer: Shared<Vec<NodeId>>,
    forced: Shared<BTreeMap<NodeId, BTreeSet<&'static str>>>,
    user_interacted: Shared<BTreeSet<NodeId>>,
}

impl StyleState {
    pub(crate) fn system_colors(&self) -> SystemColors {
        self.forced_colors
            .unwrap_or_else(|| SystemColors::for_scheme(self.color_scheme))
    }
}

impl Matching {
    // names in the profile what moved, so a page whose cascades keep going can be told apart
    fn count_differences(&self, other: &Self) {
        let moved = [
            (
                self.document != other.document,
                "kept: cascades dropped by document",
            ),
            (
                self.selector_version != other.selector_version,
                "kept: cascades dropped by selector version",
            ),
            (
                self.hovered_part != other.hovered_part,
                "kept: cascades dropped by hovered part",
            ),
            (
                self.focused != other.focused,
                "kept: cascades dropped by focus",
            ),
            (
                self.focus_visible != other.focus_visible,
                "kept: cascades dropped by focus visible",
            ),
            (
                self.active != other.active,
                "kept: cascades dropped by active",
            ),
            (
                self.checked != other.checked || self.unchecked != other.unchecked,
                "kept: cascades dropped by checked",
            ),
            (
                self.disabled != other.disabled,
                "kept: cascades dropped by disabled",
            ),
            (
                self.control_values != other.control_values,
                "kept: cascades dropped by control values",
            ),
            (
                self.media != other.media,
                "kept: cascades dropped by a media query",
            ),
            (
                self.color_scheme != other.color_scheme
                    || self.forced_colors != other.forced_colors
                    || self.reduced_motion != other.reduced_motion,
                "preferences",
            ),
            (self.root != other.root, "kept: cascades dropped by root"),
            (
                self.container_sizes != other.container_sizes,
                "kept: cascades dropped by container sizes",
            ),
            (
                self.top_layer != other.top_layer,
                "kept: cascades dropped by top layer",
            ),
            (
                self.forced != other.forced,
                "kept: cascades dropped by forced pseudo-classes",
            ),
        ];
        for (_, name) in moved.into_iter().filter(|(differs, _)| *differs) {
            crate::profile::count(name);
        }
    }

    fn of(document: &Document, state: &StyleState, sheet: &Stylesheet) -> Self {
        Self {
            document: document.identity(),
            selector_version: document.selector_version(),
            hovered_part: state.hovered_part,
            focused: state.focused,
            focus_visible: state.focus_visible,
            active: state.active,
            checked: state.checked.clone(),
            unchecked: state.unchecked.clone(),
            disabled: state.disabled.clone(),
            control_values: state.control_values.clone(),
            media: with_user_agent_sheet(|ua| {
                sheet
                    .media
                    .iter()
                    .chain(&ua.media)
                    .map(|list| list.matches(state))
                    .collect()
            }),
            print_media: is_print_media(),
            color_scheme: state.color_scheme,
            forced_colors: state.forced_colors,
            reduced_motion: state.reduced_motion,
            root: state.root,
            container_sizes: state.container_sizes.clone(),
            top_layer: state.top_layer.clone(),
            forced: state.forced.clone(),
            user_interacted: state.user_interacted.clone(),
        }
    }
}

// a cascade compared by identity, held so its address is not taken by another
pub(crate) struct CascadeIdentity(Rc<Cascade>, WritingMode, bool, bool, Display);

impl PartialEq for CascadeIdentity {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0) && self.1 == other.1 && self.2 == other.2 && self.4 == other.4
    }
}
// a cascade and the inline style it was made with
type KeptCascade = (Option<String>, Rc<Cascade>);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct MatchedRuleKey {
    author: bool,
    rule: u32,
    specificity: Specificity,
    proximity: usize,
}

type RuleSetCache = HashMap<u64, Vec<(Box<[MatchedRuleKey]>, std::rc::Weak<Cascade>)>>;

// the cascades of one sheet over one document, kept from layout to layout while nothing a
// selector reads has changed
#[derive(Clone, Debug, Default)]
struct Cascades {
    matching: Option<Matching>,
    // the document's change stamp when the matching was last checked
    since: u64,
    hovered: Option<NodeId>,
    // the style pass the matching was last checked in
    pass: u64,
    entries: HashMap<(NodeId, Option<PseudoElement>), KeptCascade>,
    // pseudo-elements present in entries, so localized invalidation removes them without scanning
    seen_pseudos: Vec<PseudoElement>,
    // the distinct cascades kept, by a hash of their declarations, so the many elements a
    // page styles alike hold one between them
    shared: HashMap<u64, Vec<std::rc::Weak<Cascade>>>,
    // matched rule-set to shared cascade cache so alike elements skip declaration hashing
    rule_sets: RuleSetCache,
}

type BorrowedCascade<'a> = HashMap<Cow<'a, str>, (Specificity, usize, Cow<'a, str>)>;

// one cascade for every element whose declarations come out the same, hashing borrowed
// declarations first so cache hits allocate no owned strings or maps
fn share_borrowed_cascade(
    shared: &mut HashMap<u64, Vec<std::rc::Weak<Cascade>>>,
    cascade: BorrowedCascade<'_>,
) -> Rc<Cascade> {
    use std::hash::{Hash, Hasher};
    // the declarations in any order give the same hash
    let hash = cascade
        .iter()
        .fold(0u64, |sum, (property, (_, order, value))| {
            let mut hasher = crate::hashing::Fast::default();
            (property.as_ref(), order, value.as_ref()).hash(&mut hasher);
            sum.wrapping_add(hasher.finish())
        });
    let alike = shared.entry(hash).or_default();
    alike.retain(|kept| kept.strong_count() > 0);
    if let Some(found) = alike
        .iter()
        .filter_map(std::rc::Weak::upgrade)
        .find(|kept| {
            kept.len() == cascade.len()
                && cascade.iter().all(|(property, (rank, order, value))| {
                    kept.get(property.as_ref()).is_some_and(|(kr, ko, kv)| {
                        kr == rank && ko == order && kv.as_str() == value.as_ref()
                    })
                })
        })
    {
        return found;
    }
    let owned: Cascade = cascade
        .into_iter()
        .map(|(property, (rank, order, value))| {
            (property.into_owned(), (rank, order, value.into_owned()))
        })
        .collect();
    let cascade = Rc::new(owned);
    alike.push(Rc::downgrade(&cascade));
    cascade
}

#[derive(Clone, Copy, Default)]
struct AncestorBloomSlot {
    stamp: u32,
    generation: u32,
    bloom: u128,
}

struct AncestorBlooms {
    document: u64,
    selector_version: u64,
    stamp: u32,
    slots: Vec<AncestorBloomSlot>,
}

thread_local! {
    // renewed whenever a style memo begins or ends, as the document and state may differ after
    static STYLE_PASS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static STYLE_MEMO: RefCell<Option<StyleMemo>> = const { RefCell::new(None) };
    static CONTENT_MEMO: RefCell<Option<ContentMemo>> = const { RefCell::new(None) };
    static CUSTOM_PROPERTY_PASSES: RefCell<Vec<CustomPropertyPass>> = const { RefCell::new(Vec::new()) };
    static MATCHED_SCRATCH: RefCell<Vec<MatchedRuleKey>> = const { RefCell::new(Vec::new()) };
    static ANCESTOR_BLOOMS: RefCell<AncestorBlooms> = const {
        RefCell::new(AncestorBlooms {
            document: 0,
            selector_version: 0,
            stamp: 1,
            slots: Vec::new(),
        })
    };
}

fn ancestor_bloom(document: &Document, node: NodeId) -> u128 {
    let identity = document.identity();
    let version = document.selector_version();
    ANCESTOR_BLOOMS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.document != identity || cache.selector_version != version {
            cache.document = identity;
            cache.selector_version = version;
            cache.stamp = cache.stamp.wrapping_add(1);
            if cache.stamp == 0 {
                cache.slots.clear();
                cache.stamp = 1;
            }
        }
        let stamp = cache.stamp;
        let idx = node.index();
        let generation = node.generation();
        if let Some(slot) = cache.slots.get(idx)
            && slot.stamp == stamp
            && slot.generation == generation
        {
            return slot.bloom;
        }
        let mut chain = Vec::new();
        let mut current = node;
        let mut base = 0_u128;
        let mut max_idx = idx;
        while let Some(parent) = document.parent_element(current) {
            chain.push((current, parent));
            let p_idx = parent.index();
            if let Some(slot) = cache.slots.get(p_idx)
                && slot.stamp == stamp
                && slot.generation == parent.generation()
            {
                base = slot.bloom;
                break;
            }
            max_idx = max_idx.max(current.index());
            current = parent;
        }
        if cache.slots.len() <= max_idx {
            cache
                .slots
                .resize(max_idx + 1, AncestorBloomSlot::default());
        }
        let mut bloom = base;
        for (child, parent) in chain.into_iter().rev() {
            if let Some(element) = document.element(parent) {
                bloom |= element.self_ancestor_bloom();
            }
            cache.slots[child.index()] = AncestorBloomSlot {
                stamp,
                generation: child.generation(),
                bloom,
            };
        }
        cache.slots[idx] = AncestorBloomSlot {
            stamp,
            generation,
            bloom,
        };
        bloom
    })
}

pub(crate) fn forget_custom_property_passes() {
    CUSTOM_PROPERTY_PASSES.with(|passes| {
        let mut passes = passes.borrow_mut();
        passes.clear();
        passes.shrink_to_fit();
    });
    ANCESTOR_BLOOMS.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.slots.clear();
        cache.slots.shrink_to_fit();
        cache.stamp = 1;
    });
}

// the sheet, document and version a custom property pass read, with the state it read, and
// what it found
struct CustomPropertyPass {
    sheet: u64,
    document: u64,
    rules_version: u64,
    version: (u64, u64),
    since: u64,
    state: StyleState,
    properties: Shared<HashMap<NodeId, BTreeMap<String, String>>>,
    root: Option<NodeId>,
}

pub(crate) struct MemoizedStyles {
    previous: (Option<StyleMemo>, Option<ContentMemo>),
}

impl Drop for MemoizedStyles {
    fn drop(&mut self) {
        STYLE_PASS.with(|pass| pass.set(pass.get() + 1));
        STYLE_MEMO.with(|memo| *memo.borrow_mut() = self.previous.0.take());
        CONTENT_MEMO.with(|memo| *memo.borrow_mut() = self.previous.1.take());
    }
}

// the styles one caller worked out, kept by it between calls while the document, sheet and
// state it styled stay the same
#[derive(Default)]
pub(crate) struct KeptStyles(StyleMemo, ContentMemo);

// runs with the kept styles as the memo and keeps what the run adds; the caller drops them
// whenever the document, sheet or state changes, and hands the same state each run, as the
// memo knows a state by its address
pub(crate) fn with_kept_styles<R>(kept: &mut KeptStyles, run: impl FnOnce() -> R) -> R {
    let guard = memoize_styles();
    STYLE_MEMO.with(|memo| *memo.borrow_mut() = Some(std::mem::take(&mut kept.0)));
    CONTENT_MEMO.with(|memo| *memo.borrow_mut() = Some(std::mem::take(&mut kept.1)));
    let result = run();
    kept.0 = STYLE_MEMO
        .with(|memo| memo.borrow_mut().take())
        .unwrap_or_default();
    kept.1 = CONTENT_MEMO
        .with(|memo| memo.borrow_mut().take())
        .unwrap_or_default();
    drop(guard);
    result
}

// the document, stylesheet and state must stay unchanged while the guard lives
pub(crate) fn memoize_styles() -> MemoizedStyles {
    STYLE_PASS.with(|pass| pass.set(pass.get() + 1));
    MemoizedStyles {
        previous: (
            STYLE_MEMO.with(|memo| memo.borrow_mut().replace(StyleMemo::default())),
            CONTENT_MEMO.with(|memo| memo.borrow_mut().replace(HashMap::default())),
        ),
    }
}

thread_local! {
    // counts the reports that a style or a layout stands for this moment only: it sampled
    // motion, or it wrote down a query container's size
    static MOMENT_REPORTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    // the part of those that read the clock, which a later moment with the same state but
    // another time cannot reuse; a query container's size is the same at any time
    static CLOCK_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub(crate) fn report_moment() {
    MOMENT_REPORTS.with(|reports| reports.set(reports.get() + 1));
}

fn report_clock_read() {
    report_moment();
    CLOCK_READS.with(|reads| reads.set(reads.get() + 1));
}

pub(crate) fn moment_reports() -> u64 {
    MOMENT_REPORTS.with(std::cell::Cell::get)
}

pub(crate) fn clock_reads() -> u64 {
    CLOCK_READS.with(std::cell::Cell::get)
}

fn note_animation_wake(delay: u64) {
    report_clock_read();
    ANIMATION_WAKE
        .with(|wake| wake.set(Some(wake.get().map_or(delay, |soonest| soonest.min(delay)))));
}

// the elements a layout pass sampled motion for, and whether any of it can move a box
#[derive(Default)]
pub(crate) struct Motion {
    nodes: BTreeSet<NodeId>,
    relayout: bool,
}

thread_local! {
    static MOTION: RefCell<Option<Motion>> = const { RefCell::new(None) };
}

// properties whose motion repaints a box without moving, resizing or restacking anything
const REPAINT_ONLY: [&str; 9] = [
    "box-shadow",
    "background-color",
    "border-color",
    "border-top-color",
    "border-right-color",
    "border-bottom-color",
    "border-left-color",
    "outline-color",
    "opacity",
];

pub(crate) fn record_motion() {
    MOTION.with(|motion| *motion.borrow_mut() = Some(Motion::default()));
}

pub(crate) fn push_motion() -> Option<Motion> {
    MOTION.with(|motion| motion.borrow_mut().replace(Motion::default()))
}

pub(crate) fn pop_motion(outer: Option<Motion>) -> Option<BTreeSet<NodeId>> {
    MOTION
        .with(|motion| std::mem::replace(&mut *motion.borrow_mut(), outer))
        .filter(|motion| !motion.relayout)
        .map(|motion| motion.nodes)
}

// the elements whose motion only repaints them, or none when some motion needs a layout
pub(crate) fn take_motion() -> Option<BTreeSet<NodeId>> {
    MOTION
        .with(|motion| motion.borrow_mut().take())
        .filter(|motion| !motion.relayout)
        .map(|motion| motion.nodes)
}

fn note_motion<'a>(node: Option<NodeId>, mut properties: impl Iterator<Item = &'a str>) {
    report_clock_read();
    MOTION.with(|motion| {
        if let Some(motion) = motion.borrow_mut().as_mut() {
            match node {
                Some(node) if properties.all(|property| REPAINT_ONLY.contains(&property)) => {
                    motion.nodes.insert(node);
                }
                _ => motion.relayout = true,
            }
        }
    });
}

thread_local! {
    static LAYOUT_ENVIRONMENT: std::cell::Cell<LayoutEnvironment> =
        const { std::cell::Cell::new(LayoutEnvironment {
            viewport: crate::layout::Size { width: 800.0, height: 600.0 },
            root_font_size: 16.0,
        }) };
}

pub(crate) struct ActiveEnvironment {
    previous: LayoutEnvironment,
}

impl Drop for ActiveEnvironment {
    fn drop(&mut self) {
        LAYOUT_ENVIRONMENT.with(|current| current.set(self.previous));
    }
}

thread_local! {
    static ZERO_FONT: std::cell::Cell<(crate::font::FontStack, crate::font::FontStyle)> =
        std::cell::Cell::new((crate::font::FontStack::default(), crate::font::FontStyle::NORMAL));
}

pub(crate) struct ActiveZeroFont {
    previous: (crate::font::FontStack, crate::font::FontStyle),
}

impl Drop for ActiveZeroFont {
    fn drop(&mut self) {
        ZERO_FONT.with(|current| current.set(self.previous));
    }
}

// ch measures the zero of the font the element being laid out asks for
pub(crate) fn use_zero_font(
    stack: crate::font::FontStack,
    style: crate::font::FontStyle,
) -> ActiveZeroFont {
    let previous = ZERO_FONT.with(|current| current.replace((stack, style)));
    ActiveZeroFont { previous }
}

fn zero_advance(font_size: f32) -> f32 {
    let (stack, style) = ZERO_FONT.with(|current| current.get());
    crate::font::active_fonts().advance('0', stack, font_size, style)
}

// viewport and root-relative units resolve against the pass the layout runs in
pub(crate) fn use_layout_environment(environment: LayoutEnvironment) -> ActiveEnvironment {
    let previous = LAYOUT_ENVIRONMENT.with(|current| current.replace(environment));
    ActiveEnvironment { previous }
}

// the font the ch unit measures with where the caller is
pub(crate) fn zero_font() -> (crate::font::FontStack, crate::font::FontStyle) {
    ZERO_FONT.with(std::cell::Cell::get)
}

pub(crate) fn layout_environment() -> LayoutEnvironment {
    LAYOUT_ENVIRONMENT.with(|current| current.get())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Edges {
    pub top: Length,
    pub right: Length,
    pub bottom: Length,
    pub left: Length,
}

impl Edges {
    pub(crate) const fn zero() -> Self {
        Self {
            top: Length::px(0.0),
            right: Length::px(0.0),
            bottom: Length::px(0.0),
            left: Length::px(0.0),
        }
    }

    pub(crate) const fn auto() -> Self {
        Self {
            top: Length::Auto,
            right: Length::Auto,
            bottom: Length::Auto,
            left: Length::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct InheritedText {
    pub(crate) transform: TextTransform,
    pub(crate) letter_spacing: Length,
    pub(crate) family: crate::font::FontStack,
    pub(crate) visibility: Visibility,
    pub(crate) cursor: Cursor,
    pub(crate) drag_region: bool,
    pub(crate) pointer_events: bool,
    pub(crate) selectable: bool,
    // forced-color-adjust: none, under which forced colours leave the author's standing
    pub(crate) keep_colors: bool,
    pub(crate) list_style_type: ListStyleType,
    pub(crate) list_inside: bool,
    pub(crate) page_name: u32,
    pub(crate) border_collapse: bool,
    pub(crate) border_spacing: (f32, f32),
    pub(crate) caption_bottom: bool,
    pub(crate) accent_color: Option<Color>,
    pub(crate) scrollbar_color: Option<(Color, Color)>,
    // -webkit-text-fill-color, which paints glyphs in place of color; none is currentcolor
    pub(crate) text_fill: Option<Color>,
    pub(crate) text_align: TextAlign,
    // a factor of the font size, or a length an ancestor already turned into pixels
    pub(crate) line_height: Length,
    pub(crate) space_collapse: SpaceCollapse,
    // whether lines wrap at all (text-wrap-mode)
    pub(crate) wrap: bool,
    pub(crate) text_wrap_style: TextWrapStyle,
    pub(crate) hyphens: Hyphens,
    pub(crate) word_break: crate::linebreak::WordBreak,
    pub(crate) overflow_wrap: OverflowWrap,
    pub(crate) rtl: bool,
    pub(crate) writing_mode: WritingMode,
    pub(crate) text_orientation: TextOrientation,
    pub(crate) italic: bool,
    pub(crate) font_variations: crate::font::FontVariations,
    pub(crate) optical_sizing: bool,
    pub(crate) font_features: crate::font::FontFeatures,
    pub(crate) decoration: TextDecoration,
    pub(crate) svg: crate::svg::Presentation,
}

impl Default for InheritedText {
    fn default() -> Self {
        Self {
            transform: TextTransform::None,
            letter_spacing: Length::px(0.0),
            family: crate::font::FontStack::default(),
            visibility: Visibility::Visible,
            cursor: Cursor::Auto,
            drag_region: false,
            pointer_events: true,
            selectable: true,
            keep_colors: false,
            list_style_type: ListStyleType::Disc,
            list_inside: false,
            page_name: 0,
            border_collapse: false,
            border_spacing: (0.0, 0.0),
            caption_bottom: false,
            accent_color: None,
            scrollbar_color: None,
            text_fill: None,
            text_align: TextAlign::Start,
            line_height: Length::Auto,
            space_collapse: SpaceCollapse::Collapse,
            wrap: true,
            text_wrap_style: TextWrapStyle::Auto,
            hyphens: Hyphens::Manual,
            word_break: crate::linebreak::WordBreak::Normal,
            overflow_wrap: OverflowWrap::Normal,
            rtl: false,
            writing_mode: WritingMode::HorizontalTb,
            text_orientation: TextOrientation::Mixed,
            italic: false,
            font_variations: crate::font::FontVariations::default(),
            optical_sizing: true,
            font_features: crate::font::FontFeatures::default(),
            decoration: TextDecoration::default(),
            svg: crate::svg::Presentation::default(),
        }
    }
}

#[derive(Debug)]
struct InternedText {
    hash: u64,
    text: InheritedText,
}

// inherited text settings shared behind Rc so style and layout caches compare by pointer and hash first
#[derive(Clone, Debug)]
pub(crate) struct SharedText(Rc<InternedText>);

impl PartialEq for SharedText {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
            || (self.0.hash == other.0.hash && self.0.text == other.0.text)
    }
}

impl std::ops::Deref for SharedText {
    type Target = InheritedText;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0.text
    }
}

impl Default for SharedText {
    fn default() -> Self {
        thread_local! {
            static DEFAULT_TEXT: Rc<InternedText> = {
                let text = InheritedText::default();
                Rc::new(InternedText {
                    hash: text.fast_hash(),
                    text,
                })
            };
        }
        Self(DEFAULT_TEXT.with(Rc::clone))
    }
}

impl InheritedText {
    fn matches_style(&self, style: &Style) -> bool {
        let Self {
            transform,
            letter_spacing,
            family,
            visibility,
            cursor,
            drag_region,
            pointer_events,
            selectable,
            keep_colors,
            list_style_type,
            list_inside,
            page_name,
            border_collapse,
            border_spacing,
            caption_bottom,
            accent_color,
            scrollbar_color,
            text_fill,
            text_align,
            line_height,
            space_collapse,
            wrap,
            text_wrap_style,
            hyphens,
            word_break,
            overflow_wrap,
            rtl,
            writing_mode,
            text_orientation,
            italic,
            font_variations,
            optical_sizing,
            font_features,
            decoration,
            svg,
        } = self;
        *text_align == style.text_align
            && *line_height == style.line_height
            && *cursor == style.cursor
            && *letter_spacing == style.letter_spacing
            && *family == style.font_family
            && *svg == style.svg
            && *transform == style.text_transform
            && *visibility == style.visibility
            && *drag_region == style.drag_region
            && *pointer_events == style.pointer_events
            && *selectable == style.selectable
            && *keep_colors == style.keep_colors
            && *list_style_type == style.list_style_type
            && *list_inside == style.list_inside
            && *page_name == style.page_name
            && *border_collapse == style.border_collapse
            && *border_spacing == style.border_spacing
            && *caption_bottom == style.caption_bottom
            && *accent_color == style.accent_color
            && *scrollbar_color == style.scrollbar_color
            && *text_fill == style.text_fill
            && *space_collapse == style.space_collapse
            && *wrap == style.wrap
            && *text_wrap_style == style.text_wrap_style
            && *hyphens == style.hyphens
            && *word_break == style.word_break
            && *overflow_wrap == style.overflow_wrap
            && *rtl == style.rtl
            && *writing_mode == style.writing_mode
            && *text_orientation == style.text_orientation
            && *italic == style.italic
            && *font_variations == style.font_variations
            && *optical_sizing == style.optical_sizing
            && *font_features == style.font_features
            && *decoration == style.text_decoration
    }
}

impl InheritedText {
    fn fast_hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = crate::hashing::Fast::default();
        self.family.hash(&mut h);
        if self.font_variations != crate::font::FontVariations::default() {
            self.font_variations.hash(&mut h);
        }
        if self.font_features != crate::font::FontFeatures::default() {
            self.font_features.hash(&mut h);
        }
        let packed = (self.transform as u64)
            | ((self.visibility as u64) << 3)
            | ((self.cursor as u64) << 6)
            | ((self.text_align as u64) << 12)
            | ((self.space_collapse as u64) << 16)
            | ((self.word_break as u64) << 19)
            | ((self.overflow_wrap as u64) << 22)
            | ((self.writing_mode as u64) << 25)
            | ((self.text_orientation as u64) << 28)
            | ((self.list_style_type.hash_key() & 0x7f) << 31)
            | (u64::from(self.drag_region) << 38)
            | (u64::from(self.pointer_events) << 39)
            | (u64::from(self.selectable) << 40)
            | (u64::from(self.keep_colors) << 41)
            | (u64::from(self.list_inside) << 42)
            | (u64::from(self.border_collapse) << 43)
            | (u64::from(self.caption_bottom) << 44)
            | (u64::from(self.wrap) << 45)
            | (u64::from(self.rtl) << 46)
            | (u64::from(self.italic) << 47)
            | (u64::from(self.optical_sizing) << 48)
            | (u64::from(self.decoration.underline) << 49)
            | (u64::from(self.decoration.overline) << 50)
            | (u64::from(self.decoration.line_through) << 51)
            | ((self.decoration.style as u64) << 52)
            | ((self.text_wrap_style as u64) << 55)
            | ((self.hyphens as u64) << 57);
        packed.hash(&mut h);
        if matches!(
            self.list_style_type,
            ListStyleType::Custom(_) | ListStyleType::Literal(_)
        ) {
            self.list_style_type.hash_key().hash(&mut h);
        }
        if self.page_name != 0 {
            self.page_name.hash(&mut h);
        }
        self.line_height.hash_key().hash(&mut h);
        self.letter_spacing.hash_key().hash(&mut h);
        if let Some(c) = self.text_fill {
            (c.red, c.green, c.blue, c.alpha).hash(&mut h);
        }
        if let Some(c) = self.decoration.color {
            (c.red, c.green, c.blue, c.alpha).hash(&mut h);
        }
        if !self.decoration.shadows.is_empty() {
            self.decoration.shadows.hash(&mut h);
        }
        if let Some(c) = self.accent_color {
            (c.red, c.green, c.blue, c.alpha).hash(&mut h);
        }
        if self.svg != crate::svg::Presentation::default() {
            self.svg.fast_hash(&mut h);
        }
        h.finish()
    }
}

impl SharedText {
    pub(crate) fn of(text: &InheritedText) -> Self {
        const BUCKETS: usize = 1024;
        type Slot = (u64, Option<Rc<InternedText>>);
        thread_local! {
            // 2-way set-associative interning table avoids linear scans over InheritedText::eq
            static TEXTS: RefCell<Box<[Slot]>> = RefCell::new(
                (0..BUCKETS * 2)
                    .map(|_| (0, None))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            );
        }
        let hash = text.fast_hash();
        let base = ((hash as usize) & (BUCKETS - 1)) * 2;
        TEXTS.with(|texts| {
            let mut texts = texts.borrow_mut();
            if texts[base].0 == hash
                && let Some(ref known) = texts[base].1
                && known.text == *text
            {
                return Self(Rc::clone(known));
            }
            if texts[base + 1].0 == hash
                && let Some(ref known) = texts[base + 1].1
                && known.text == *text
            {
                texts.swap(base, base + 1);
                return Self(Rc::clone(texts[base].1.as_ref().expect("just matched")));
            }
            let shared = Rc::new(InternedText { hash, text: *text });
            texts[base + 1] = texts[base].clone();
            texts[base] = (hash, Some(Rc::clone(&shared)));
            Self(shared)
        })
    }

    pub(crate) fn child(&self, style: &Style) -> Self {
        if self.0.text.matches_style(style) {
            self.clone()
        } else {
            Self::of(&inherited_text(style))
        }
    }
}

pub(crate) fn inherited_text(style: &Style) -> InheritedText {
    InheritedText {
        transform: style.text_transform,
        letter_spacing: style.letter_spacing,
        family: style.font_family,
        visibility: style.visibility,
        cursor: style.cursor,
        drag_region: style.drag_region,
        pointer_events: style.pointer_events,
        selectable: style.selectable,
        keep_colors: style.keep_colors,
        list_style_type: style.list_style_type,
        list_inside: style.list_inside,
        page_name: style.page_name,
        border_collapse: style.border_collapse,
        border_spacing: style.border_spacing,
        caption_bottom: style.caption_bottom,
        accent_color: style.accent_color,
        scrollbar_color: style.scrollbar_color,
        text_fill: style.text_fill,
        text_align: style.text_align,
        line_height: style.line_height,
        space_collapse: style.space_collapse,
        wrap: style.wrap,
        text_wrap_style: style.text_wrap_style,
        hyphens: style.hyphens,
        word_break: style.word_break,
        overflow_wrap: style.overflow_wrap,
        rtl: style.rtl,
        writing_mode: style.writing_mode,
        text_orientation: style.text_orientation,
        italic: style.italic,
        font_variations: style.font_variations,
        optical_sizing: style.optical_sizing,
        font_features: style.font_features,
        decoration: style.text_decoration,
        svg: style.svg,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextTransform {
    None,
    Uppercase,
    Lowercase,
    Capitalize,
}

impl TextTransform {
    pub(crate) fn apply(self, text: &str) -> String {
        match self {
            Self::None => text.to_string(),
            Self::Uppercase => text.to_uppercase(),
            Self::Lowercase => text.to_lowercase(),
            Self::Capitalize => text
                .split_inclusive(char::is_whitespace)
                .map(|word| {
                    let mut characters = word.chars();
                    match characters.next() {
                        Some(first) => {
                            first.to_uppercase().collect::<String>() + characters.as_str()
                        }
                        None => String::new(),
                    }
                })
                .collect(),
        }
    }
}

// whether width and height include padding and border
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BoxSizing {
    ContentBox,
    BorderBox,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextAlign {
    // the side a line starts on, left in left-to-right text
    Start,
    End,
    Left,
    Center,
    Right,
}

// a css font weight from 1 to 1000
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FontWeight(pub(crate) u16);

impl FontWeight {
    pub(crate) const NORMAL: Self = Self(400);
    pub(crate) const BOLD: Self = Self(700);

    // bolder and lighter step between the weights fonts commonly have
    fn bolder(self) -> Self {
        Self(match self.0 {
            0..350 => 400,
            350..550 => 700,
            _ => 900,
        })
    }

    fn lighter(self) -> Self {
        Self(match self.0 {
            0..550 => 100,
            550..750 => 400,
            _ => 700,
        })
    }

    fn parse(value: &str, base: Self) -> Option<Self> {
        Some(match value.trim().to_ascii_lowercase().as_str() {
            "normal" => Self::NORMAL,
            "bold" => Self::BOLD,
            "bolder" => base.bolder(),
            "lighter" => base.lighter(),
            number => Self(
                number
                    .parse::<f32>()
                    .ok()
                    .filter(|weight| (1.0..=1000.0).contains(weight))? as u16,
            ),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FlexDirection {
    Row,
    RowReverse,
    Column,
    ColumnReverse,
}

impl FlexDirection {
    pub(crate) fn is_row(self) -> bool {
        matches!(self, Self::Row | Self::RowReverse)
    }

    pub(crate) fn is_reverse(self) -> bool {
        matches!(self, Self::RowReverse | Self::ColumnReverse)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FlexWrap {
    NoWrap,
    Wrap,
    WrapReverse,
}

// align-content: how the lines of a wrapping flex container share its cross size
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AlignContent {
    Stretch,
    FlexStart,
    FlexEnd,
    Center,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JustifyContent {
    FlexStart,
    Center,
    FlexEnd,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AlignItems {
    Stretch,
    FlexStart,
    Center,
    FlexEnd,
    // first-baseline alignment
    Baseline,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TransitionState {
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) started: u64,
    pub(crate) finishes: u64,
    pub(crate) delay: u64,
    pub(crate) duration: u64,
    pub(crate) timing: Timing,
}

// rc-backed collection shared across copies of style state; empty instances reuse one
// thread-local allocation and equality short-circuits on pointer identity
pub(crate) struct Shared<T>(Rc<T>);

impl<T> Shared<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(Rc::new(value))
    }

    pub(crate) fn make_mut(&mut self) -> &mut T
    where
        T: Clone,
    {
        Rc::make_mut(&mut self.0)
    }
}

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Shared<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&*self.0, formatter)
    }
}

impl<T> std::ops::Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: PartialEq> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0) || *self.0 == *other.0
    }
}

impl<T: Eq> Eq for Shared<T> {}

impl<T: PartialEq> PartialEq<T> for Shared<T> {
    fn eq(&self, other: &T) -> bool {
        *self.0 == *other
    }
}

impl<'a, T> IntoIterator for &'a Shared<T>
where
    &'a T: IntoIterator,
{
    type Item = <&'a T as IntoIterator>::Item;
    type IntoIter = <&'a T as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        (&*self.0).into_iter()
    }
}

pub(crate) trait EmptyShared: Sized {
    fn empty_shared() -> Shared<Self>;
    fn is_empty_value(&self) -> bool;
}

impl<T: EmptyShared> Default for Shared<T> {
    fn default() -> Self {
        T::empty_shared()
    }
}

impl<T: EmptyShared> Shared<T> {
    pub(crate) fn from_value(value: T) -> Self {
        if value.is_empty_value() {
            T::empty_shared()
        } else {
            Self(Rc::new(value))
        }
    }
}

macro_rules! impl_empty_shared {
    ($($ty:ty),* $(,)?) => {
        $(
            impl EmptyShared for $ty {
                fn empty_shared() -> Shared<Self> {
                    thread_local! {
                        static EMPTY: Rc<$ty> = Rc::new(<$ty>::default());
                    }
                    EMPTY.with(|empty| Shared(Rc::clone(empty)))
                }

                fn is_empty_value(&self) -> bool {
                    self.is_empty()
                }
            }
        )*
    };
}

impl_empty_shared!(
    BTreeSet<NodeId>,
    BTreeMap<NodeId, (f32, f32)>,
    BTreeMap<NodeId, String>,
    BTreeMap<NodeId, (usize, usize, bool)>,
    BTreeMap<(NodeId, AnimatableProperty), TransitionState>,
    HashMap<NodeId, BTreeMap<String, String>>,
    BTreeMap<NodeId, (u32, u32)>,
    BTreeMap<NodeId, u64>,
    BTreeMap<NodeId, Vec<ScriptAnimation>>,
    BTreeMap<NodeId, crate::media::ContainerSize>,
    Vec<NodeId>,
    BTreeMap<NodeId, BTreeSet<&'static str>>,
);

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct StyleState {
    pub(crate) hovered: Option<NodeId>,
    // a scrollbar or slider part under the pointer, which its :hover rules match
    pub(crate) hovered_part: Option<(NodeId, PseudoElement)>,
    pub(crate) focused: Option<NodeId>,
    pub(crate) focus_visible: bool,
    // the element the primary pointer button is pressed on
    pub(crate) active: Option<NodeId>,
    pub(crate) checked: Shared<BTreeSet<NodeId>>,
    pub(crate) unchecked: Shared<BTreeSet<NodeId>>,
    // checkboxes script set indeterminate, which show a dash whatever their checkedness
    pub(crate) indeterminate: Shared<BTreeSet<NodeId>>,
    // popovers on show, which sit in the top layer too
    pub(crate) popovers: Shared<BTreeSet<NodeId>>,
    pub(crate) disabled: Shared<BTreeSet<NodeId>>,
    pub(crate) scroll_offsets: Shared<BTreeMap<NodeId, (f32, f32)>>,
    pub(crate) control_values: Shared<BTreeMap<NodeId, String>>,
    pub(crate) text_selections: Shared<BTreeMap<NodeId, (usize, usize, bool)>>,
    pub(crate) viewport_width: f32,
    pub(crate) viewport_height: f32,
    pub(crate) color_scheme: ColorScheme,
    // the user's palette while the system forces colours, as windows high contrast does
    pub(crate) forced_colors: Option<SystemColors>,
    pub(crate) reduced_motion: bool,
    pub(crate) clock: u64,
    pub(crate) transitions: Shared<BTreeMap<(NodeId, AnimatableProperty), TransitionState>>,
    pub(crate) custom_properties: Shared<HashMap<NodeId, BTreeMap<String, String>>>,
    pub(crate) root: Option<NodeId>,
    // natural pixel sizes of decoded images, keyed by their element
    pub(crate) image_sizes: Shared<BTreeMap<NodeId, (u32, u32)>>,
    // when each element's current animation began, on the page clock
    pub(crate) animation_starts: Shared<BTreeMap<NodeId, u64>>,
    // the animations script made with Element.animate, oldest first, on each element
    pub(crate) script_animations: Shared<BTreeMap<NodeId, Vec<ScriptAnimation>>>,
    // query containers and their content sizes from the last layout
    pub(crate) container_sizes: Shared<BTreeMap<NodeId, crate::media::ContainerSize>>,
    // modal dialogs above the page, bottom first
    pub(crate) top_layer: Shared<Vec<NodeId>>,
    // the user action pseudo-classes devtools holds on for an element, whatever the pointer
    // and focus do
    pub(crate) forced: Shared<BTreeMap<NodeId, BTreeSet<&'static str>>>,
    // form controls the user has interacted with, for :user-valid and :user-invalid
    pub(crate) user_interacted: Shared<BTreeSet<NodeId>>,
}

// the pseudo-classes devtools can hold on, by their names
pub(crate) const FORCEABLE_PSEUDO_CLASSES: [&str; 6] = [
    "active",
    "focus",
    "focus-within",
    "focus-visible",
    "hover",
    "visited",
];

impl StyleState {
    fn forces(&self, node: NodeId, class: &str) -> bool {
        self.forced
            .get(&node)
            .is_some_and(|classes| classes.contains(class))
    }

    fn is_hovered(&self, document: &Document, node: NodeId) -> bool {
        self.hovered
            .is_some_and(|hovered| document.is_inclusive_ancestor(node, hovered))
    }

    pub(crate) fn is_checked(&self, element: &Element, node: NodeId) -> bool {
        if self.checked.contains(&node) {
            return true;
        }
        if self.unchecked.contains(&node) {
            false
        } else if element.name == "option" {
            element.attr("selected").is_some()
        } else {
            element.attr("checked").is_some()
        }
    }

    pub(crate) fn is_disabled(&self, element: &Element, node: NodeId) -> bool {
        self.disabled.contains(&node) || element.attrs.contains_key("disabled")
    }

    pub(crate) fn eq_ignoring_clock(&self, other: &Self) -> bool {
        self.hovered == other.hovered
            && self.hovered_part == other.hovered_part
            && self.focused == other.focused
            && self.focus_visible == other.focus_visible
            && self.active == other.active
            && self.checked == other.checked
            && self.unchecked == other.unchecked
            && self.indeterminate == other.indeterminate
            && self.popovers == other.popovers
            && self.disabled == other.disabled
            && self.scroll_offsets == other.scroll_offsets
            && self.control_values == other.control_values
            && self.text_selections == other.text_selections
            && self.viewport_width == other.viewport_width
            && self.viewport_height == other.viewport_height
            && self.color_scheme == other.color_scheme
            && self.forced_colors == other.forced_colors
            && self.reduced_motion == other.reduced_motion
            && self.transitions == other.transitions
            && self.custom_properties == other.custom_properties
            && self.root == other.root
            && self.image_sizes == other.image_sizes
            && self.animation_starts == other.animation_starts
            && self.script_animations == other.script_animations
            && self.container_sizes == other.container_sizes
            && self.top_layer == other.top_layer
            && self.forced == other.forced
            && self.user_interacted == other.user_interacted
    }

    pub(crate) fn eq_ignoring_scroll(&self, other: &Self) -> bool {
        self.hovered == other.hovered
            && self.hovered_part == other.hovered_part
            && self.focused == other.focused
            && self.focus_visible == other.focus_visible
            && self.active == other.active
            && self.checked == other.checked
            && self.unchecked == other.unchecked
            && self.indeterminate == other.indeterminate
            && self.popovers == other.popovers
            && self.disabled == other.disabled
            && self.control_values == other.control_values
            && self.text_selections == other.text_selections
            && self.viewport_width == other.viewport_width
            && self.viewport_height == other.viewport_height
            && self.color_scheme == other.color_scheme
            && self.forced_colors == other.forced_colors
            && self.reduced_motion == other.reduced_motion
            && self.clock == other.clock
            && self.transitions == other.transitions
            && self.custom_properties == other.custom_properties
            && self.root == other.root
            && self.image_sizes == other.image_sizes
            && self.animation_starts == other.animation_starts
            && self.script_animations == other.script_animations
            && self.container_sizes == other.container_sizes
            && self.top_layer == other.top_layer
            && self.forced == other.forced
            && self.user_interacted == other.user_interacted
    }

    // matches everything a layout reads besides clock, custom properties and root
    pub(crate) fn eq_for_measured(&self, other: &Self) -> bool {
        self.hovered == other.hovered
            && self.hovered_part == other.hovered_part
            && self.focused == other.focused
            && self.focus_visible == other.focus_visible
            && self.active == other.active
            && self.checked == other.checked
            && self.unchecked == other.unchecked
            && self.indeterminate == other.indeterminate
            && self.popovers == other.popovers
            && self.disabled == other.disabled
            && self.scroll_offsets == other.scroll_offsets
            && self.control_values == other.control_values
            && self.text_selections == other.text_selections
            && self.viewport_width == other.viewport_width
            && self.viewport_height == other.viewport_height
            && self.color_scheme == other.color_scheme
            && self.forced_colors == other.forced_colors
            && self.reduced_motion == other.reduced_motion
            && self.transitions == other.transitions
            && self.image_sizes == other.image_sizes
            && self.animation_starts == other.animation_starts
            && self.script_animations == other.script_animations
            && self.container_sizes == other.container_sizes
            && self.top_layer == other.top_layer
            && self.forced == other.forced
            && self.user_interacted == other.user_interacted
    }
}

// the element being styled, or the generated box of one of its pseudo-elements
#[derive(Clone)]
pub(crate) struct StyleContext<'a> {
    pub(crate) document: &'a Document,
    pub(crate) node: NodeId,
    pub(crate) pseudo: Option<PseudoElement>,
    pub(crate) parent_font_size: f32,
    pub(crate) parent_color: Color,
    pub(crate) parent_weight: FontWeight,
    pub(crate) parent_text: SharedText,
    pub(crate) state: &'a StyleState,
}

// a stop without a position is placed between its neighbors once the gradient has a size
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GradientStop {
    pub(crate) color: Color,
    pub(crate) position: Option<Length>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum RadialSize {
    ClosestSide,
    ClosestCorner,
    FarthestSide,
    FarthestCorner,
    // a circle repeats its radius
    Explicit(Length, Length),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Radial {
    pub(crate) circle: bool,
    pub(crate) size: RadialSize,
    pub(crate) center: (Length, Length),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum GradientKind {
    // degrees clockwise from up
    Linear(f32),
    // toward a corner, as the signs of x and y; the angle follows the box's shape
    Corner(f32, f32),
    Radial(Box<Radial>),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Gradient {
    pub(crate) kind: GradientKind,
    pub(crate) repeating: bool,
    pub(crate) stops: Vec<GradientStop>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum LayerImage {
    Url(crate::image::ImageSource),
    Gradient(Gradient),
}

// the background or mask longhand lists; the others cycle to the length of the image list
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Layers {
    images: Vec<Option<LayerImage>>,
    sizes: Vec<BackgroundSize>,
    positions: Vec<(Length, Length)>,
    repeats: Vec<BackgroundRepeat>,
}

// one image layer as paint draws it
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BackgroundLayer {
    pub(crate) image: LayerImage,
    pub(crate) size: BackgroundSize,
    pub(crate) position: (Length, Length),
    pub(crate) repeat: BackgroundRepeat,
}

// layer lists kept outside the copyable computed style
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LayerList(u32);

thread_local! {
    static LAYER_LISTS: RefCell<crate::intern::Table<Layers>> =
        RefCell::new(crate::intern::Table::new());
}

impl LayerList {
    // first layer on top; a layer whose image is none paints nothing
    pub(crate) fn layers(self) -> Vec<BackgroundLayer> {
        let Some(layers) = LAYER_LISTS.with(|lists| lists.borrow().get(self.0)) else {
            return Vec::new();
        };
        fn cycled<T: Copy>(list: &[T], index: usize, initial: T) -> T {
            list.get(index % list.len().max(1))
                .copied()
                .unwrap_or(initial)
        }
        layers
            .images
            .iter()
            .enumerate()
            .filter_map(|(index, image)| {
                Some(BackgroundLayer {
                    image: image.clone()?,
                    size: cycled(&layers.sizes, index, BackgroundSize::Auto),
                    position: cycled(&layers.positions, index, (Length::px(0.0), Length::px(0.0))),
                    repeat: cycled(
                        &layers.repeats,
                        index,
                        BackgroundRepeat { x: true, y: true },
                    ),
                })
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BoxShadow {
    pub offset_x: Length,
    pub offset_y: Length,
    pub blur: Length,
    pub spread: Length,
    pub color: Color,
    pub inset: bool,
}

// a box-shadow list kept outside the copyable computed style, first shadow on top
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ShadowList(u32);

thread_local! {
    static SHADOW_LISTS: RefCell<crate::intern::Table<[BoxShadow]>> =
        RefCell::new(crate::intern::Table::new());
}

impl ShadowList {
    pub(crate) fn shadows(self) -> Rc<[BoxShadow]> {
        SHADOW_LISTS
            .with(|lists| lists.borrow().get(self.0))
            .unwrap_or_else(|| Rc::from(Vec::new()))
    }
}

// a filter function list kept outside the copyable computed style
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FilterList(u32);

thread_local! {
    static FILTER_LISTS: RefCell<crate::intern::Table<[crate::filter::Filter<Length>]>> =
        RefCell::new(crate::intern::Table::new());
}

impl FilterList {
    pub(crate) fn filters(self) -> Rc<[crate::filter::Filter<Length>]> {
        FILTER_LISTS
            .with(|lists| lists.borrow().get(self.0))
            .unwrap_or_else(|| Rc::from(Vec::new()))
    }
}

// none, or the list; None when the value is invalid
fn parse_filter_list(value: &str) -> Option<Option<FilterList>> {
    if value.trim().eq_ignore_ascii_case("none") {
        return Some(None);
    }
    // a drop-shadow without a color takes currentcolor, so the key carries it
    let current = CURRENT_COLOR.with(std::cell::Cell::get);
    let key = format!(
        "{}|{:02x}{:02x}{:02x}{:02x}",
        value.trim(),
        current.red,
        current.green,
        current.blue,
        current.alpha
    );
    if let Some(id) = FILTER_LISTS.with(|lists| lists.borrow().find(&key)) {
        return Some(Some(FilterList(id)));
    }
    let filters = crate::filter::parse(value)?;
    Some(Some(FilterList(FILTER_LISTS.with(|lists| {
        lists.borrow_mut().insert(&key, Rc::from(filters))
    }))))
}

// anchor positioning metadata interned outside copyable computed style
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AnchorStyle(u32);

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum AnchorScope {
    #[default]
    None,
    All,
    Names(Vec<String>),
}

impl AnchorScope {
    pub(crate) fn matches(&self, name: &str) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::Names(names) => names.iter().any(|item| item == name),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum PositionAnchor {
    #[default]
    Auto,
    Normal,
    Named(String),
}

// single-axis position-area keyword before writing-mode resolution
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PositionAreaToken {
    Top,
    Bottom,
    Left,
    Right,
    Center,
    SpanAll,
    SpanTop,
    SpanBottom,
    SpanLeft,
    SpanRight,
    YStart,
    YEnd,
    SpanYStart,
    SpanYEnd,
    XStart,
    XEnd,
    SpanXStart,
    SpanXEnd,
    BlockStart,
    BlockEnd,
    SpanBlockStart,
    SpanBlockEnd,
    InlineStart,
    InlineEnd,
    SpanInlineStart,
    SpanInlineEnd,
    SelfBlockStart,
    SelfBlockEnd,
    SpanSelfBlockStart,
    SpanSelfBlockEnd,
    SelfInlineStart,
    SelfInlineEnd,
    SpanSelfInlineStart,
    SpanSelfInlineEnd,
    Start,
    End,
    SpanStart,
    SpanEnd,
    SelfStart,
    SelfEnd,
    SpanSelfStart,
    SpanSelfEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PositionArea {
    pub(crate) first: PositionAreaToken,
    pub(crate) second: Option<PositionAreaToken>,
}

// physical 3x3 grid line indices 0..=3 per axis: (x0, x1) and (y0, y1)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ResolvedPositionArea {
    pub(crate) x: (u8, u8),
    pub(crate) y: (u8, u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TryTactic {
    Block,
    Inline,
    Start,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PositionTryFallback {
    Option {
        name: Option<String>,
        tactics: Vec<TryTactic>,
    },
    Area(PositionArea),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(crate) enum PositionTryOrder {
    #[default]
    Normal,
    MostWidth,
    MostHeight,
    MostBlockSize,
    MostInlineSize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PositionVisibility {
    pub(crate) anchors_valid: bool,
    pub(crate) anchors_visible: bool,
    pub(crate) no_overflow: bool,
}

impl Default for PositionVisibility {
    fn default() -> Self {
        Self::ALWAYS
    }
}

impl PositionVisibility {
    pub(crate) const ALWAYS: Self = Self {
        anchors_valid: false,
        anchors_visible: false,
        no_overflow: false,
    };

    pub(crate) fn is_always(self) -> bool {
        !self.anchors_valid && !self.anchors_visible && !self.no_overflow
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum AnchorSide {
    Top,
    Right,
    Bottom,
    Left,
    Inside,
    Outside,
    Start,
    End,
    SelfStart,
    SelfEnd,
    Percent(f32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnchorSizeAxis {
    Width,
    Height,
    Block,
    Inline,
    SelfBlock,
    SelfInline,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct AnchorStyleData {
    pub(crate) anchor_names: Vec<String>,
    pub(crate) anchor_scope: AnchorScope,
    pub(crate) position_anchor: PositionAnchor,
    pub(crate) position_area: Option<PositionArea>,
    // overrides resolved position-area directly after try-tactic flips
    pub(crate) resolved_area_override: Option<ResolvedPositionArea>,
    // raw inset expressions containing anchor() or anchor-size() for top, right, bottom, left
    pub(crate) inset_exprs: [Option<String>; 4],
    // raw sizing expressions containing anchor-size() for width, height, min-w, max-w, min-h, max-h
    pub(crate) size_exprs: [Option<String>; 6],
    pub(crate) try_fallbacks: Vec<PositionTryFallback>,
    pub(crate) try_order: PositionTryOrder,
    pub(crate) visibility: PositionVisibility,
    pub(crate) align_self_anchor_center: bool,
    pub(crate) justify_self_anchor_center: bool,
}

impl AnchorStyleData {
    pub(crate) fn is_empty(&self) -> bool {
        self.anchor_names.is_empty()
            && self.anchor_scope == AnchorScope::None
            && self.position_anchor == PositionAnchor::Auto
            && self.position_area.is_none()
            && self.resolved_area_override.is_none()
            && self.inset_exprs.iter().all(Option::is_none)
            && self.size_exprs.iter().all(Option::is_none)
            && self.try_fallbacks.is_empty()
            && self.try_order == PositionTryOrder::Normal
            && self.visibility.is_always()
            && !self.align_self_anchor_center
            && !self.justify_self_anchor_center
    }

    pub(crate) fn uses_anchor_positioning(&self) -> bool {
        self.position_area.is_some()
            || self.resolved_area_override.is_some()
            || self.inset_exprs.iter().any(Option::is_some)
            || self.size_exprs.iter().any(Option::is_some)
            || self.align_self_anchor_center
            || self.justify_self_anchor_center
            || !self.visibility.is_always()
            || !self.try_fallbacks.is_empty()
    }
}

#[derive(Default)]
struct AnchorStyleTable {
    entries: Vec<Rc<AnchorStyleData>>,
    index: HashMap<AnchorStyleData, u32>,
}

thread_local! {
    static ANCHOR_STYLES: RefCell<AnchorStyleTable> = RefCell::new(AnchorStyleTable::default());
}

impl AnchorStyle {
    pub(crate) fn data(self) -> Rc<AnchorStyleData> {
        ANCHOR_STYLES.with(|table| {
            table
                .borrow()
                .entries
                .get(self.0 as usize)
                .cloned()
                .unwrap_or_else(|| Rc::new(AnchorStyleData::default()))
        })
    }
}

pub(crate) fn intern_anchor_style(data: AnchorStyleData) -> Option<AnchorStyle> {
    if data.is_empty() {
        return None;
    }
    ANCHOR_STYLES.with(|table| {
        let mut table = table.borrow_mut();
        if let Some(&id) = table.index.get(&data) {
            return Some(AnchorStyle(id));
        }
        let id = table.entries.len() as u32;
        table.entries.push(Rc::new(data.clone()));
        table.index.insert(data, id);
        Some(AnchorStyle(id))
    })
}

fn mutate_anchor_style(style: &mut Style, edit: impl FnOnce(&mut AnchorStyleData)) {
    let mut data = style
        .anchor
        .map(|handle| (*handle.data()).clone())
        .unwrap_or_default();
    edit(&mut data);
    style.anchor = intern_anchor_style(data);
}

#[derive(Clone, Debug)]
pub(crate) struct PositionTryRule {
    pub(crate) name: String,
    declarations: Vec<Declaration>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(crate) enum BlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl BlendMode {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "normal" => Some(Self::Normal),
            "multiply" => Some(Self::Multiply),
            "screen" => Some(Self::Screen),
            "overlay" => Some(Self::Overlay),
            "darken" => Some(Self::Darken),
            "lighten" => Some(Self::Lighten),
            "color-dodge" => Some(Self::ColorDodge),
            "color-burn" => Some(Self::ColorBurn),
            "hard-light" => Some(Self::HardLight),
            "soft-light" => Some(Self::SoftLight),
            "difference" => Some(Self::Difference),
            "exclusion" => Some(Self::Exclusion),
            "hue" => Some(Self::Hue),
            "saturation" => Some(Self::Saturation),
            "color" => Some(Self::Color),
            "luminosity" => Some(Self::Luminosity),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(crate) enum ColumnFill {
    #[default]
    Balance,
    Auto,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(crate) enum ColumnSpan {
    #[default]
    None,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MultiColData {
    pub(crate) count: Option<u32>,
    pub(crate) width: Length,
    pub(crate) rule_width: Length,
    pub(crate) rule_style: BorderStyle,
    pub(crate) rule_color: Option<Color>,
    pub(crate) fill: ColumnFill,
    pub(crate) span: ColumnSpan,
}

impl Default for MultiColData {
    fn default() -> Self {
        Self {
            count: None,
            width: Length::Auto,
            rule_width: Length::px(3.0),
            rule_style: BorderStyle::None,
            rule_color: None,
            fill: ColumnFill::Balance,
            span: ColumnSpan::None,
        }
    }
}

impl MultiColData {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct MultiColStyle(u32);

thread_local! {
    static MULTICOL_STYLES: RefCell<Vec<MultiColData>> = const { RefCell::new(Vec::new()) };
}

impl MultiColStyle {
    pub(crate) fn data(self) -> MultiColData {
        MULTICOL_STYLES.with(|table| {
            table
                .borrow()
                .get(self.0 as usize)
                .copied()
                .unwrap_or_default()
        })
    }
}

fn intern_multicol_style(data: MultiColData) -> Option<MultiColStyle> {
    if data.is_default() {
        return None;
    }
    MULTICOL_STYLES.with(|table| {
        let mut table = table.borrow_mut();
        if let Some(pos) = table.iter().position(|existing| *existing == data) {
            return Some(MultiColStyle(pos as u32));
        }
        let id = table.len() as u32;
        table.push(data);
        Some(MultiColStyle(id))
    })
}

fn mutate_multicol_style(style: &mut Style, edit: impl FnOnce(&mut MultiColData)) {
    let mut data = style.multicol.map(MultiColStyle::data).unwrap_or_default();
    edit(&mut data);
    style.multicol = intern_multicol_style(data);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(crate) enum BreakEdge {
    #[default]
    Auto,
    Avoid,
    AvoidPage,
    AvoidColumn,
    Always,
    Page,
    Column,
    Left,
    Right,
    Recto,
    Verso,
}

impl BreakEdge {
    fn parse(value: &str) -> Option<Self> {
        Some(match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "avoid" => Self::Avoid,
            "avoid-page" => Self::AvoidPage,
            "avoid-column" => Self::AvoidColumn,
            "always" | "all" => Self::Always,
            "page" => Self::Page,
            "column" => Self::Column,
            "left" => Self::Left,
            "right" => Self::Right,
            "recto" => Self::Recto,
            "verso" => Self::Verso,
            _ => return None,
        })
    }

    fn parse_legacy_page_break(value: &str) -> Option<Self> {
        Some(match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "always" => Self::Page,
            "avoid" => Self::Avoid,
            "left" => Self::Left,
            "right" => Self::Right,
            _ => return None,
        })
    }

    pub(crate) fn forces_column_break(self) -> bool {
        matches!(self, Self::Column | Self::Always)
    }

    pub(crate) fn forces_page_break(self) -> bool {
        matches!(
            self,
            Self::Always | Self::Page | Self::Left | Self::Right | Self::Recto | Self::Verso
        )
    }

    pub(crate) fn avoids_column_break(self) -> bool {
        matches!(self, Self::Avoid | Self::AvoidColumn)
    }

    pub(crate) fn avoids_page_break(self) -> bool {
        matches!(self, Self::Avoid | Self::AvoidPage)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(crate) enum BreakInside {
    #[default]
    Auto,
    Avoid,
    AvoidPage,
    AvoidColumn,
}

impl BreakInside {
    fn parse(value: &str) -> Option<Self> {
        Some(match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "avoid" => Self::Avoid,
            "avoid-page" => Self::AvoidPage,
            "avoid-column" => Self::AvoidColumn,
            _ => return None,
        })
    }

    fn parse_legacy_page_break(value: &str) -> Option<Self> {
        Some(match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "avoid" => Self::Avoid,
            _ => return None,
        })
    }

    pub(crate) fn avoids_column_break(self) -> bool {
        matches!(self, Self::Avoid | Self::AvoidColumn)
    }

    pub(crate) fn avoids_page_break(self) -> bool {
        matches!(self, Self::Avoid | Self::AvoidPage)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CounterOp {
    pub(crate) name: String,
    pub(crate) value: i32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct CounterOpsData {
    pub(crate) reset: Vec<CounterOp>,
    pub(crate) set: Vec<CounterOp>,
    pub(crate) increment: Vec<CounterOp>,
}

impl CounterOpsData {
    fn is_empty(&self) -> bool {
        self.reset.is_empty() && self.set.is_empty() && self.increment.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CounterOpsStyle(u32);

#[derive(Default)]
struct CounterOpsTable {
    entries: Vec<Rc<CounterOpsData>>,
    index: HashMap<CounterOpsData, u32>,
}

thread_local! {
    static COUNTER_OPS: RefCell<CounterOpsTable> = RefCell::new(CounterOpsTable::default());
}

impl CounterOpsStyle {
    pub(crate) fn data(self) -> Rc<CounterOpsData> {
        COUNTER_OPS.with(|table| {
            table
                .borrow()
                .entries
                .get(self.0 as usize)
                .cloned()
                .unwrap_or_else(|| Rc::new(CounterOpsData::default()))
        })
    }
}

fn intern_counter_ops(data: CounterOpsData) -> Option<CounterOpsStyle> {
    if data.is_empty() {
        return None;
    }
    COUNTER_OPS.with(|table| {
        let mut table = table.borrow_mut();
        if let Some(&id) = table.index.get(&data) {
            return Some(CounterOpsStyle(id));
        }
        let id = table.entries.len() as u32;
        table.entries.push(Rc::new(data.clone()));
        table.index.insert(data, id);
        Some(CounterOpsStyle(id))
    })
}

fn mutate_counter_ops(style: &mut Style, edit: impl FnOnce(&mut CounterOpsData)) {
    let mut data = style
        .counter_ops
        .map(|h| (*h.data()).clone())
        .unwrap_or_default();
    edit(&mut data);
    style.counter_ops = intern_counter_ops(data);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum TimelineAxis {
    #[default]
    Block,
    Inline,
    X,
    Y,
}

impl TimelineAxis {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "block" => Some(Self::Block),
            "inline" => Some(Self::Inline),
            "x" => Some(Self::X),
            "y" => Some(Self::Y),
            _ => None,
        }
    }

    pub(crate) fn is_horizontal(self, writing_mode: WritingMode) -> bool {
        match self {
            Self::X => true,
            Self::Y => false,
            Self::Inline => !writing_mode.is_vertical(),
            Self::Block => writing_mode.is_vertical(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum ScrollSource {
    #[default]
    Nearest,
    Root,
    SelfElement,
}

impl ScrollSource {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "nearest" => Some(Self::Nearest),
            "root" => Some(Self::Root),
            "self" => Some(Self::SelfElement),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum ViewInset {
    #[default]
    Auto,
    Length(Length),
}

impl Eq for ViewInset {}

impl std::hash::Hash for ViewInset {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        match self {
            Self::Auto => 0u8.hash(state),
            Self::Length(len) => {
                1u8.hash(state);
                len.hash_key().hash(state);
            }
        }
    }
}

impl ViewInset {
    fn parse_one(token: &str) -> Option<Self> {
        let lower = token.trim().to_ascii_lowercase();
        if lower == "auto" {
            return Some(Self::Auto);
        }
        parse_length(&lower).map(Self::Length)
    }

    fn parse_pair(value: &str) -> Option<[Self; 2]> {
        let words = split_words(value.trim());
        match words.as_slice() {
            [one] => {
                let v = Self::parse_one(one)?;
                Some([v, v])
            }
            [start, end] => Some([Self::parse_one(start)?, Self::parse_one(end)?]),
            _ => None,
        }
    }

    pub(crate) fn resolve(self, reference: f32, font_size: f32) -> f32 {
        match self {
            Self::Auto => 0.0,
            Self::Length(len) => len.resolve(reference, font_size).unwrap_or(0.0),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum AnimationTimeline {
    Auto,
    None,
    Named(String),
    Scroll {
        source: ScrollSource,
        axis: TimelineAxis,
    },
    View {
        axis: TimelineAxis,
        inset: [ViewInset; 2],
    },
}

fn parse_dashed_ident(token: &str) -> Option<String> {
    let trimmed = token.trim();
    is_valid_custom_property_name(trimmed).then(|| trimmed.to_string())
}

fn parse_animation_timeline(value: &str) -> Option<AnimationTimeline> {
    let first = first_top_level_item(value);
    let trimmed = first.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "auto" {
        return Some(AnimationTimeline::Auto);
    }
    if lower == "none" {
        return Some(AnimationTimeline::None);
    }
    if let Some(name) = parse_dashed_ident(trimmed) {
        return Some(AnimationTimeline::Named(name));
    }
    if let Some(inner) = trimmed
        .strip_prefix("scroll(")
        .or_else(|| trimmed.strip_prefix("SCROLL("))
        .and_then(|s| s.strip_suffix(')'))
    {
        let mut source = None;
        let mut axis = None;
        for word in split_words(inner) {
            if let Some(s) = ScrollSource::parse(word) {
                if source.is_some() {
                    return None;
                }
                source = Some(s);
            } else {
                let a = TimelineAxis::parse(word)?;
                if axis.is_some() {
                    return None;
                }
                axis = Some(a);
            }
        }
        return Some(AnimationTimeline::Scroll {
            source: source.unwrap_or_default(),
            axis: axis.unwrap_or_default(),
        });
    }
    if let Some(inner) = trimmed
        .strip_prefix("view(")
        .or_else(|| trimmed.strip_prefix("VIEW("))
        .and_then(|s| s.strip_suffix(')'))
    {
        let mut axis = None;
        let mut insets: Vec<ViewInset> = Vec::new();
        for word in split_words(inner) {
            if let Some(a) = TimelineAxis::parse(word) {
                if axis.is_some() {
                    return None;
                }
                axis = Some(a);
            } else {
                let ins = ViewInset::parse_one(word)?;
                if insets.len() >= 2 {
                    return None;
                }
                insets.push(ins);
            }
        }
        let inset = match insets.as_slice() {
            [] => [ViewInset::Auto, ViewInset::Auto],
            [a] => [*a, *a],
            [a, b] => [*a, *b],
            _ => return None,
        };
        return Some(AnimationTimeline::View {
            axis: axis.unwrap_or_default(),
            inset,
        });
    }
    None
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum TimelineRangeName {
    #[default]
    Normal,
    Cover,
    Contain,
    Entry,
    Exit,
    EntryCrossing,
    ExitCrossing,
}

impl TimelineRangeName {
    fn parse(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "normal" => Some(Self::Normal),
            "cover" => Some(Self::Cover),
            "contain" => Some(Self::Contain),
            "entry" => Some(Self::Entry),
            "exit" => Some(Self::Exit),
            "entry-crossing" => Some(Self::EntryCrossing),
            "exit-crossing" => Some(Self::ExitCrossing),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct AnimationRangePoint {
    pub(crate) name: TimelineRangeName,
    pub(crate) offset: Option<Length>,
}

impl Eq for AnimationRangePoint {}

impl std::hash::Hash for AnimationRangePoint {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        self.offset.map(Length::hash_key).hash(state);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct AnimationRange {
    pub(crate) start: AnimationRangePoint,
    pub(crate) end: AnimationRangePoint,
}

fn parse_range_point(value: &str) -> Option<AnimationRangePoint> {
    let words = split_words(first_top_level_item(value));
    match words.as_slice() {
        [one] => {
            if let Some(name) = TimelineRangeName::parse(one) {
                Some(AnimationRangePoint { name, offset: None })
            } else {
                Some(AnimationRangePoint {
                    name: TimelineRangeName::Normal,
                    offset: Some(parse_length(one)?),
                })
            }
        }
        [first, second] => {
            let name = TimelineRangeName::parse(first)?;
            if name == TimelineRangeName::Normal {
                return None;
            }
            Some(AnimationRangePoint {
                name,
                offset: Some(parse_length(second)?),
            })
        }
        _ => None,
    }
}

fn parse_animation_range(value: &str) -> Option<AnimationRange> {
    let words = split_words(first_top_level_item(value));
    if words.is_empty() {
        return None;
    }
    let mut idx = 0;
    let start = if let Some(name) = TimelineRangeName::parse(words[idx]) {
        idx += 1;
        let offset = if name != TimelineRangeName::Normal
            && idx < words.len()
            && TimelineRangeName::parse(words[idx]).is_none()
        {
            let len = parse_length(words[idx])?;
            idx += 1;
            Some(len)
        } else {
            None
        };
        AnimationRangePoint { name, offset }
    } else {
        let len = parse_length(words[idx])?;
        idx += 1;
        AnimationRangePoint {
            name: TimelineRangeName::Normal,
            offset: Some(len),
        }
    };
    if idx == words.len() {
        // single named range shorthand sets end to the same range at 100%
        let end = if start.name != TimelineRangeName::Normal {
            AnimationRangePoint {
                name: start.name,
                offset: None,
            }
        } else {
            AnimationRangePoint::default()
        };
        return Some(AnimationRange { start, end });
    }
    let end = if let Some(name) = TimelineRangeName::parse(words[idx]) {
        idx += 1;
        let offset = if name != TimelineRangeName::Normal && idx < words.len() {
            let len = parse_length(words[idx])?;
            idx += 1;
            Some(len)
        } else {
            None
        };
        AnimationRangePoint { name, offset }
    } else {
        let len = parse_length(words[idx])?;
        idx += 1;
        AnimationRangePoint {
            name: TimelineRangeName::Normal,
            offset: Some(len),
        }
    };
    (idx == words.len()).then_some(AnimationRange { start, end })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TimelineScope {
    All,
    Named(Vec<String>),
}

fn parse_timeline_scope(value: &str) -> Option<Option<TimelineScope>> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(None);
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return Some(Some(TimelineScope::All));
    }
    let mut names = Vec::new();
    for part in split_top_level(trimmed) {
        names.push(parse_dashed_ident(part)?);
    }
    (!names.is_empty()).then_some(Some(TimelineScope::Named(names)))
}

fn parse_named_timeline_shorthand(value: &str) -> Option<(Option<String>, TimelineAxis)> {
    let first = first_top_level_item(value);
    let words = split_words(first);
    let mut name: Option<Option<String>> = None;
    let mut axis = None;
    for word in words {
        if word.eq_ignore_ascii_case("none") {
            if name.is_some() {
                return None;
            }
            name = Some(None);
        } else if let Some(a) = TimelineAxis::parse(word) {
            if axis.is_some() {
                return None;
            }
            axis = Some(a);
        } else {
            let ident = parse_dashed_ident(word)?;
            if name.is_some() {
                return None;
            }
            name = Some(Some(ident));
        }
    }
    let name = name?;
    Some((name, axis.unwrap_or_default()))
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct ScrollTimelineData {
    pub(crate) scroll_timeline_name: Option<String>,
    pub(crate) scroll_timeline_axis: TimelineAxis,
    pub(crate) view_timeline_name: Option<String>,
    pub(crate) view_timeline_axis: TimelineAxis,
    pub(crate) view_timeline_inset: [ViewInset; 2],
    pub(crate) timeline_scope: Option<TimelineScope>,
    pub(crate) animation_timeline: Option<AnimationTimeline>,
    pub(crate) animation_range: Option<AnimationRange>,
}

impl ScrollTimelineData {
    fn is_empty(&self) -> bool {
        self.scroll_timeline_name.is_none()
            && self.scroll_timeline_axis == TimelineAxis::Block
            && self.view_timeline_name.is_none()
            && self.view_timeline_axis == TimelineAxis::Block
            && self.view_timeline_inset == [ViewInset::Auto, ViewInset::Auto]
            && self.timeline_scope.is_none()
            && self.animation_timeline.is_none()
            && self.animation_range.is_none()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ScrollTimelineStyle(std::num::NonZeroU32);

#[derive(Default)]
struct ScrollTimelineTable {
    entries: Vec<Rc<ScrollTimelineData>>,
    index: HashMap<ScrollTimelineData, u32>,
}

thread_local! {
    static SCROLL_TIMELINES: RefCell<ScrollTimelineTable> =
        RefCell::new(ScrollTimelineTable::default());
    // active scroll-driven animation progress per node during a layout pass; capacity reused
    static SCROLL_TIMELINE_PROGRESS: RefCell<Vec<(NodeId, f32)>> = const { RefCell::new(Vec::new()) };
    static HAS_SCROLL_TIMELINE_PROGRESS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl ScrollTimelineStyle {
    pub(crate) fn data(self) -> Rc<ScrollTimelineData> {
        SCROLL_TIMELINES.with(|table| {
            table
                .borrow()
                .entries
                .get((self.0.get() - 1) as usize)
                .cloned()
                .unwrap_or_else(|| Rc::new(ScrollTimelineData::default()))
        })
    }
}

fn intern_scroll_timeline(data: ScrollTimelineData) -> Option<ScrollTimelineStyle> {
    if data.is_empty() {
        return None;
    }
    SCROLL_TIMELINES.with(|table| {
        let mut table = table.borrow_mut();
        if let Some(&id) = table.index.get(&data) {
            return std::num::NonZeroU32::new(id + 1).map(ScrollTimelineStyle);
        }
        let id = table.entries.len() as u32;
        table.entries.push(Rc::new(data.clone()));
        table.index.insert(data, id);
        std::num::NonZeroU32::new(id + 1).map(ScrollTimelineStyle)
    })
}

fn mutate_scroll_timeline(style: &mut Style, edit: impl FnOnce(&mut ScrollTimelineData)) {
    let mut data = style
        .scroll_timeline
        .map(|h| (*h.data()).clone())
        .unwrap_or_default();
    edit(&mut data);
    style.scroll_timeline = intern_scroll_timeline(data);
}

pub(crate) struct ScrollTimelineGuard;

impl ScrollTimelineGuard {
    pub(crate) fn install(entries: &[(NodeId, f32)]) -> Self {
        SCROLL_TIMELINE_PROGRESS.with(|slot| {
            let mut slot = slot.borrow_mut();
            slot.clear();
            slot.extend_from_slice(entries);
            slot.sort_unstable_by_key(|&(id, _)| id);
        });
        HAS_SCROLL_TIMELINE_PROGRESS.with(|flag| flag.set(!entries.is_empty()));
        Self
    }
}

impl Drop for ScrollTimelineGuard {
    fn drop(&mut self) {
        HAS_SCROLL_TIMELINE_PROGRESS.with(|flag| flag.set(false));
        SCROLL_TIMELINE_PROGRESS.with(|slot| slot.borrow_mut().clear());
    }
}

#[inline]
pub(crate) fn has_active_scroll_timelines() -> bool {
    HAS_SCROLL_TIMELINE_PROGRESS.with(std::cell::Cell::get)
}

#[inline]
pub(crate) fn scroll_timeline_progress_for(node: NodeId) -> Option<f32> {
    if !has_active_scroll_timelines() {
        return None;
    }
    SCROLL_TIMELINE_PROGRESS.with(|slot| {
        let slot = slot.borrow();
        slot.binary_search_by_key(&node, |&(id, _)| id)
            .ok()
            .map(|idx| slot[idx].1)
    })
}

fn eval_scroll_animation_progress(animation: &Animation, raw: f32) -> Option<f32> {
    if !raw.is_finite() {
        return None;
    }
    let iterations = animation.iterations.unwrap_or(1.0);
    if iterations <= 0.0 {
        return None;
    }
    let (iter_idx, frac) = if raw < 0.0 {
        if !animation.fill_backwards {
            return None;
        }
        (0u64, 0.0f32)
    } else if raw > 1.0 {
        if !animation.fill_forwards {
            return None;
        }
        let last_iter = if iterations.fract() == 0.0 {
            (iterations as u64).saturating_sub(1)
        } else {
            iterations.floor() as u64
        };
        let end_frac = if iterations.fract() == 0.0 {
            1.0
        } else {
            iterations.fract()
        };
        (last_iter, end_frac)
    } else if raw >= 1.0 {
        let last_iter = if iterations.fract() == 0.0 {
            (iterations as u64).saturating_sub(1)
        } else {
            iterations.floor() as u64
        };
        let end_frac = if iterations.fract() == 0.0 {
            1.0
        } else {
            iterations.fract()
        };
        (last_iter, end_frac)
    } else {
        let scaled = raw * iterations;
        (scaled.floor() as u64, scaled.fract())
    };
    let mut directed = if animation.alternate && !iter_idx.is_multiple_of(2) {
        1.0 - frac
    } else {
        frac
    };
    if animation.reverse {
        directed = 1.0 - directed;
    }
    Some(animation.timing.apply(directed))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PageSize {
    Auto,
    Portrait,
    Landscape,
    Explicit(f32, f32),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PageSelector {
    name: Option<String>,
    first: bool,
    left: bool,
    right: bool,
    blank: bool,
}

impl PageSelector {
    fn matches(&self, page_index: usize, page_name: Option<&str>, blank: bool) -> bool {
        if let Some(expected) = &self.name
            && page_name != Some(expected.as_str())
        {
            return false;
        }
        if self.first && page_index != 0 {
            return false;
        }
        // 1-based page 1 is right-hand in ltr, page 2 is left-hand
        if self.right && !page_index.is_multiple_of(2) {
            return false;
        }
        if self.left && page_index.is_multiple_of(2) {
            return false;
        }
        if self.blank && !blank {
            return false;
        }
        true
    }

    fn specificity(&self) -> (u8, u8, u8) {
        let name = u8::from(self.name.is_some());
        let first_blank = u8::from(self.first) + u8::from(self.blank);
        let left_right = u8::from(self.left) + u8::from(self.right);
        (name, first_blank, left_right)
    }
}

#[derive(Clone, Debug)]
struct PageRule {
    selectors: Vec<PageSelector>,
    conditions: Vec<RuleCondition>,
    size: Option<PageSize>,
    margin_top: Option<Length>,
    margin_right: Option<Length>,
    margin_bottom: Option<Length>,
    margin_left: Option<Length>,
    background: Option<Color>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PageBox {
    pub(crate) size: crate::layout::Size,
    pub(crate) margin: [f32; 4],
    pub(crate) background: Color,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CounterSystem {
    Cyclic,
    Numeric,
    Alphabetic,
    Symbolic,
    Additive,
    Fixed(i32),
    Extends(String),
}

#[derive(Clone, Debug)]
struct CounterStyleRule {
    name: String,
    system: CounterSystem,
    symbols: Vec<String>,
    additive_symbols: Vec<(i32, String)>,
    negative: Option<(String, String)>,
    prefix: Option<String>,
    suffix: Option<String>,
    range: Option<Vec<(Option<i32>, Option<i32>)>>,
    pad: Option<(usize, String)>,
    fallback: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BulletKind {
    Disc,
    Circle,
    Square,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MarkerRender {
    Bullet(BulletKind),
    Text(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ContentResult {
    Normal,
    None,
    Text(String),
}

fn format_additive_table(value: i64, table: &[(i64, &str)]) -> Option<String> {
    if value == 0 {
        return table
            .iter()
            .find(|(weight, _)| *weight == 0)
            .map(|(_, sym)| (*sym).to_string());
    }
    if value < 0 {
        return None;
    }
    let mut rem = value;
    let mut out = String::new();
    for &(weight, sym) in table {
        if weight <= 0 {
            continue;
        }
        while rem >= weight {
            out.push_str(sym);
            rem -= weight;
            if out.len() > 2048 {
                return None;
            }
        }
    }
    (rem == 0 && !out.is_empty()).then_some(out)
}

fn format_alphabetic_slice(value: i64, symbols: &[&str]) -> Option<String> {
    if value < 1 || symbols.is_empty() {
        return None;
    }
    let base = symbols.len() as i64;
    let mut v = value;
    let mut parts = Vec::new();
    while v > 0 {
        v -= 1;
        parts.push(symbols[(v % base) as usize]);
        v /= base;
        if parts.len() > 256 {
            return None;
        }
    }
    let mut out = String::new();
    for part in parts.into_iter().rev() {
        out.push_str(part);
    }
    Some(out)
}

fn format_numeric_slice(value: i64, symbols: &[&str]) -> Option<String> {
    if value < 0 || symbols.len() < 2 {
        return None;
    }
    if value == 0 {
        return Some(symbols[0].to_string());
    }
    let base = symbols.len() as i64;
    let mut v = value;
    let mut parts = Vec::new();
    while v > 0 {
        parts.push(symbols[(v % base) as usize]);
        v /= base;
        if parts.len() > 256 {
            return None;
        }
    }
    let mut out = String::new();
    for part in parts.into_iter().rev() {
        out.push_str(part);
    }
    Some(out)
}

fn format_predefined_counter(name: &str, value: i32, include_affixes: bool) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let v = i64::from(value);
    let abs_v = v.unsigned_abs() as i64;
    let (body, suffix) = match lower.as_str() {
        "disc" => ("\u{2022}".to_string(), " "),
        "circle" => ("\u{25E6}".to_string(), " "),
        "square" => ("\u{25AA}".to_string(), " "),
        "disclosure-open" => ("\u{25BE}".to_string(), " "),
        "disclosure-closed" => ("\u{25B8}".to_string(), " "),
        "decimal" => (v.to_string(), ". "),
        "decimal-leading-zero" => {
            let s = if (-9..=9).contains(&v) {
                if v < 0 {
                    format!("-0{}", abs_v)
                } else {
                    format!("0{v}")
                }
            } else {
                v.to_string()
            };
            (s, ". ")
        }
        "lower-alpha" | "lower-latin" => {
            const SYMS: [&str; 26] = [
                "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p",
                "q", "r", "s", "t", "u", "v", "w", "x", "y", "z",
            ];
            let s = format_alphabetic_slice(v, &SYMS).unwrap_or_else(|| v.to_string());
            (s, ". ")
        }
        "upper-alpha" | "upper-latin" => {
            const SYMS: [&str; 26] = [
                "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P",
                "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z",
            ];
            let s = format_alphabetic_slice(v, &SYMS).unwrap_or_else(|| v.to_string());
            (s, ". ")
        }
        "lower-greek" => {
            const SYMS: [&str; 24] = [
                "α", "β", "γ", "δ", "ε", "ζ", "η", "θ", "ι", "κ", "λ", "μ", "ν", "ξ", "ο", "π",
                "ρ", "σ", "τ", "υ", "φ", "χ", "ψ", "ω",
            ];
            let s = format_alphabetic_slice(v, &SYMS).unwrap_or_else(|| v.to_string());
            (s, ". ")
        }
        "lower-roman" | "upper-roman" => {
            const ROMAN: [(i64, &str); 13] = [
                (1000, "m"),
                (900, "cm"),
                (500, "d"),
                (400, "cd"),
                (100, "c"),
                (90, "xc"),
                (50, "l"),
                (40, "xl"),
                (10, "x"),
                (9, "ix"),
                (5, "v"),
                (4, "iv"),
                (1, "i"),
            ];
            let s = if (1..=3999).contains(&v) {
                let raw = format_additive_table(v, &ROMAN).unwrap_or_else(|| v.to_string());
                if lower == "upper-roman" {
                    raw.to_uppercase()
                } else {
                    raw
                }
            } else {
                v.to_string()
            };
            (s, ". ")
        }
        "georgian" => {
            const TABLE: [(i64, &str); 37] = [
                (10000, "ჵ"),
                (9000, "ჰ"),
                (8000, "ჯ"),
                (7000, "ჴ"),
                (6000, "ხ"),
                (5000, "ჭ"),
                (4000, "წ"),
                (3000, "ძ"),
                (2000, "ც"),
                (1000, "ჩ"),
                (900, "შ"),
                (800, "ყ"),
                (700, "ღ"),
                (600, "ქ"),
                (500, "ფ"),
                (400, "უ"),
                (300, "ტ"),
                (200, "ს"),
                (100, "რ"),
                (90, "ჟ"),
                (80, "პ"),
                (70, "ო"),
                (60, "ჳ"),
                (50, "ნ"),
                (40, "მ"),
                (30, "ლ"),
                (20, "კ"),
                (10, "ი"),
                (9, "თ"),
                (8, "ჱ"),
                (7, "ზ"),
                (6, "ვ"),
                (5, "ე"),
                (4, "დ"),
                (3, "გ"),
                (2, "ბ"),
                (1, "ა"),
            ];
            let s = if (1..=19999).contains(&v) {
                format_additive_table(v, &TABLE).unwrap_or_else(|| v.to_string())
            } else {
                v.to_string()
            };
            (s, ". ")
        }
        "armenian" | "upper-armenian" | "lower-armenian" => {
            const UPPER: [(i64, &str); 36] = [
                (9000, "Ք"),
                (8000, "Փ"),
                (7000, "Ւ"),
                (6000, "Ց"),
                (5000, "Ր"),
                (4000, "Տ"),
                (3000, "Վ"),
                (2000, "Ս"),
                (1000, "Ռ"),
                (900, "Ջ"),
                (800, "Պ"),
                (700, "Չ"),
                (600, "Ո"),
                (500, "Շ"),
                (400, "Ն"),
                (300, "Յ"),
                (200, "Մ"),
                (100, "Ճ"),
                (90, "Ղ"),
                (80, "Ձ"),
                (70, "Հ"),
                (60, "Կ"),
                (50, "Ծ"),
                (40, "Խ"),
                (30, "Լ"),
                (20, "Ի"),
                (10, "Ժ"),
                (9, "Թ"),
                (8, "Ը"),
                (7, "Է"),
                (6, "Զ"),
                (5, "Ե"),
                (4, "Դ"),
                (3, "Գ"),
                (2, "Բ"),
                (1, "Ա"),
            ];
            const LOWER: [(i64, &str); 36] = [
                (9000, "ք"),
                (8000, "փ"),
                (7000, "ւ"),
                (6000, "ց"),
                (5000, "ր"),
                (4000, "տ"),
                (3000, "վ"),
                (2000, "ս"),
                (1000, "ռ"),
                (900, "ջ"),
                (800, "պ"),
                (700, "չ"),
                (600, "ո"),
                (500, "շ"),
                (400, "ն"),
                (300, "յ"),
                (200, "մ"),
                (100, "ճ"),
                (90, "ղ"),
                (80, "ձ"),
                (70, "հ"),
                (60, "կ"),
                (50, "ծ"),
                (40, "խ"),
                (30, "լ"),
                (20, "ի"),
                (10, "ժ"),
                (9, "թ"),
                (8, "ը"),
                (7, "է"),
                (6, "զ"),
                (5, "ե"),
                (4, "դ"),
                (3, "գ"),
                (2, "բ"),
                (1, "ա"),
            ];
            let table = if lower == "lower-armenian" {
                &LOWER
            } else {
                &UPPER
            };
            let s = if (1..=9999).contains(&v) {
                format_additive_table(v, table).unwrap_or_else(|| v.to_string())
            } else {
                v.to_string()
            };
            (s, ". ")
        }
        "hebrew" => {
            const TABLE: [(i64, &str); 28] = [
                (10000, "י׳"),
                (9000, "ט׳"),
                (8000, "ח׳"),
                (7000, "ז׳"),
                (6000, "ו׳"),
                (5000, "ה׳"),
                (4000, "ד׳"),
                (3000, "ג׳"),
                (2000, "ב׳"),
                (1000, "א׳"),
                (400, "ת"),
                (300, "ש"),
                (200, "ר"),
                (100, "ק"),
                (90, "צ"),
                (80, "פ"),
                (70, "ע"),
                (60, "ס"),
                (50, "נ"),
                (40, "מ"),
                (30, "ל"),
                (20, "כ"),
                (19, "יט"),
                (18, "יח"),
                (17, "יז"),
                (16, "טז"),
                (15, "טו"),
                (10, "י"),
            ];
            const UNITS: [(i64, &str); 9] = [
                (9, "ט"),
                (8, "ח"),
                (7, "ז"),
                (6, "ו"),
                (5, "ה"),
                (4, "ד"),
                (3, "ג"),
                (2, "ב"),
                (1, "א"),
            ];
            let s = if (1..=10999).contains(&v) {
                let mut combined = Vec::with_capacity(TABLE.len() + UNITS.len());
                combined.extend_from_slice(&TABLE);
                combined.extend_from_slice(&UNITS);
                format_additive_table(v, &combined).unwrap_or_else(|| v.to_string())
            } else {
                v.to_string()
            };
            (s, ". ")
        }
        "cjk-decimal" => {
            const DIGITS: [&str; 10] = ["〇", "一", "二", "三", "四", "五", "六", "七", "八", "九"];
            let s = if v < 0 {
                format!("-{}", format_numeric_slice(abs_v, &DIGITS)?)
            } else {
                format_numeric_slice(v, &DIGITS)?
            };
            (s, "、")
        }
        _ => return None,
    };
    if include_affixes {
        Some(format!("{body}{suffix}"))
    } else {
        Some(body)
    }
}

fn predefined_counter_rule(name: &str) -> Option<CounterStyleRule> {
    let lower = name.to_ascii_lowercase();
    let rule = |system,
                symbols: &[&str],
                additive: &[(i32, &str)],
                suffix: &str,
                range: Option<Vec<(Option<i32>, Option<i32>)>>,
                pad: Option<(usize, &str)>| CounterStyleRule {
        name: lower.clone(),
        system,
        symbols: symbols.iter().map(|s| (*s).to_string()).collect(),
        additive_symbols: additive
            .iter()
            .map(|(w, s)| (*w, (*s).to_string()))
            .collect(),
        negative: None,
        prefix: None,
        suffix: Some(suffix.to_string()),
        range,
        pad: pad.map(|(w, s)| (w, s.to_string())),
        fallback: Some("decimal".to_string()),
    };
    Some(match lower.as_str() {
        "disc" => rule(CounterSystem::Cyclic, &["\u{2022}"], &[], " ", None, None),
        "circle" => rule(CounterSystem::Cyclic, &["\u{25E6}"], &[], " ", None, None),
        "square" => rule(CounterSystem::Cyclic, &["\u{25AA}"], &[], " ", None, None),
        "disclosure-open" => rule(CounterSystem::Cyclic, &["\u{25BE}"], &[], " ", None, None),
        "disclosure-closed" => rule(CounterSystem::Cyclic, &["\u{25B8}"], &[], " ", None, None),
        "decimal" => rule(
            CounterSystem::Numeric,
            &["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"],
            &[],
            ". ",
            None,
            None,
        ),
        "decimal-leading-zero" => rule(
            CounterSystem::Numeric,
            &["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"],
            &[],
            ". ",
            None,
            Some((2, "0")),
        ),
        "lower-alpha" | "lower-latin" => rule(
            CounterSystem::Alphabetic,
            &[
                "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p",
                "q", "r", "s", "t", "u", "v", "w", "x", "y", "z",
            ],
            &[],
            ". ",
            None,
            None,
        ),
        "upper-alpha" | "upper-latin" => rule(
            CounterSystem::Alphabetic,
            &[
                "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P",
                "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z",
            ],
            &[],
            ". ",
            None,
            None,
        ),
        "lower-greek" => rule(
            CounterSystem::Alphabetic,
            &[
                "α", "β", "γ", "δ", "ε", "ζ", "η", "θ", "ι", "κ", "λ", "μ", "ν", "ξ", "ο", "π",
                "ρ", "σ", "τ", "υ", "φ", "χ", "ψ", "ω",
            ],
            &[],
            ". ",
            None,
            None,
        ),
        "lower-roman" => rule(
            CounterSystem::Additive,
            &[],
            &[
                (1000, "m"),
                (900, "cm"),
                (500, "d"),
                (400, "cd"),
                (100, "c"),
                (90, "xc"),
                (50, "l"),
                (40, "xl"),
                (10, "x"),
                (9, "ix"),
                (5, "v"),
                (4, "iv"),
                (1, "i"),
            ],
            ". ",
            Some(vec![(Some(1), Some(3999))]),
            None,
        ),
        "upper-roman" => rule(
            CounterSystem::Additive,
            &[],
            &[
                (1000, "M"),
                (900, "CM"),
                (500, "D"),
                (400, "CD"),
                (100, "C"),
                (90, "XC"),
                (50, "L"),
                (40, "XL"),
                (10, "X"),
                (9, "IX"),
                (5, "V"),
                (4, "IV"),
                (1, "I"),
            ],
            ". ",
            Some(vec![(Some(1), Some(3999))]),
            None,
        ),
        "cjk-decimal" => rule(
            CounterSystem::Numeric,
            &["〇", "一", "二", "三", "四", "五", "六", "七", "八", "九"],
            &[],
            "、",
            None,
            None,
        ),
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Style {
    pub display: Display,
    pub position: Position,
    pub z_index: Option<i32>,
    pub inset: Edges,
    // the stronger of the two axes, which decides clipping and scroll containment
    pub overflow: Overflow,
    pub overflow_x: Overflow,
    pub overflow_y: Overflow,
    pub visibility: Visibility,
    pub(crate) content_visibility: ContentVisibility,
    // width/inline-size and height/block-size intrinsic placeholder lengths
    pub(crate) contain_intrinsic: Option<ContainIntrinsicSize>,
    pub cursor: Cursor,
    // app-region drag, carried down to descendants until one says no-drag, so a press on the
    // innermost element answers for the regions around it
    pub(crate) drag_region: bool,
    pub(crate) svg: crate::svg::Presentation,
    // pointer-events other than none, and user-select other than none
    pub(crate) pointer_events: bool,
    pub(crate) selectable: bool,
    pub(crate) keep_colors: bool,
    pub float: Float,
    pub clear: Clear,
    pub list_style_type: ListStyleType,
    pub list_inside: bool,
    pub(crate) page_name: u32,
    pub(crate) break_before: BreakEdge,
    pub(crate) break_after: BreakEdge,
    pub(crate) break_inside: BreakInside,
    // none, or whether the container answers queries on its height as well as its width
    pub container_type: Option<bool>,
    pub container_name: Option<u32>,
    pub border_collapse: bool,
    // none is auto, the platform accent
    pub accent_color: Option<Color>,
    // appearance: none, which draws a control as a plain box
    pub appearance_none: bool,
    // the thumb and track colors, none for the platform's
    pub scrollbar_color: Option<(Color, Color)>,
    pub(crate) text_fill: Option<Color>,
    pub scrollbar_width: ScrollbarWidth,
    // room for a vertical scrollbar is kept whether or not one shows
    pub(crate) scrollbar_gutter: bool,
    pub(crate) filter: Option<FilterList>,
    pub(crate) backdrop_filter: Option<FilterList>,
    // horizontal and vertical
    pub border_spacing: (f32, f32),
    pub caption_bottom: bool,
    pub table_fixed: bool,
    pub vertical_align: VerticalAlign,
    pub width: Length,
    pub height: Length,
    // width and height by a content keyword, which leaves the lengths auto for everything else
    pub(crate) content_size: [ContentSize; 2],
    pub min_width: Length,
    pub max_width: Length,
    pub min_height: Length,
    pub max_height: Length,
    pub box_sizing: BoxSizing,
    pub margin: Edges,
    pub padding: Edges,
    pub background: Color,
    pub color: Color,
    pub font_size: Length,
    pub line_height: Length,
    // a line-height with units, which descendants inherit in pixels rather than as a factor
    pub line_height_absolute: bool,
    pub space_collapse: SpaceCollapse,
    pub wrap: bool,
    pub text_wrap_style: TextWrapStyle,
    pub hyphens: Hyphens,
    pub word_break: crate::linebreak::WordBreak,
    pub overflow_wrap: OverflowWrap,
    // direction: rtl
    pub rtl: bool,
    pub unicode_bidi: UnicodeBidi,
    pub writing_mode: WritingMode,
    pub text_orientation: TextOrientation,
    // font-style italic or oblique
    pub italic: bool,
    pub font_variations: crate::font::FontVariations,
    // font-optical-sizing auto
    pub optical_sizing: bool,
    pub font_features: crate::font::FontFeatures,
    // the lines this element and its ancestors draw through its text, and its text shadow
    pub text_decoration: TextDecoration,
    pub text_overflow_ellipsis: bool,
    // top, right, bottom and left
    pub border: [BorderSide; 4],
    pub outline: OutlineStyle,
    pub text_align: TextAlign,
    pub text_transform: TextTransform,
    pub letter_spacing: Length,
    pub font_family: crate::font::FontStack,
    pub font_weight: FontWeight,
    pub flex_direction: FlexDirection,
    pub justify_content: JustifyContent,
    pub align_items: AlignItems,
    // None is auto: the item follows its container's align-items
    pub align_self: Option<AlignItems>,
    pub align_content: AlignContent,
    pub flex_wrap: FlexWrap,
    // the gap between columns, and between flex items in a row
    pub gap: Length,
    pub row_gap: Length,
    pub flex_grow: f32,
    pub flex_shrink: f32,
    pub flex_basis: Length,
    pub order: i32,
    pub grid_template_columns: Tracks,
    pub grid_template_rows: Tracks,
    pub grid_template_areas: Areas,
    // implicit track sizes, cycled; none means auto
    pub grid_auto_columns: Tracks,
    pub grid_auto_rows: Tracks,
    pub grid_auto_flow_column: bool,
    pub grid_auto_flow_dense: bool,
    pub grid_column: GridPlacement,
    pub grid_row: GridPlacement,
    pub justify_items: AlignItems,
    pub justify_self: Option<AlignItems>,
    // only translation is expressed today, which the visual offset model already carries
    pub translate: (Length, Length),
    pub border_radius: CornerLengths,
    pub opacity: f32,
    pub(crate) mix_blend_mode: BlendMode,
    pub(crate) overlay: Overlay,
    pub(crate) isolate: bool,
    pub(crate) backgrounds: Option<LayerList>,
    pub(crate) masks: Option<LayerList>,
    // background-clip: text, which paints the backgrounds through the box's glyphs alone
    pub(crate) background_clip_text: bool,
    pub shadows: Option<ShadowList>,
    // width over height, from aspect-ratio or a replaced element's natural size
    pub aspect_ratio: Option<f32>,
    pub object_fit: ObjectFit,
    // where object-fit places the picture, when not centred
    pub object_position: Option<(Length, Length)>,
    // anything beyond a pure translation, which keeps using the visual offset path
    pub transform: Option<crate::transform::TransformList>,
    pub translate_property: Option<crate::transform::TransformList>,
    pub rotate_property: Option<crate::transform::TransformList>,
    pub scale_property: Option<crate::transform::TransformList>,
    pub transform_origin: (Length, Length),
    pub transform_style_3d: bool,
    pub perspective: Option<f32>,
    pub perspective_origin: (Length, Length),
    pub backface_hidden: bool,
    pub(crate) clip_path: Option<crate::clip_path::ClipPath>,
    pub(crate) anchor: Option<AnchorStyle>,
    pub(crate) multicol: Option<MultiColStyle>,
    pub(crate) counter_ops: Option<CounterOpsStyle>,
    pub(crate) scroll_timeline: Option<ScrollTimelineStyle>,
}

impl Style {
    pub(crate) fn multicol_data(&self) -> Option<MultiColData> {
        self.multicol.map(MultiColStyle::data)
    }

    pub(crate) fn is_multicol(&self) -> bool {
        let Some(mc) = self.multicol else {
            return false;
        };
        if !matches!(
            self.display,
            Display::Block
                | Display::InlineBlock
                | Display::FlowRoot
                | Display::ListItem
                | Display::TableCell
                | Display::TableCaption
        ) {
            return false;
        }
        let data = mc.data();
        data.count.is_some() || data.width != Length::Auto
    }

    pub(crate) fn is_column_span_all(&self) -> bool {
        self.multicol
            .is_some_and(|mc| mc.data().span == ColumnSpan::All)
    }

    pub(crate) fn layers(&self) -> Vec<BackgroundLayer> {
        self.backgrounds.map(LayerList::layers).unwrap_or_default()
    }

    pub(crate) fn mask_layers(&self) -> Vec<BackgroundLayer> {
        self.masks.map(LayerList::layers).unwrap_or_default()
    }

    pub(crate) fn contain_intrinsic_axes(&self) -> [ContainIntrinsic; 2] {
        self.contain_intrinsic
            .map(ContainIntrinsicSize::axes)
            .unwrap_or_default()
    }

    pub(crate) fn has_transform(&self) -> bool {
        self.transform.is_some()
            || self.translate_property.is_some()
            || self.rotate_property.is_some()
            || self.scale_property.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum BackgroundSize {
    Auto,
    Cover,
    Contain,
    // an auto side keeps the image's ratio
    Explicit(Length, Length),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BackgroundRepeat {
    pub(crate) x: bool,
    pub(crate) y: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContentSize {
    None,
    // the widest the content gets, held to the room there is but never under the narrowest
    Fit,
    Max,
    Min,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ObjectFit {
    Fill,
    Contain,
    Cover,
    None,
    ScaleDown,
}

impl Style {
    // a scrolling axis turns the other one from visible into auto, and from clip into hidden
    pub(crate) fn overflow_axes(&self) -> [Overflow; 2] {
        let scrolls = |axis: Overflow| matches!(axis, Overflow::Hidden | Overflow::Auto);
        let settle = |axis: Overflow, other: Overflow| match axis {
            Overflow::Visible if scrolls(other) => Overflow::Auto,
            Overflow::Clip if scrolls(other) => Overflow::Hidden,
            axis => axis,
        };
        [
            settle(self.overflow_x, self.overflow_y),
            settle(self.overflow_y, self.overflow_x),
        ]
    }

    fn default_for(
        name: &str,
        parent_font_size: f32,
        parent_color: Color,
        parent_weight: FontWeight,
        parent_text: InheritedText,
    ) -> Self {
        let default_overflow = if name == "foreignObject" {
            Overflow::Hidden
        } else {
            Overflow::Visible
        };
        let mut style = Self {
            display: default_display(name),
            position: Position::Static,
            z_index: None,
            inset: Edges::auto(),
            overflow: default_overflow,
            overflow_x: default_overflow,
            overflow_y: default_overflow,
            visibility: parent_text.visibility,
            content_visibility: ContentVisibility::Visible,
            contain_intrinsic: None,
            cursor: parent_text.cursor,
            drag_region: parent_text.drag_region,
            svg: parent_text.svg.inherited(),
            pointer_events: parent_text.pointer_events,
            selectable: parent_text.selectable,
            keep_colors: parent_text.keep_colors,
            float: Float::None,
            clear: Clear::None,
            list_style_type: parent_text.list_style_type,
            list_inside: parent_text.list_inside,
            page_name: parent_text.page_name,
            break_before: BreakEdge::Auto,
            break_after: BreakEdge::Auto,
            break_inside: BreakInside::Auto,
            container_type: None,
            container_name: None,
            border_collapse: parent_text.border_collapse,
            accent_color: parent_text.accent_color,
            appearance_none: false,
            scrollbar_color: parent_text.scrollbar_color,
            text_fill: parent_text.text_fill,
            scrollbar_width: ScrollbarWidth::Auto,
            scrollbar_gutter: false,
            filter: None,
            backdrop_filter: None,
            border_spacing: parent_text.border_spacing,
            caption_bottom: parent_text.caption_bottom,
            table_fixed: false,
            // rows and their cells center their content unless told otherwise
            vertical_align: if matches!(name, "td" | "th" | "tr" | "tbody" | "thead" | "tfoot") {
                VerticalAlign::Middle
            } else {
                VerticalAlign::Baseline
            },
            width: Length::Auto,
            height: Length::Auto,
            content_size: [ContentSize::None; 2],
            min_width: Length::Auto,
            max_width: Length::Auto,
            min_height: Length::Auto,
            max_height: Length::Auto,
            box_sizing: BoxSizing::ContentBox,
            margin: Edges::zero(),
            padding: Edges::zero(),
            background: Color::transparent(),
            color: parent_color,
            font_size: Length::px(parent_font_size),
            line_height: parent_text.line_height,
            line_height_absolute: false,
            space_collapse: parent_text.space_collapse,
            wrap: parent_text.wrap,
            text_wrap_style: parent_text.text_wrap_style,
            hyphens: parent_text.hyphens,
            word_break: parent_text.word_break,
            overflow_wrap: parent_text.overflow_wrap,
            rtl: parent_text.rtl,
            unicode_bidi: UnicodeBidi::Normal,
            writing_mode: parent_text.writing_mode,
            text_orientation: parent_text.text_orientation,
            italic: parent_text.italic,
            font_variations: parent_text.font_variations,
            optical_sizing: parent_text.optical_sizing,
            font_features: parent_text.font_features,
            text_decoration: parent_text.decoration,
            text_overflow_ellipsis: false,
            border: [BorderSide::INITIAL; 4],
            outline: OutlineStyle::INITIAL,
            text_align: parent_text.text_align,
            text_transform: parent_text.transform,
            letter_spacing: parent_text.letter_spacing,
            font_family: parent_text.family,
            font_weight: parent_weight,
            flex_direction: FlexDirection::Row,
            justify_content: JustifyContent::FlexStart,
            align_items: AlignItems::Stretch,
            align_self: None,
            align_content: AlignContent::Stretch,
            flex_wrap: FlexWrap::NoWrap,
            gap: Length::Auto,
            row_gap: Length::Auto,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            flex_basis: Length::Auto,
            order: 0,
            grid_template_columns: Tracks::NONE,
            grid_template_rows: Tracks::NONE,
            grid_template_areas: Areas::NONE,
            grid_auto_columns: Tracks::NONE,
            grid_auto_rows: Tracks::NONE,
            grid_auto_flow_column: false,
            grid_auto_flow_dense: false,
            grid_column: GridPlacement::AUTO,
            grid_row: GridPlacement::AUTO,
            justify_items: AlignItems::Stretch,
            justify_self: None,
            translate: (Length::px(0.0), Length::px(0.0)),
            border_radius: SQUARE_CORNERS,
            opacity: 1.0,
            mix_blend_mode: BlendMode::Normal,
            overlay: Overlay::None,
            isolate: false,
            backgrounds: None,
            masks: None,
            background_clip_text: false,
            shadows: None,
            aspect_ratio: None,
            object_fit: ObjectFit::Fill,
            object_position: None,
            transform: None,
            translate_property: None,
            rotate_property: None,
            scale_property: None,
            transform_origin: (Length::percent(50.0), Length::percent(50.0)),
            transform_style_3d: false,
            perspective: None,
            perspective_origin: (Length::percent(50.0), Length::percent(50.0)),
            backface_hidden: false,
            clip_path: None,
            anchor: None,
            multicol: None,
            counter_ops: None,
            scroll_timeline: None,
        };
        match name {
            // the canvas behind a page is white unless the page says otherwise
            "body" => style.background = Color::WHITE,
            // collapsing and spacing do not inherit into a table from outside it
            "table" => {
                style.border_spacing = (0.0, 0.0);
                style.border_collapse = false;
            }
            _ => {}
        }
        style
    }
}

impl Edges {
    fn all(value: Length) -> Self {
        Self {
            top: value,
            right: value,
            bottom: value,
            left: value,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Stylesheet {
    rules: Vec<Rule>,
    keyframes: Vec<Keyframes>,
    index: RuleIndex,
    // indexed rules that declare a transition or an animation, checked before a full cascade
    motion_index: RuleIndex,
    // indexed rules that declare a custom property, so unchanged elements skip full cascades
    custom_prop_index: RuleIndex,
    // indexed pseudo-element rules that declare content, so most elements skip ::before/::after cascades
    generated_content_index: RuleIndex,
    // indexed rules that declare writing-mode or direction, so ancestors skip full cascades
    writing_mode_index: RuleIndex,
    // (rule_index, selector_index) pairs for ::slotted() and ::part() selectors
    slotted_selectors: Vec<(u32, u16)>,
    part_selectors: Vec<(u32, u16)>,
    has_custom_properties: bool,
    has_transitions: bool,
    has_animations: bool,
    has_container_queries: bool,
    has_auto_content_visibility: bool,
    has_logical_properties: bool,
    has_bidi_properties: bool,
    has_generated_content: bool,
    has_css_counters: bool,
    has_subgrid: bool,
    has_registered_properties: bool,
    has_scroll_timelines: bool,
    has_starting_style: bool,
    starting_index: Option<RuleIndex>,
    starting_transitions: RefCell<StartingTransitionStore>,
    registered_properties: BTreeMap<String, PropertyRegistration>,
    // a number no differently parsed sheet has
    identity: u64,
    // the compounds that carry :hover, or none where one sits inside another pseudo-class
    // and what it restyles is not worked out
    hovers: Option<Vec<HoverUse>>,
    // per-:has() anchor invalidation specs for ancestor and sibling pruning
    has_anchors: Option<Vec<HasAnchor>>,
    // each media query list the rules are under, once, so a kept cascade can stand while
    // none of their answers changes, whatever size the viewport takes
    media: Vec<Rc<crate::media::MediaQueryList>>,
    // shadow root style elements, by their text
    shadow_sheets: RefCell<HashMap<String, Rc<Stylesheet>>>,
    // whether a selector reads text nodes or the style attribute, which change without the
    // document's selector version moving
    reads_unversioned: bool,
    // whether any rule declaring a custom property reads text nodes or the style attribute
    custom_props_read_unversioned: bool,
    reach: SelectorReach,
    // what an attribute change must touch for a sibling selector to see it, as the document
    // names its changes
    sibling_keys: std::collections::BTreeSet<String>,
    cascades: RefCell<Cascades>,
    // the pseudo-elements some rule styles, so the rest are not cascaded for nothing
    styled_pseudo_elements: Vec<PseudoElement>,
    font_faces: Vec<FontFaceRule>,
    // enclosing @scope chains referenced by Rule.scopes (1-based; empty for unscoped sheets)
    scope_chains: Vec<Box<[Rc<ScopeBlock>]>>,
    position_tries: Vec<PositionTryRule>,
    page_rules: Vec<PageRule>,
    counter_styles: Vec<CounterStyleRule>,
}

// a compound that carries :hover: the tag, id and classes an element needs to match it, and
// whether it is its selector's subject
#[derive(Clone, Debug)]
struct HoverUse {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
    subject: bool,
}

fn rule_scope_slice<'a>(
    rule: &Rule,
    scope_chains: &'a [Box<[Rc<ScopeBlock>]>],
) -> &'a [Rc<ScopeBlock>] {
    if rule.scopes == 0 {
        &[]
    } else {
        scope_chains
            .get(rule.scopes as usize - 1)
            .map_or(&[], Box::as_ref)
    }
}

fn all_rule_selectors<'a>(
    rules: &'a [Rule],
    scope_chains: &'a [Box<[Rc<ScopeBlock>]>],
) -> impl Iterator<Item = &'a Selector> {
    rules.iter().flat_map(|rule| {
        rule.selectors.iter().chain(
            rule_scope_slice(rule, scope_chains)
                .iter()
                .flat_map(|scope| {
                    scope
                        .start
                        .iter()
                        .flatten()
                        .chain(scope.end.iter().flatten())
                }),
        )
    })
}

fn hover_uses(rules: &[Rule], scope_chains: &[Box<[Rc<ScopeBlock>]>]) -> Option<Vec<HoverUse>> {
    let mut uses = Vec::new();
    for rule in rules {
        for selector in &rule.selectors {
            for (index, part) in selector.parts.iter().enumerate() {
                let compound = &part.compound;
                for class in &compound.pseudo_classes {
                    if matches!(class, PseudoClass::Hover) {
                        uses.push(HoverUse {
                            tag: compound.tag.clone(),
                            id: compound.id.clone(),
                            classes: compound.classes.clone(),
                            subject: index + 1 == selector.parts.len(),
                        });
                    } else if class.inner().into_iter().any(Selector::mentions_hover) {
                        return None;
                    }
                }
            }
        }
        // a :hover on a scope root or limit affects every descendant of that element
        for scope in rule_scope_slice(rule, scope_chains) {
            for selector in scope
                .start
                .iter()
                .flatten()
                .chain(scope.end.iter().flatten())
            {
                for part in &selector.parts {
                    let compound = &part.compound;
                    for class in &compound.pseudo_classes {
                        if matches!(class, PseudoClass::Hover) {
                            uses.push(HoverUse {
                                tag: compound.tag.clone(),
                                id: compound.id.clone(),
                                classes: compound.classes.clone(),
                                subject: false,
                            });
                        } else if class.inner().into_iter().any(Selector::mentions_hover) {
                            return None;
                        }
                    }
                }
            }
        }
    }
    Some(uses)
}

fn media_lists(rules: &[Rule]) -> Vec<Rc<crate::media::MediaQueryList>> {
    let mut lists: Vec<Rc<crate::media::MediaQueryList>> = Vec::new();
    let mut push = |list: &Rc<crate::media::MediaQueryList>| {
        if !lists.iter().any(|known| Rc::ptr_eq(known, list)) {
            lists.push(list.clone());
        }
    };
    for condition in rules.iter().flat_map(|rule| &rule.conditions) {
        match condition {
            RuleCondition::Media(list) => push(list),
            RuleCondition::TypedMedia { screen, print } => {
                push(screen);
                push(print);
            }
            RuleCondition::Container(_) => {}
        }
    }
    lists
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HasRelation {
    Child,
    Descendant,
    NextSibling,
    SubsequentSibling,
    NextSiblingDescendant,
    SubsequentSiblingDescendant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HasEffect {
    SelfSubtree,
    NextSibling,
    FollowingSiblings,
    ParentSubtree,
}

#[derive(Clone, Debug)]
struct HasAnchor {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
    relation: HasRelation,
    effect: HasEffect,
    keys: std::collections::BTreeSet<String>,
}

impl HasAnchor {
    fn matches_element(&self, element: &Element) -> bool {
        self.tag.as_deref().is_none_or(|tag| tag == element.name)
            && self
                .id
                .as_deref()
                .is_none_or(|id| element.id_attr() == Some(id))
            && self
                .classes
                .iter()
                .all(|class| element.has_class_token_plain(class))
    }

    fn keys_overlap(&self, changed: &[String]) -> bool {
        self.keys.contains("*")
            || changed
                .iter()
                .any(|key| key == "*" || self.keys.contains(key))
    }
}

#[derive(Clone, Debug, Default)]
struct StartingTransitionStore {
    document: u64,
    last_sync: Option<(u64, u64, u64, Box<StyleState>)>,
    rendered: HashMap<NodeId, bool>,
    active: HashMap<NodeId, BTreeMap<AnimatableProperty, TransitionState>>,
}

fn relative_has_relation(relative: &RelativeSelector) -> HasRelation {
    let descends_after = relative.selector.parts.iter().skip(1).any(|part| {
        matches!(
            part.combinator,
            Some(Combinator::Child | Combinator::Descendant)
        )
    });
    let sibling_after = relative.selector.parts.iter().skip(1).any(|part| {
        matches!(
            part.combinator,
            Some(Combinator::NextSibling | Combinator::SubsequentSibling)
        )
    });
    match relative.combinator {
        Combinator::Child if !descends_after => HasRelation::Child,
        Combinator::Child | Combinator::Descendant => HasRelation::Descendant,
        Combinator::NextSibling if descends_after && sibling_after => {
            HasRelation::SubsequentSiblingDescendant
        }
        Combinator::NextSibling if descends_after => HasRelation::NextSiblingDescendant,
        Combinator::NextSibling if sibling_after => HasRelation::SubsequentSibling,
        Combinator::NextSibling => HasRelation::NextSibling,
        Combinator::SubsequentSibling if descends_after => HasRelation::SubsequentSiblingDescendant,
        Combinator::SubsequentSibling => HasRelation::SubsequentSibling,
    }
}

fn collect_relative_keys(
    relative: &RelativeSelector,
    keys: &mut std::collections::BTreeSet<String>,
) {
    for part in &relative.selector.parts {
        compound_keys(&part.compound, keys);
    }
    // tag-only relative selectors depend on structural mutations, not arbitrary attributes
}

fn effect_after_part(parts: &[SelectorPart], index: usize, parent_wide: bool) -> HasEffect {
    if parent_wide {
        return HasEffect::ParentSubtree;
    }
    let Some(next) = parts.get(index + 1) else {
        return HasEffect::SelfSubtree;
    };
    match next.combinator {
        Some(Combinator::NextSibling) => {
            let later_sibling = parts[index + 2..].iter().any(|part| {
                matches!(
                    part.combinator,
                    Some(Combinator::NextSibling | Combinator::SubsequentSibling)
                )
            });
            if later_sibling {
                HasEffect::FollowingSiblings
            } else {
                HasEffect::NextSibling
            }
        }
        Some(Combinator::SubsequentSibling) => HasEffect::FollowingSiblings,
        _ => HasEffect::SelfSubtree,
    }
}

fn collect_compound_has_anchors(
    compound: &CompoundSelector,
    effect: HasEffect,
    anchors: &mut Vec<HasAnchor>,
) {
    for class in &compound.pseudo_classes {
        match class {
            PseudoClass::Has(relatives) => {
                for relative in relatives {
                    let mut keys = std::collections::BTreeSet::new();
                    collect_relative_keys(relative, &mut keys);
                    anchors.push(HasAnchor {
                        tag: compound.tag.clone(),
                        id: compound.id.clone(),
                        classes: compound.classes.clone(),
                        relation: relative_has_relation(relative),
                        effect,
                        keys,
                    });
                }
            }
            PseudoClass::Not(list) | PseudoClass::Is(list) | PseudoClass::Where(list) => {
                for inner in list {
                    collect_selector_has_anchors(inner, effect, true, Some(compound), anchors);
                }
            }
            PseudoClass::NthChild(_, list) | PseudoClass::NthLastChild(_, list) => {
                for inner in list {
                    collect_selector_has_anchors(
                        inner,
                        HasEffect::ParentSubtree,
                        true,
                        None,
                        anchors,
                    );
                }
            }
            _ => {}
        }
    }
}

fn collect_selector_has_anchors(
    selector: &Selector,
    outer_effect: HasEffect,
    inside_functional: bool,
    outer_compound: Option<&CompoundSelector>,
    anchors: &mut Vec<HasAnchor>,
) {
    let last_idx = selector.parts.len().saturating_sub(1);
    for (index, part) in selector.parts.iter().enumerate() {
        let effect = if inside_functional && index == last_idx {
            outer_effect
        } else {
            let own = effect_after_part(
                &selector.parts,
                index,
                outer_effect == HasEffect::ParentSubtree,
            );
            match (own, outer_effect) {
                (HasEffect::ParentSubtree, _) | (_, HasEffect::ParentSubtree) => {
                    HasEffect::ParentSubtree
                }
                (HasEffect::FollowingSiblings, _) => HasEffect::FollowingSiblings,
                (HasEffect::NextSibling, _) => HasEffect::NextSibling,
                (HasEffect::SelfSubtree, _) => HasEffect::SelfSubtree,
            }
        };
        if inside_functional
            && index == last_idx
            && let Some(outer) = outer_compound
        {
            let mut merged = part.compound.clone();
            if merged.tag.is_none() {
                merged.tag.clone_from(&outer.tag);
            }
            if merged.id.is_none() {
                merged.id.clone_from(&outer.id);
            }
            for class in &outer.classes {
                if !merged.classes.contains(class) {
                    merged.classes.push(class.clone());
                }
            }
            collect_compound_has_anchors(&merged, effect, anchors);
        } else {
            collect_compound_has_anchors(&part.compound, effect, anchors);
        }
    }
}

fn has_anchors(rules: &[Rule], scope_chains: &[Box<[Rc<ScopeBlock>]>]) -> Option<Vec<HasAnchor>> {
    let mut anchors = Vec::new();
    for rule in rules {
        for selector in &rule.selectors {
            collect_selector_has_anchors(
                selector,
                HasEffect::SelfSubtree,
                false,
                None,
                &mut anchors,
            );
        }
        for scope in rule_scope_slice(rule, scope_chains) {
            for selector in scope
                .start
                .iter()
                .flatten()
                .chain(scope.end.iter().flatten())
            {
                collect_selector_has_anchors(
                    selector,
                    HasEffect::ParentSubtree,
                    false,
                    None,
                    &mut anchors,
                );
            }
        }
    }
    Some(anchors)
}

fn next_identity() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn reads_unversioned(rules: &[Rule], scope_chains: &[Box<[Rc<ScopeBlock>]>]) -> bool {
    all_rule_selectors(rules, scope_chains).any(Selector::reads_unversioned)
}

// how far past an element's own subtree a change to its attributes can restyle, so a layout
// can tell which kept boxes such a change leaves standing
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SelectorReach {
    // the element and what lies below it
    #[default]
    Subtree,
    // and its siblings with what lies below them, through + and ~ or an :nth-child() of S
    Siblings,
    // :has() can restyle an ancestor's sibling, so a change can reach anything
    Anywhere,
}

fn selector_reach(rules: &[Rule], scope_chains: &[Box<[Rc<ScopeBlock>]>]) -> SelectorReach {
    all_rule_selectors(rules, scope_chains)
        .map(Selector::reach)
        .max()
        .unwrap_or_default()
}

fn sibling_keys(
    rules: &[Rule],
    scope_chains: &[Box<[Rc<ScopeBlock>]>],
) -> std::collections::BTreeSet<String> {
    let mut keys = std::collections::BTreeSet::new();
    for selector in all_rule_selectors(rules, scope_chains) {
        selector.sibling_keys(&mut keys);
    }
    keys
}

fn styled_pseudo_elements(rules: &[Rule]) -> Vec<PseudoElement> {
    let mut found = Vec::new();
    for selector in rules.iter().flat_map(|rule| &rule.selectors) {
        if let Some(pseudo) = selector
            .parts
            .last()
            .and_then(|part| part.compound.pseudo_element)
            && !found.contains(&pseudo)
        {
            found.push(pseudo);
        }
    }
    found
}

fn is_zero_duration_list(value: &str) -> bool {
    let parts = split_top_level(value);
    !parts.is_empty()
        && parts.into_iter().all(|part| {
            let trimmed = part.trim();
            trimmed == "0" || parse_duration(&trimmed.to_ascii_lowercase()) == Some(0)
        })
}

fn rule_declares_transition(rule: &Rule) -> bool {
    rule.declarations.iter().any(|declaration| {
        declaration.property == "transition"
            || (matches!(
                declaration.property.as_str(),
                "transition-duration" | "transition-delay"
            ) && !is_zero_duration_list(&declaration.value))
    })
}

fn motion_rules(rules: &[Rule]) -> Vec<usize> {
    rules
        .iter()
        .enumerate()
        .filter(|(_, rule)| {
            !rule.starting_style
                && (rule_declares_transition(rule)
                    || rule.declarations.iter().any(|declaration| {
                        matches!(
                            declaration.property.as_str(),
                            "animation" | "animation-name"
                        )
                    }))
        })
        .map(|(index, _)| index)
        .collect()
}

fn custom_property_rules(rules: &[Rule]) -> Vec<usize> {
    rules
        .iter()
        .enumerate()
        .filter(|(_, rule)| {
            !rule.starting_style
                && rule
                    .declarations
                    .iter()
                    .any(|declaration| declaration.property.starts_with("--"))
        })
        .map(|(index, _)| index)
        .collect()
}

fn generated_content_rules(rules: &[Rule]) -> Vec<usize> {
    rules
        .iter()
        .enumerate()
        .filter(|(_, rule)| {
            !rule.starting_style
                && rule
                    .declarations
                    .iter()
                    .any(|declaration| declaration.property == "content")
                && rule.selectors.iter().any(|selector| {
                    selector
                        .parts
                        .last()
                        .is_some_and(|part| part.compound.pseudo_element.is_some())
                })
        })
        .map(|(index, _)| index)
        .collect()
}

fn root_element(document: &Document) -> Option<NodeId> {
    let top = document
        .element_children(document.root())
        .collect::<Vec<_>>();
    root_element_from(document, &top)
}

fn root_element_from(document: &Document, top: &[NodeId]) -> Option<NodeId> {
    top.iter()
        .copied()
        .find(|&node| {
            document
                .element(node)
                .is_some_and(|element| element.name == "html")
        })
        .or_else(|| {
            top.iter().copied().find(|&node| {
                document.element(node).is_some_and(|element| {
                    !matches!(
                        element.name.as_str(),
                        "head" | "style" | "script" | "link" | "meta" | "title"
                    )
                })
            })
        })
}

fn is_root_element(document: &Document, node: NodeId, state: &StyleState) -> bool {
    state.root.map_or_else(
        || document.document_element() == Some(node),
        |root| root == node,
    )
}

const STATE_FLAG_HOVER: u8 = 1 << 0;
const STATE_FLAG_FOCUS: u8 = 1 << 1;
const STATE_FLAG_ACTIVE: u8 = 1 << 2;
const STATE_FLAG_PART_HOVER: u8 = 1 << 3;
const SELECTOR_INDEX_MASK: u32 = 0x0fff_ffff;
const SELECTOR_FLAGS_SHIFT: u32 = 28;

#[inline]
fn active_state_flags(state: &StyleState) -> u8 {
    let forced = !state.forced.is_empty();
    let mut flags = 0_u8;
    if state.hovered.is_some() || forced {
        flags |= STATE_FLAG_HOVER;
    }
    if state.focused.is_some() || forced {
        flags |= STATE_FLAG_FOCUS;
    }
    if state.active.is_some() || forced {
        flags |= STATE_FLAG_ACTIVE;
    }
    if state.hovered_part.is_some() {
        flags |= STATE_FLAG_PART_HOVER;
    }
    flags
}

fn subject_state_flags(subject: &CompoundSelector) -> u8 {
    let mut flags = 0_u8;
    if subject.part_hover {
        flags |= STATE_FLAG_PART_HOVER;
    }
    for pseudo in &subject.pseudo_classes {
        match pseudo {
            PseudoClass::Hover => flags |= STATE_FLAG_HOVER,
            PseudoClass::Focus | PseudoClass::FocusVisible | PseudoClass::FocusWithin => {
                flags |= STATE_FLAG_FOCUS
            }
            PseudoClass::Active => flags |= STATE_FLAG_ACTIVE,
            _ => {}
        }
    }
    flags
}

#[derive(Clone, Copy, Debug)]
struct SelectorEntry {
    rule: u32,
    // low 28 bits hold the selector index inside the rule; top 4 bits hold required state flags
    selector_and_flags: u32,
    subject_class_bloom: u64,
    ancestor_bloom: u128,
}

impl SelectorEntry {
    #[inline]
    fn new(
        rule: usize,
        selector_index: usize,
        selector: &Selector,
        subject: &CompoundSelector,
    ) -> Self {
        let flags = u32::from(subject_state_flags(subject)) << SELECTOR_FLAGS_SHIFT;
        Self {
            rule: rule as u32,
            selector_and_flags: (selector_index as u32 & SELECTOR_INDEX_MASK) | flags,
            subject_class_bloom: subject.class_bloom,
            ancestor_bloom: selector.ancestor_bloom,
        }
    }

    #[inline]
    fn selector_index(self) -> usize {
        (self.selector_and_flags & SELECTOR_INDEX_MASK) as usize
    }

    #[inline]
    fn state_flags(self) -> u8 {
        (self.selector_and_flags >> SELECTOR_FLAGS_SHIFT) as u8
    }

    #[inline]
    fn passes_prefilter(
        self,
        elem_class_bloom: u64,
        node_ancestor_bloom: u128,
        active_flags: u8,
    ) -> bool {
        (elem_class_bloom & self.subject_class_bloom) == self.subject_class_bloom
            && (node_ancestor_bloom & self.ancestor_bloom) == self.ancestor_bloom
            && (self.state_flags() & !active_flags) == 0
    }
}

// selectors bucketed by their rightmost id, rarest class, tag, attribute or :root,
// partitioned by pseudo-element so normal cascades never visit pseudo-element rules
#[derive(Clone, Debug, Default)]
struct BucketSet {
    by_id: HashMap<String, Vec<SelectorEntry>>,
    by_class: HashMap<String, Vec<SelectorEntry>>,
    by_tag: HashMap<String, Vec<SelectorEntry>>,
    by_attr: HashMap<String, Vec<SelectorEntry>>,
    root_only: Vec<SelectorEntry>,
    universal: Vec<SelectorEntry>,
    class_bloom: u64,
    attr_bloom: u64,
}

impl BucketSet {
    fn has_candidates(&self, subject: &Element, is_root: bool) -> bool {
        if !self.universal.is_empty()
            || (is_root && !self.root_only.is_empty())
            || (!self.by_tag.is_empty() && self.by_tag.contains_key(&subject.name))
            || (!self.by_id.is_empty()
                && subject
                    .id_attr()
                    .is_some_and(|id| self.by_id.contains_key(id)))
            || ((subject.class_bloom() & self.class_bloom) != 0
                && subject
                    .classes()
                    .any(|class| self.by_class.contains_key(class)))
        {
            return true;
        }
        if (subject.attr_bloom() & self.attr_bloom) != 0 {
            if self.by_attr.len() <= subject.attrs.len() {
                return self.by_attr.keys().any(|name| subject.attr(name).is_some());
            }
            return subject.attrs.keys().any(|name| {
                self.by_attr.contains_key(name.as_str())
                    || (name.bytes().any(|byte| byte.is_ascii_uppercase())
                        && self.by_attr.contains_key(&name.to_ascii_lowercase()))
            });
        }
        false
    }

    fn any_candidate(
        &self,
        subject: &Element,
        is_root: bool,
        mut check: impl FnMut(SelectorEntry) -> bool,
    ) -> bool {
        if self.universal.iter().any(|&entry| check(entry)) {
            return true;
        }
        if is_root && self.root_only.iter().any(|&entry| check(entry)) {
            return true;
        }
        if !self.by_tag.is_empty()
            && let Some(bucket) = self.by_tag.get(&subject.name)
            && bucket.iter().any(|&entry| check(entry))
        {
            return true;
        }
        if !self.by_id.is_empty()
            && let Some(id) = subject.id_attr()
            && let Some(bucket) = self.by_id.get(id)
            && bucket.iter().any(|&entry| check(entry))
        {
            return true;
        }
        if (subject.class_bloom() & self.class_bloom) != 0 {
            for class in subject.classes() {
                if let Some(bucket) = self.by_class.get(class)
                    && bucket.iter().any(|&entry| check(entry))
                {
                    return true;
                }
            }
        }
        if (subject.attr_bloom() & self.attr_bloom) != 0 {
            if self.by_attr.len() <= subject.attrs.len() {
                for (name, bucket) in &self.by_attr {
                    if subject.attr(name).is_some() && bucket.iter().any(|&entry| check(entry)) {
                        return true;
                    }
                }
            } else {
                for name in subject.attrs.keys() {
                    let bucket = self.by_attr.get(name.as_str()).or_else(|| {
                        name.bytes()
                            .any(|byte| byte.is_ascii_uppercase())
                            .then(|| self.by_attr.get(&name.to_ascii_lowercase()))
                            .flatten()
                    });
                    if let Some(bucket) = bucket
                        && bucket.iter().any(|&entry| check(entry))
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn for_each_candidate(
        &self,
        subject: &Element,
        is_root: bool,
        mut visit: impl FnMut(SelectorEntry),
    ) {
        for &entry in &self.universal {
            visit(entry);
        }
        if is_root {
            for &entry in &self.root_only {
                visit(entry);
            }
        }
        if !self.by_tag.is_empty()
            && let Some(bucket) = self.by_tag.get(&subject.name)
        {
            for &entry in bucket {
                visit(entry);
            }
        }
        if !self.by_id.is_empty()
            && let Some(id) = subject.id_attr()
            && let Some(bucket) = self.by_id.get(id)
        {
            for &entry in bucket {
                visit(entry);
            }
        }
        if (subject.class_bloom() & self.class_bloom) != 0 {
            for class in subject.classes() {
                if let Some(bucket) = self.by_class.get(class) {
                    for &entry in bucket {
                        visit(entry);
                    }
                }
            }
        }
        if (subject.attr_bloom() & self.attr_bloom) != 0 {
            if self.by_attr.len() <= subject.attrs.len() {
                for (name, bucket) in &self.by_attr {
                    if subject.attr(name).is_some() {
                        for &entry in bucket {
                            visit(entry);
                        }
                    }
                }
            } else {
                for name in subject.attrs.keys() {
                    let bucket = self.by_attr.get(name.as_str()).or_else(|| {
                        name.bytes()
                            .any(|byte| byte.is_ascii_uppercase())
                            .then(|| self.by_attr.get(&name.to_ascii_lowercase()))
                            .flatten()
                    });
                    if let Some(bucket) = bucket {
                        for &entry in bucket {
                            visit(entry);
                        }
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
struct RuleIndex {
    normal: BucketSet,
    by_pseudo: HashMap<PseudoElement, BucketSet>,
}

impl RuleIndex {
    fn build(rules: &[Rule]) -> Self {
        let positions: Vec<usize> = rules
            .iter()
            .enumerate()
            .filter(|(_, rule)| !rule.starting_style)
            .map(|(index, _)| index)
            .collect();
        Self::build_subset(rules, &positions)
    }

    fn build_starting(rules: &[Rule]) -> Option<Self> {
        let positions: Vec<usize> = rules
            .iter()
            .enumerate()
            .filter(|(_, rule)| rule.starting_style)
            .map(|(index, _)| index)
            .collect();
        (!positions.is_empty()).then(|| Self::build_subset(rules, &positions))
    }

    fn build_subset(rules: &[Rule], positions: &[usize]) -> Self {
        // count class occurrences on subjects first so multi-class subjects bucket under their rarest class
        let mut class_counts: HashMap<&str, usize> = HashMap::default();
        for &position in positions {
            for selector in &rules[position].selectors {
                if let Some(subject) = selector.parts.last().map(|part| &part.compound)
                    && subject.id.is_none()
                    && subject.classes.len() > 1
                {
                    for class in &subject.classes {
                        *class_counts.entry(class.as_str()).or_insert(0) += 1;
                    }
                }
            }
        }
        if !class_counts.is_empty() {
            for &position in positions {
                for selector in &rules[position].selectors {
                    if let Some(subject) = selector.parts.last().map(|part| &part.compound)
                        && subject.id.is_none()
                        && subject.classes.len() == 1
                        && let Some(count) = class_counts.get_mut(subject.classes[0].as_str())
                    {
                        *count += 1;
                    }
                }
            }
        }
        let mut index = Self::default();
        for &position in positions {
            let rule = &rules[position];
            for (selector_index, selector) in rule.selectors.iter().enumerate() {
                let Some(subject) = selector.parts.last().map(|part| &part.compound) else {
                    continue;
                };
                if subject.shadow_pseudo.is_some() {
                    continue;
                }
                let entry = SelectorEntry::new(position, selector_index, selector, subject);
                let target = match subject.pseudo_element {
                    None => &mut index.normal,
                    Some(pseudo) => index.by_pseudo.entry(pseudo).or_default(),
                };
                if let Some(id) = subject.id.as_ref() {
                    target.by_id.entry(id.clone()).or_default().push(entry);
                } else if !subject.classes.is_empty() {
                    let chosen = if subject.classes.len() == 1 {
                        &subject.classes[0]
                    } else {
                        subject
                            .classes
                            .iter()
                            .min_by_key(|class| {
                                class_counts.get(class.as_str()).copied().unwrap_or(0)
                            })
                            .unwrap_or(&subject.classes[0])
                    };
                    target.class_bloom |= crate::dom::class_bloom_mask(chosen);
                    target
                        .by_class
                        .entry(chosen.clone())
                        .or_default()
                        .push(entry);
                } else if let Some(tag) = subject.tag.as_ref() {
                    target.by_tag.entry(tag.clone()).or_default().push(entry);
                } else if let Some(attribute) = subject.attributes.first() {
                    let (AttributeSelector::Exists(name) | AttributeSelector::Match { name, .. }) =
                        attribute;
                    let lower = name.to_ascii_lowercase();
                    target.attr_bloom |= crate::dom::attr_bloom_mask(&lower);
                    target.by_attr.entry(lower).or_default().push(entry);
                } else if subject
                    .pseudo_classes
                    .iter()
                    .any(|class| matches!(class, PseudoClass::Root))
                {
                    target.root_only.push(entry);
                } else {
                    target.universal.push(entry);
                }
            }
        }
        index
    }

    #[inline]
    fn buckets(&self, pseudo: Option<PseudoElement>) -> Option<&BucketSet> {
        match pseudo {
            None => Some(&self.normal),
            Some(pseudo) => self.by_pseudo.get(&pseudo),
        }
    }

    fn has_candidates(
        &self,
        subject: &Element,
        pseudo: Option<PseudoElement>,
        is_root: bool,
    ) -> bool {
        self.buckets(pseudo)
            .is_some_and(|buckets| buckets.has_candidates(subject, is_root))
    }

    fn any_candidate(
        &self,
        subject: &Element,
        pseudo: Option<PseudoElement>,
        is_root: bool,
        check: impl FnMut(SelectorEntry) -> bool,
    ) -> bool {
        self.buckets(pseudo)
            .is_some_and(|buckets| buckets.any_candidate(subject, is_root, check))
    }

    fn rule_candidates(
        &self,
        subject: &Element,
        pseudo: Option<PseudoElement>,
        is_root: bool,
    ) -> Vec<usize> {
        let Some(buckets) = self.buckets(pseudo) else {
            return Vec::new();
        };
        let mut rules = Vec::new();
        buckets.for_each_candidate(subject, is_root, |entry| rules.push(entry.rule as usize));
        rules.sort_unstable();
        rules.dedup();
        rules
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyntaxComponent {
    Length,
    Number,
    Percentage,
    Color,
    Angle,
    Integer,
    LengthPercentage,
    Time,
    TransformFunction,
    CustomIdent,
    Ident(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntaxMultiplier {
    Space,
    Comma,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PropertySyntax {
    Universal,
    Component(SyntaxComponent),
    Alternation(Vec<SyntaxComponent>),
    List(SyntaxComponent, SyntaxMultiplier),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PropertyRegistration {
    pub name: String,
    pub syntax: PropertySyntax,
    pub inherits: bool,
    pub initial_value: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropertyRegistrationError {
    InvalidName,
    InvalidSyntax,
    MissingInitialValue,
    InvalidInitialValue,
    AlreadyRegistered,
}

impl std::fmt::Display for PropertyRegistrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidName => f.write_str("invalid custom property name"),
            Self::InvalidSyntax => f.write_str("invalid @property syntax"),
            Self::MissingInitialValue => f.write_str("missing initial-value"),
            Self::InvalidInitialValue => f.write_str("invalid initial-value"),
            Self::AlreadyRegistered => f.write_str("custom property already registered"),
        }
    }
}

fn is_valid_custom_property_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("--") else {
        return false;
    };
    !rest.is_empty()
        && !rest.chars().any(|c| {
            c.is_ascii_whitespace() || matches!(c, ':' | ';' | '{' | '}' | '(' | ')' | ',')
        })
}

fn parse_syntax_component(token: &str) -> Option<SyntaxComponent> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(inner) = trimmed.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
        return match inner.to_ascii_lowercase().as_str() {
            "length" => Some(SyntaxComponent::Length),
            "number" => Some(SyntaxComponent::Number),
            "percentage" => Some(SyntaxComponent::Percentage),
            "color" => Some(SyntaxComponent::Color),
            "angle" => Some(SyntaxComponent::Angle),
            "integer" => Some(SyntaxComponent::Integer),
            "length-percentage" => Some(SyntaxComponent::LengthPercentage),
            "time" => Some(SyntaxComponent::Time),
            "transform-function" => Some(SyntaxComponent::TransformFunction),
            "custom-ident" => Some(SyntaxComponent::CustomIdent),
            _ => None,
        };
    }
    // bare custom identifier literal in syntax definition
    if !trimmed.starts_with("--")
        && !trimmed.chars().any(|c| {
            c.is_ascii_whitespace() || matches!(c, '<' | '>' | '|' | '+' | '#' | '*' | '(' | ')')
        })
        && !CSS_WIDE_KEYWORDS.contains(&trimmed.to_ascii_lowercase().as_str())
    {
        return Some(SyntaxComponent::Ident(trimmed.to_string()));
    }
    None
}

pub fn parse_property_syntax(raw: &str) -> Option<PropertySyntax> {
    let trimmed = raw.trim();
    if trimmed == "*" {
        return Some(PropertySyntax::Universal);
    }
    if trimmed.contains('|') {
        let mut parts = Vec::new();
        for piece in trimmed.split('|') {
            let comp = parse_syntax_component(piece)?;
            parts.push(comp);
        }
        return (!parts.is_empty()).then_some(PropertySyntax::Alternation(parts));
    }
    if let Some(base) = trimmed.strip_suffix('+') {
        let comp = parse_syntax_component(base)?;
        return Some(PropertySyntax::List(comp, SyntaxMultiplier::Space));
    }
    if let Some(base) = trimmed.strip_suffix('#') {
        let comp = parse_syntax_component(base)?;
        return Some(PropertySyntax::List(comp, SyntaxMultiplier::Comma));
    }
    parse_syntax_component(trimmed).map(PropertySyntax::Component)
}

fn eval_simple_calc(expr: &str) -> Option<f32> {
    let inner = expr
        .trim()
        .strip_prefix("calc(")
        .or_else(|| expr.trim().strip_prefix("CALC("))?
        .strip_suffix(')')?
        .trim();
    eval_calc_expr(inner)
}

fn eval_calc_expr(expr: &str) -> Option<f32> {
    let s = expr.trim();
    if s.is_empty() {
        return None;
    }
    // scan for top-level + or - (rightmost for left-associativity)
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut split_add = None;
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b')' => depth += 1,
            b'(' => depth = depth.saturating_sub(1),
            b'+' | b'-'
                if depth == 0
                    && i > 0
                    && bytes[i - 1].is_ascii_whitespace()
                    && bytes.get(i + 1).is_some_and(u8::is_ascii_whitespace) =>
            {
                split_add = Some((i, bytes[i]));
                break;
            }
            _ => {}
        }
    }
    if let Some((pos, op)) = split_add {
        let l = eval_calc_expr(&s[..pos])?;
        let r = eval_calc_expr(&s[pos + 1..])?;
        let out = if op == b'+' { l + r } else { l - r };
        return out.is_finite().then_some(out);
    }
    let mut split_mul = None;
    depth = 0;
    i = bytes.len();
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b')' => depth += 1,
            b'(' => depth = depth.saturating_sub(1),
            b'*' | b'/' if depth == 0 => {
                split_mul = Some((i, bytes[i]));
                break;
            }
            _ => {}
        }
    }
    if let Some((pos, op)) = split_mul {
        let l = eval_calc_expr(&s[..pos])?;
        let r = eval_calc_expr(&s[pos + 1..])?;
        let out = if op == b'*' {
            l * r
        } else if r.abs() > f32::EPSILON {
            l / r
        } else {
            return None;
        };
        return out.is_finite().then_some(out);
    }
    if s.starts_with('(') && s.ends_with(')') {
        return eval_calc_expr(&s[1..s.len() - 1]);
    }
    s.parse::<f32>().ok().filter(|v| v.is_finite())
}

pub(crate) fn parse_registered_number(value: &str) -> Option<f32> {
    let trimmed = value.trim();
    if let Ok(v) = trimmed.parse::<f32>()
        && v.is_finite()
    {
        return Some(v);
    }
    eval_simple_calc(trimmed)
}

pub(crate) fn parse_registered_percentage(value: &str) -> Option<f32> {
    let trimmed = value.trim();
    if let Some(num) = trimmed.strip_suffix('%') {
        let v = num.trim().parse::<f32>().ok()?;
        return v.is_finite().then_some(v);
    }
    if let Some(inner) = trimmed
        .strip_prefix("calc(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let stripped = inner.replace('%', "");
        if inner.contains('%') {
            return eval_calc_expr(&stripped);
        }
    }
    None
}

pub(crate) fn parse_registered_angle_deg(value: &str) -> Option<f32> {
    let trimmed = value.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(v) = lower.strip_suffix("deg") {
        let n = v.trim().parse::<f32>().ok()?;
        return n.is_finite().then_some(n);
    }
    if let Some(v) = lower.strip_suffix("grad") {
        let n = v.trim().parse::<f32>().ok()?;
        return n.is_finite().then_some(n * 0.9);
    }
    if let Some(v) = lower.strip_suffix("rad") {
        let n = v.trim().parse::<f32>().ok()?;
        return n.is_finite().then_some(n.to_degrees());
    }
    if let Some(v) = lower.strip_suffix("turn") {
        let n = v.trim().parse::<f32>().ok()?;
        return n.is_finite().then_some(n * 360.0);
    }
    if lower == "0" || lower == "+0" || lower == "-0" {
        return Some(0.0);
    }
    if let Some(inner) = lower
        .strip_prefix("calc(")
        .and_then(|s| s.strip_suffix(')'))
        && inner.contains("deg")
    {
        let stripped = inner.replace("deg", "");
        return eval_calc_expr(&stripped);
    }
    None
}

pub(crate) fn parse_registered_time_ms(value: &str) -> Option<f32> {
    let lower = value.trim().to_ascii_lowercase();
    if let Some(ms) = lower.strip_suffix("ms") {
        let n = ms.trim().parse::<f32>().ok()?;
        return n.is_finite().then_some(n);
    }
    if let Some(s) = lower.strip_suffix('s') {
        let n = s.trim().parse::<f32>().ok()?;
        return n.is_finite().then_some(n * 1000.0);
    }
    None
}

fn format_clean_number(v: f32) -> String {
    let v = if v == 0.0 { 0.0 } else { v };
    format!("{v}")
}

fn validate_syntax_component(
    comp: &SyntaxComponent,
    value: &str,
    require_independent: bool,
    font_size: f32,
) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    match comp {
        SyntaxComponent::Number => {
            let v = parse_registered_number(trimmed)?;
            Some(format_clean_number(v))
        }
        SyntaxComponent::Integer => {
            if let Ok(v) = trimmed.parse::<i64>() {
                return Some(format!("{v}"));
            }
            if trimmed.to_ascii_lowercase().starts_with("calc(") {
                let v = eval_simple_calc(trimmed)?;
                return Some(format!("{}", v.round() as i64));
            }
            None
        }
        SyntaxComponent::Percentage => {
            let v = parse_registered_percentage(trimmed)?;
            Some(format!("{}%", format_clean_number(v)))
        }
        SyntaxComponent::Angle => {
            let deg = parse_registered_angle_deg(trimmed)?;
            Some(format!("{}deg", format_clean_number(deg)))
        }
        SyntaxComponent::Length => {
            let len = parse_length(trimmed)?;
            if len.has_percent() {
                return None;
            }
            if require_independent {
                let terms = len.as_terms()?;
                if terms.em != 0.0
                    || terms.rem != 0.0
                    || terms.viewport_width != 0.0
                    || terms.viewport_height != 0.0
                    || terms.zero_width != 0.0
                {
                    return None;
                }
                return Some(format!("{}px", format_clean_number(terms.px)));
            }
            let px = len.resolve(0.0, font_size)?;
            Some(format!("{}px", format_clean_number(px)))
        }
        SyntaxComponent::LengthPercentage => {
            let len = parse_length(trimmed)?;
            if require_independent {
                let terms = len.as_terms()?;
                if terms.em != 0.0
                    || terms.rem != 0.0
                    || terms.viewport_width != 0.0
                    || terms.viewport_height != 0.0
                    || terms.zero_width != 0.0
                {
                    return None;
                }
                let px = terms.px;
                let pct = terms.percent;
                if pct.abs() < 1e-6 {
                    return Some(format!("{}px", format_clean_number(px)));
                }
                if px.abs() < 1e-6 {
                    return Some(format!("{}%", format_clean_number(pct)));
                }
                return Some(if pct < 0.0 {
                    format!(
                        "calc({}px - {}%)",
                        format_clean_number(px),
                        format_clean_number(-pct)
                    )
                } else {
                    format!(
                        "calc({}px + {}%)",
                        format_clean_number(px),
                        format_clean_number(pct)
                    )
                });
            }
            if let Some(terms) = len.as_terms() {
                let px = Length::from_terms(LengthTerms {
                    percent: 0.0,
                    ..terms
                })
                .resolve(0.0, font_size)
                .unwrap_or(terms.px);
                let pct = terms.percent;
                if pct.abs() < 1e-6 {
                    return Some(format!("{}px", format_clean_number(px)));
                }
                if px.abs() < 1e-6 {
                    return Some(format!("{}%", format_clean_number(pct)));
                }
                return Some(if pct < 0.0 {
                    format!(
                        "calc({}px - {}%)",
                        format_clean_number(px),
                        format_clean_number(-pct)
                    )
                } else {
                    format!(
                        "calc({}px + {}%)",
                        format_clean_number(px),
                        format_clean_number(pct)
                    )
                });
            }
            Some(trimmed.to_string())
        }
        SyntaxComponent::Color => {
            if trimmed.eq_ignore_ascii_case("currentcolor") {
                return Some("currentcolor".to_string());
            }
            let color = Color::parse(trimmed)?;
            Some(format!(
                "#{:02x}{:02x}{:02x}{:02x}",
                color.red, color.green, color.blue, color.alpha
            ))
        }
        SyntaxComponent::Time => {
            let ms = parse_registered_time_ms(trimmed)?;
            Some(format!("{}ms", format_clean_number(ms)))
        }
        SyntaxComponent::TransformFunction => {
            crate::transform::parse_transform_list(trimmed)?;
            Some(trimmed.to_string())
        }
        SyntaxComponent::CustomIdent => {
            if !trimmed.chars().any(char::is_whitespace)
                && !CSS_WIDE_KEYWORDS.contains(&trimmed.to_ascii_lowercase().as_str())
            {
                Some(trimmed.to_string())
            } else {
                None
            }
        }
        SyntaxComponent::Ident(expected) => (trimmed == expected).then(|| trimmed.to_string()),
    }
}

fn validate_registered_value(
    syntax: &PropertySyntax,
    value: &str,
    require_independent: bool,
    font_size: f32,
) -> Option<String> {
    let trimmed = value.trim();
    if require_independent
        && !matches!(syntax, PropertySyntax::Universal)
        && (trimmed.is_empty()
            || find_var_function(trimmed).is_some()
            || css_wide_keyword(trimmed).is_some())
    {
        return None;
    }
    match syntax {
        PropertySyntax::Universal => Some(value.to_string()),
        PropertySyntax::Component(comp) => {
            validate_syntax_component(comp, trimmed, require_independent, font_size)
        }
        PropertySyntax::Alternation(comps) => comps.iter().find_map(|comp| {
            validate_syntax_component(comp, trimmed, require_independent, font_size)
        }),
        PropertySyntax::List(comp, mult) => {
            let (parts, sep) = match mult {
                SyntaxMultiplier::Space => (split_words(trimmed), " "),
                SyntaxMultiplier::Comma => (split_top_level(trimmed), ", "),
            };
            if parts.is_empty() {
                return None;
            }
            parts
                .into_iter()
                .map(|part| validate_syntax_component(comp, part, require_independent, font_size))
                .collect::<Option<Vec<_>>>()
                .map(|vals| vals.join(sep))
        }
    }
}

pub fn parse_property_registration(
    name: &str,
    syntax_raw: &str,
    inherits: bool,
    initial_value: Option<&str>,
) -> Result<PropertyRegistration, PropertyRegistrationError> {
    let name = name.trim();
    if !is_valid_custom_property_name(name) {
        return Err(PropertyRegistrationError::InvalidName);
    }
    let syntax =
        parse_property_syntax(syntax_raw).ok_or(PropertyRegistrationError::InvalidSyntax)?;
    let validated_initial = match initial_value {
        Some(raw) => Some(
            validate_registered_value(&syntax, raw, true, 16.0)
                .ok_or(PropertyRegistrationError::InvalidInitialValue)?,
        ),
        None => {
            if matches!(syntax, PropertySyntax::Universal) {
                None
            } else {
                return Err(PropertyRegistrationError::MissingInitialValue);
            }
        }
    };
    Ok(PropertyRegistration {
        name: name.to_string(),
        syntax,
        inherits,
        initial_value: validated_initial,
    })
}

fn parse_property_rule(prelude: &str, body: &str) -> Option<PropertyRegistration> {
    let name = prelude.trim();
    if !is_valid_custom_property_name(name) {
        return None;
    }
    let declarations = parse_declarations(body, Some(&mut Vec::new())).ok()?;
    let mut syntax: Option<&str> = None;
    let mut inherits: Option<bool> = None;
    let mut initial_value: Option<&str> = None;
    for decl in &declarations {
        if decl.important {
            continue;
        }
        match decl.property.as_str() {
            "syntax" => {
                let raw = decl.value.trim();
                let unquoted = (raw.len() >= 2
                    && ((raw.starts_with('"') && raw.ends_with('"'))
                        || (raw.starts_with('\'') && raw.ends_with('\''))))
                .then(|| &raw[1..raw.len() - 1]);
                syntax = unquoted;
            }
            "inherits" => {
                inherits = match decl.value.trim().to_ascii_lowercase().as_str() {
                    "true" => Some(true),
                    "false" => Some(false),
                    _ => None,
                };
            }
            "initial-value" => {
                initial_value = Some(decl.value.as_str());
            }
            _ => {}
        }
    }
    parse_property_registration(name, syntax?, inherits?, initial_value).ok()
}

#[derive(Clone, Debug)]
struct Keyframes {
    name: String,
    stops: Vec<KeyframeStop>,
}

#[derive(Clone, Debug)]
struct KeyframeStop {
    progress: f32,
    declarations: Vec<Declaration>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Timing {
    Linear,
    CubicBezier(f32, f32, f32, f32),
    Steps(u32, StepPosition),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepPosition {
    Start,
    End,
    None,
    Both,
}

impl Timing {
    pub(crate) const EASE: Self = Self::CubicBezier(0.25, 0.1, 0.25, 1.0);

    pub(crate) fn apply(self, progress: f32) -> f32 {
        let progress = progress.clamp(0.0, 1.0);
        match self {
            Self::Linear => progress,
            Self::CubicBezier(x1, y1, x2, y2) => cubic_bezier(x1, y1, x2, y2, progress),
            Self::Steps(count, position) => {
                let count = count.max(1) as f32;
                let (jumps, offset) = match position {
                    StepPosition::End => (count, 0.0),
                    StepPosition::Start => (count, 1.0),
                    StepPosition::None => ((count - 1.0).max(1.0), 0.0),
                    StepPosition::Both => (count + 1.0, 1.0),
                };
                if progress >= 1.0 {
                    return 1.0;
                }
                (((progress * count).floor() + offset) / jumps).clamp(0.0, 1.0)
            }
        }
    }
}

// solves x(t) = progress on the curve from (0, 0) to (1, 1), then returns y(t)
fn cubic_bezier(x1: f32, y1: f32, x2: f32, y2: f32, progress: f32) -> f32 {
    let curve = |a: f32, b: f32, t: f32| {
        let inverse = 1.0 - t;
        3.0 * inverse * inverse * t * a + 3.0 * inverse * t * t * b + t * t * t
    };
    let slope = |a: f32, b: f32, t: f32| {
        let inverse = 1.0 - t;
        3.0 * inverse * inverse * a + 6.0 * inverse * t * (b - a) + 3.0 * t * t * (1.0 - b)
    };
    let mut t = progress;
    for _ in 0..8 {
        let error = curve(x1, x2, t) - progress;
        if error.abs() < 1e-6 {
            return curve(y1, y2, t);
        }
        let derivative = slope(x1, x2, t);
        if derivative.abs() < 1e-6 {
            break;
        }
        t = (t - error / derivative).clamp(0.0, 1.0);
    }
    // bisection when Newton steps stall on a flat stretch
    let (mut low, mut high) = (0.0_f32, 1.0_f32);
    t = progress;
    for _ in 0..32 {
        let x = curve(x1, x2, t);
        if (x - progress).abs() < 1e-6 {
            break;
        }
        if x < progress {
            low = t;
        } else {
            high = t;
        }
        t = (low + high) / 2.0;
    }
    curve(y1, y2, t)
}

pub(crate) fn parse_timing(value: &str) -> Option<Timing> {
    let lowered = value.trim().to_ascii_lowercase();
    let arguments = |name: &str| {
        lowered
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('('))
            .and_then(|rest| rest.strip_suffix(')'))
            .map(|inner| inner.split(',').map(str::trim).collect::<Vec<_>>())
    };
    Some(match lowered.as_str() {
        "linear" => Timing::Linear,
        "ease" => Timing::EASE,
        "ease-in" => Timing::CubicBezier(0.42, 0.0, 1.0, 1.0),
        "ease-out" => Timing::CubicBezier(0.0, 0.0, 0.58, 1.0),
        "ease-in-out" => Timing::CubicBezier(0.42, 0.0, 0.58, 1.0),
        "step-start" => Timing::Steps(1, StepPosition::Start),
        "step-end" => Timing::Steps(1, StepPosition::End),
        _ => {
            if let Some(values) = arguments("cubic-bezier") {
                let numbers = values
                    .iter()
                    .map(|value| value.parse::<f32>().ok().filter(|value| value.is_finite()))
                    .collect::<Option<Vec<_>>>()?;
                let [x1, y1, x2, y2] = numbers.as_slice() else {
                    return None;
                };
                // the x coordinates must stay inside the unit interval
                if !(0.0..=1.0).contains(x1) || !(0.0..=1.0).contains(x2) {
                    return None;
                }
                Timing::CubicBezier(*x1, *y1, *x2, *y2)
            } else {
                let values = arguments("steps")?;
                let count = values
                    .first()?
                    .parse::<u32>()
                    .ok()
                    .filter(|count| *count > 0)?;
                let position = match values.get(1).copied() {
                    None | Some("end") | Some("jump-end") => StepPosition::End,
                    Some("start") | Some("jump-start") => StepPosition::Start,
                    Some("jump-none") if count > 1 => StepPosition::None,
                    Some("jump-both") => StepPosition::Both,
                    _ => return None,
                };
                Timing::Steps(count, position)
            }
        }
    })
}

// the properties a transition can drive in this engine; packed u16 keeps BTreeMap keys small and branchless
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct AnimatableProperty(u16);

#[allow(non_upper_case_globals)]
impl AnimatableProperty {
    pub(crate) const All: Self = Self(0);
    pub(crate) const Background: Self = Self(1);
    pub(crate) const Border: Self = Self(2);
    pub(crate) const BorderTop: Self = Self(3);
    pub(crate) const BorderRight: Self = Self(4);
    pub(crate) const BorderBottom: Self = Self(5);
    pub(crate) const BorderLeft: Self = Self(6);
    pub(crate) const BorderColor: Self = Self(7);
    pub(crate) const BorderRadius: Self = Self(8);
    pub(crate) const BorderWidth: Self = Self(9);
    pub(crate) const Margin: Self = Self(10);
    pub(crate) const Padding: Self = Self(11);
    pub(crate) const Inset: Self = Self(12);
    pub(crate) const Gap: Self = Self(13);
    pub(crate) const Flex: Self = Self(14);
    pub(crate) const Outline: Self = Self(15);
    pub(crate) const Color: Self = Self(16);
    pub(crate) const BackgroundColor: Self = Self(17);
    pub(crate) const BackgroundImage: Self = Self(18);
    pub(crate) const BackgroundPosition: Self = Self(19);
    pub(crate) const BackgroundSize: Self = Self(20);
    pub(crate) const BorderTopColor: Self = Self(21);
    pub(crate) const BorderRightColor: Self = Self(22);
    pub(crate) const BorderBottomColor: Self = Self(23);
    pub(crate) const BorderLeftColor: Self = Self(24);
    pub(crate) const BorderTopWidth: Self = Self(25);
    pub(crate) const BorderRightWidth: Self = Self(26);
    pub(crate) const BorderBottomWidth: Self = Self(27);
    pub(crate) const BorderLeftWidth: Self = Self(28);
    pub(crate) const BorderTopLeftRadius: Self = Self(29);
    pub(crate) const BorderTopRightRadius: Self = Self(30);
    pub(crate) const BorderBottomRightRadius: Self = Self(31);
    pub(crate) const BorderBottomLeftRadius: Self = Self(32);
    pub(crate) const OutlineColor: Self = Self(33);
    pub(crate) const OutlineWidth: Self = Self(34);
    pub(crate) const OutlineOffset: Self = Self(35);
    pub(crate) const BoxShadow: Self = Self(36);
    pub(crate) const TextShadow: Self = Self(37);
    pub(crate) const Opacity: Self = Self(38);
    pub(crate) const Width: Self = Self(39);
    pub(crate) const Height: Self = Self(40);
    pub(crate) const MinWidth: Self = Self(41);
    pub(crate) const MaxWidth: Self = Self(42);
    pub(crate) const MinHeight: Self = Self(43);
    pub(crate) const MaxHeight: Self = Self(44);
    pub(crate) const MarginTop: Self = Self(45);
    pub(crate) const MarginRight: Self = Self(46);
    pub(crate) const MarginBottom: Self = Self(47);
    pub(crate) const MarginLeft: Self = Self(48);
    pub(crate) const PaddingTop: Self = Self(49);
    pub(crate) const PaddingRight: Self = Self(50);
    pub(crate) const PaddingBottom: Self = Self(51);
    pub(crate) const PaddingLeft: Self = Self(52);
    pub(crate) const Top: Self = Self(53);
    pub(crate) const Right: Self = Self(54);
    pub(crate) const Bottom: Self = Self(55);
    pub(crate) const Left: Self = Self(56);
    pub(crate) const RowGap: Self = Self(57);
    pub(crate) const ColumnGap: Self = Self(58);
    pub(crate) const FlexGrow: Self = Self(59);
    pub(crate) const FlexShrink: Self = Self(60);
    pub(crate) const FlexBasis: Self = Self(61);
    pub(crate) const ZIndex: Self = Self(62);
    pub(crate) const LetterSpacing: Self = Self(63);
    pub(crate) const FontSize: Self = Self(64);
    pub(crate) const LineHeight: Self = Self(65);
    pub(crate) const Transform: Self = Self(66);
    pub(crate) const TransformOrigin: Self = Self(67);
    pub(crate) const Translate: Self = Self(68);
    pub(crate) const Rotate: Self = Self(69);
    pub(crate) const Scale: Self = Self(70);
    pub(crate) const Perspective: Self = Self(71);
    pub(crate) const ClipPath: Self = Self(72);
    pub(crate) const Visibility: Self = Self(73);
    pub(crate) const AllDiscrete: Self = Self(74);
    pub(crate) const Display: Self = Self(75);
    pub(crate) const Overlay: Self = Self(76);
    pub(crate) const ContentVisibility: Self = Self(77);
    pub(crate) const Position: Self = Self(78);
    pub(crate) const FlexDirection: Self = Self(79);
    pub(crate) const JustifyContent: Self = Self(80);
    pub(crate) const AlignItems: Self = Self(81);
    pub(crate) const AlignSelf: Self = Self(82);
    pub(crate) const TextAlign: Self = Self(83);
    pub(crate) const Overflow: Self = Self(84);
    pub(crate) const PointerEvents: Self = Self(85);
    pub(crate) const UserSelect: Self = Self(86);
    pub(crate) const Float: Self = Self(87);
    pub(crate) const Clear: Self = Self(88);
    pub(crate) const BoxSizing: Self = Self(89);
    pub(crate) const WhiteSpace: Self = Self(90);
    pub(crate) const Cursor: Self = Self(91);
    pub(crate) const MixBlendMode: Self = Self(92);
    pub(crate) const Isolation: Self = Self(93);
    pub(crate) const ObjectFit: Self = Self(94);

    const DISCRETE_FIRST: u16 = 75;
    const DISCRETE_LAST: u16 = 94;
    const CUSTOM_BASE: u16 = 256;
    const FIRST: Self = Self(0);
    const LAST: Self = Self(u16::MAX);
    const CUSTOM_FIRST: Self = Self(Self::CUSTOM_BASE);
    const CUSTOM_LAST: Self = Self(u16::MAX);

    #[inline]
    pub(crate) const fn is_custom(self) -> bool {
        self.0 >= Self::CUSTOM_BASE
    }

    #[inline]
    pub(crate) const fn is_discrete(self) -> bool {
        self.0 >= Self::DISCRETE_FIRST && self.0 <= Self::DISCRETE_LAST
    }
}

const ANIMATABLE_NAMES: [&str; 95] = [
    "all",
    "background",
    "border",
    "border-top",
    "border-right",
    "border-bottom",
    "border-left",
    "border-color",
    "border-radius",
    "border-width",
    "margin",
    "padding",
    "inset",
    "gap",
    "flex",
    "outline",
    "color",
    "background-color",
    "background-image",
    "background-position",
    "background-size",
    "border-top-color",
    "border-right-color",
    "border-bottom-color",
    "border-left-color",
    "border-top-width",
    "border-right-width",
    "border-bottom-width",
    "border-left-width",
    "border-top-left-radius",
    "border-top-right-radius",
    "border-bottom-right-radius",
    "border-bottom-left-radius",
    "outline-color",
    "outline-width",
    "outline-offset",
    "box-shadow",
    "text-shadow",
    "opacity",
    "width",
    "height",
    "min-width",
    "max-width",
    "min-height",
    "max-height",
    "margin-top",
    "margin-right",
    "margin-bottom",
    "margin-left",
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
    "top",
    "right",
    "bottom",
    "left",
    "row-gap",
    "column-gap",
    "flex-grow",
    "flex-shrink",
    "flex-basis",
    "z-index",
    "letter-spacing",
    "font-size",
    "line-height",
    "transform",
    "transform-origin",
    "translate",
    "rotate",
    "scale",
    "perspective",
    "clip-path",
    "visibility",
    "all",
    "display",
    "overlay",
    "content-visibility",
    "position",
    "flex-direction",
    "justify-content",
    "align-items",
    "align-self",
    "text-align",
    "overflow",
    "pointer-events",
    "user-select",
    "float",
    "clear",
    "box-sizing",
    "white-space",
    "cursor",
    "mix-blend-mode",
    "isolation",
    "object-fit",
];

const ANIMATABLE_SHORTHANDS: [(AnimatableProperty, &str); 16] = [
    (AnimatableProperty::Background, "background"),
    (AnimatableProperty::Border, "border"),
    (AnimatableProperty::BorderTop, "border-top"),
    (AnimatableProperty::BorderRight, "border-right"),
    (AnimatableProperty::BorderBottom, "border-bottom"),
    (AnimatableProperty::BorderLeft, "border-left"),
    (AnimatableProperty::BorderColor, "border-color"),
    (AnimatableProperty::BorderRadius, "border-radius"),
    (AnimatableProperty::BorderWidth, "border-width"),
    (AnimatableProperty::Margin, "margin"),
    (AnimatableProperty::Padding, "padding"),
    (AnimatableProperty::Inset, "inset"),
    (AnimatableProperty::Gap, "gap"),
    (AnimatableProperty::Gap, "grid-gap"),
    (AnimatableProperty::Flex, "flex"),
    (AnimatableProperty::Outline, "outline"),
];

const ANIMATABLE_LONGHANDS: [(AnimatableProperty, &str); 58] = [
    (AnimatableProperty::Color, "color"),
    (AnimatableProperty::BackgroundColor, "background-color"),
    (AnimatableProperty::BackgroundImage, "background-image"),
    (
        AnimatableProperty::BackgroundPosition,
        "background-position",
    ),
    (AnimatableProperty::BackgroundSize, "background-size"),
    (AnimatableProperty::BorderTopColor, "border-top-color"),
    (AnimatableProperty::BorderRightColor, "border-right-color"),
    (AnimatableProperty::BorderBottomColor, "border-bottom-color"),
    (AnimatableProperty::BorderLeftColor, "border-left-color"),
    (AnimatableProperty::BorderTopWidth, "border-top-width"),
    (AnimatableProperty::BorderRightWidth, "border-right-width"),
    (AnimatableProperty::BorderBottomWidth, "border-bottom-width"),
    (AnimatableProperty::BorderLeftWidth, "border-left-width"),
    (
        AnimatableProperty::BorderTopLeftRadius,
        "border-top-left-radius",
    ),
    (
        AnimatableProperty::BorderTopRightRadius,
        "border-top-right-radius",
    ),
    (
        AnimatableProperty::BorderBottomRightRadius,
        "border-bottom-right-radius",
    ),
    (
        AnimatableProperty::BorderBottomLeftRadius,
        "border-bottom-left-radius",
    ),
    (AnimatableProperty::OutlineColor, "outline-color"),
    (AnimatableProperty::OutlineWidth, "outline-width"),
    (AnimatableProperty::OutlineOffset, "outline-offset"),
    (AnimatableProperty::BoxShadow, "box-shadow"),
    (AnimatableProperty::TextShadow, "text-shadow"),
    (AnimatableProperty::Opacity, "opacity"),
    (AnimatableProperty::Width, "width"),
    (AnimatableProperty::Height, "height"),
    (AnimatableProperty::MinWidth, "min-width"),
    (AnimatableProperty::MaxWidth, "max-width"),
    (AnimatableProperty::MinHeight, "min-height"),
    (AnimatableProperty::MaxHeight, "max-height"),
    (AnimatableProperty::MarginTop, "margin-top"),
    (AnimatableProperty::MarginRight, "margin-right"),
    (AnimatableProperty::MarginBottom, "margin-bottom"),
    (AnimatableProperty::MarginLeft, "margin-left"),
    (AnimatableProperty::PaddingTop, "padding-top"),
    (AnimatableProperty::PaddingRight, "padding-right"),
    (AnimatableProperty::PaddingBottom, "padding-bottom"),
    (AnimatableProperty::PaddingLeft, "padding-left"),
    (AnimatableProperty::Top, "top"),
    (AnimatableProperty::Right, "right"),
    (AnimatableProperty::Bottom, "bottom"),
    (AnimatableProperty::Left, "left"),
    (AnimatableProperty::RowGap, "row-gap"),
    (AnimatableProperty::ColumnGap, "column-gap"),
    (AnimatableProperty::FlexGrow, "flex-grow"),
    (AnimatableProperty::FlexShrink, "flex-shrink"),
    (AnimatableProperty::FlexBasis, "flex-basis"),
    (AnimatableProperty::ZIndex, "z-index"),
    (AnimatableProperty::LetterSpacing, "letter-spacing"),
    (AnimatableProperty::FontSize, "font-size"),
    (AnimatableProperty::LineHeight, "line-height"),
    (AnimatableProperty::Transform, "transform"),
    (AnimatableProperty::TransformOrigin, "transform-origin"),
    (AnimatableProperty::Translate, "translate"),
    (AnimatableProperty::Rotate, "rotate"),
    (AnimatableProperty::Scale, "scale"),
    (AnimatableProperty::Perspective, "perspective"),
    (AnimatableProperty::ClipPath, "clip-path"),
    (AnimatableProperty::Visibility, "visibility"),
];

const DISCRETE_LONGHANDS: [(AnimatableProperty, &str); 20] = [
    (AnimatableProperty::Display, "display"),
    (AnimatableProperty::Overlay, "overlay"),
    (AnimatableProperty::ContentVisibility, "content-visibility"),
    (AnimatableProperty::Position, "position"),
    (AnimatableProperty::FlexDirection, "flex-direction"),
    (AnimatableProperty::JustifyContent, "justify-content"),
    (AnimatableProperty::AlignItems, "align-items"),
    (AnimatableProperty::AlignSelf, "align-self"),
    (AnimatableProperty::TextAlign, "text-align"),
    (AnimatableProperty::Overflow, "overflow"),
    (AnimatableProperty::PointerEvents, "pointer-events"),
    (AnimatableProperty::UserSelect, "user-select"),
    (AnimatableProperty::Float, "float"),
    (AnimatableProperty::Clear, "clear"),
    (AnimatableProperty::BoxSizing, "box-sizing"),
    (AnimatableProperty::WhiteSpace, "white-space"),
    (AnimatableProperty::Cursor, "cursor"),
    (AnimatableProperty::MixBlendMode, "mix-blend-mode"),
    (AnimatableProperty::Isolation, "isolation"),
    (AnimatableProperty::ObjectFit, "object-fit"),
];

const CONCRETE_ANIMATABLE: [AnimatableProperty; 58] = {
    let mut out = [AnimatableProperty::Color; 58];
    let mut i = 0;
    while i < 58 {
        out[i] = ANIMATABLE_LONGHANDS[i].0;
        i += 1;
    }
    out
};

const CONCRETE_ALL_DISCRETE: [AnimatableProperty; 78] = {
    let mut out = [AnimatableProperty::Color; 78];
    let mut i = 0;
    while i < 58 {
        out[i] = ANIMATABLE_LONGHANDS[i].0;
        i += 1;
    }
    let mut j = 0;
    while j < 20 {
        out[58 + j] = DISCRETE_LONGHANDS[j].0;
        j += 1;
    }
    out
};

fn custom_animatable_table() -> &'static std::sync::Mutex<Vec<&'static str>> {
    static TABLE: std::sync::OnceLock<std::sync::Mutex<Vec<&'static str>>> =
        std::sync::OnceLock::new();
    TABLE.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

fn intern_custom_animatable(name: &str) -> Option<AnimatableProperty> {
    if !is_valid_custom_property_name(name) {
        return None;
    }
    let mut guard = custom_animatable_table().lock().ok()?;
    if let Some(index) = guard.iter().position(|&existing| existing == name) {
        return Some(AnimatableProperty(
            AnimatableProperty::CUSTOM_BASE + index as u16,
        ));
    }
    const MAX_INTERNED_CUSTOM_PROPS: usize = 4096;
    if guard.len() >= MAX_INTERNED_CUSTOM_PROPS {
        return None;
    }
    let leaked: &'static str = Box::leak(name.to_string().into_boxed_str());
    let id = guard.len() as u16;
    guard.push(leaked);
    Some(AnimatableProperty(AnimatableProperty::CUSTOM_BASE + id))
}

fn custom_animatable_name(id: u16) -> &'static str {
    custom_animatable_table()
        .lock()
        .ok()
        .and_then(|guard| guard.get(id as usize).copied())
        .unwrap_or("--")
}

impl AnimatableProperty {
    pub(crate) fn custom(name: &str) -> Option<Self> {
        intern_custom_animatable(name)
    }

    #[inline]
    pub(crate) fn name(self) -> &'static str {
        if self.is_custom() {
            return custom_animatable_name(self.0 - Self::CUSTOM_BASE);
        }
        ANIMATABLE_NAMES
            .get(self.0 as usize)
            .copied()
            .unwrap_or("all")
    }

    fn parse(name: &str) -> Option<Self> {
        if name.starts_with("--") {
            return intern_custom_animatable(name);
        }
        match name {
            "all" => return Some(Self::All),
            "grid-row-gap" => return Some(Self::RowGap),
            "grid-column-gap" => return Some(Self::ColumnGap),
            _ => {}
        }
        ANIMATABLE_LONGHANDS
            .iter()
            .chain(DISCRETE_LONGHANDS.iter())
            .chain(ANIMATABLE_SHORTHANDS.iter())
            .find(|(_, candidate)| *candidate == name)
            .map(|(property, _)| *property)
    }

    // the concrete longhand properties this one covers
    pub(crate) fn expand(self) -> impl Iterator<Item = Self> {
        let slice: &'static [Self] = match self {
            Self::All => &CONCRETE_ANIMATABLE,
            Self::AllDiscrete => &CONCRETE_ALL_DISCRETE,
            Self::Background => &[
                Self::BackgroundColor,
                Self::BackgroundImage,
                Self::BackgroundPosition,
                Self::BackgroundSize,
            ],
            Self::Border => &[
                Self::BorderTopWidth,
                Self::BorderRightWidth,
                Self::BorderBottomWidth,
                Self::BorderLeftWidth,
                Self::BorderTopColor,
                Self::BorderRightColor,
                Self::BorderBottomColor,
                Self::BorderLeftColor,
            ],
            Self::BorderTop => &[Self::BorderTopWidth, Self::BorderTopColor],
            Self::BorderRight => &[Self::BorderRightWidth, Self::BorderRightColor],
            Self::BorderBottom => &[Self::BorderBottomWidth, Self::BorderBottomColor],
            Self::BorderLeft => &[Self::BorderLeftWidth, Self::BorderLeftColor],
            Self::BorderColor => &[
                Self::BorderTopColor,
                Self::BorderRightColor,
                Self::BorderBottomColor,
                Self::BorderLeftColor,
            ],
            Self::BorderWidth => &[
                Self::BorderTopWidth,
                Self::BorderRightWidth,
                Self::BorderBottomWidth,
                Self::BorderLeftWidth,
            ],
            Self::BorderRadius => &[
                Self::BorderTopLeftRadius,
                Self::BorderTopRightRadius,
                Self::BorderBottomRightRadius,
                Self::BorderBottomLeftRadius,
            ],
            Self::Margin => &[
                Self::MarginTop,
                Self::MarginRight,
                Self::MarginBottom,
                Self::MarginLeft,
            ],
            Self::Padding => &[
                Self::PaddingTop,
                Self::PaddingRight,
                Self::PaddingBottom,
                Self::PaddingLeft,
            ],
            Self::Inset => &[Self::Top, Self::Right, Self::Bottom, Self::Left],
            Self::Gap => &[Self::RowGap, Self::ColumnGap],
            Self::Flex => &[Self::FlexGrow, Self::FlexShrink, Self::FlexBasis],
            Self::Outline => &[Self::OutlineWidth, Self::OutlineColor],
            _ => &[],
        };
        let single = slice.is_empty().then_some(self);
        slice.iter().copied().chain(single)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Transition {
    pub(crate) property: AnimatableProperty,
    pub(crate) duration: u64,
    pub(crate) delay: u64,
    pub(crate) timing: Timing,
}

pub(crate) const MAX_TRANSITIONS: usize = 12;

impl Animation {
    // milliseconds from a time since the animation started until its output next changes:
    // the end of its delay, the next step of a stepped timing, at once for a continuous one,
    // and never once it has finished
    pub(crate) fn next_change(&self, now: u64) -> Option<u64> {
        if self.duration == 0 {
            return None;
        }
        if now < self.delay {
            return Some(self.delay - now);
        }
        let elapsed = (now - self.delay) as f64;
        let duration = self.duration as f64;
        let remaining = self
            .iterations
            .map(|iterations| f64::from(iterations) * duration - elapsed);
        if remaining.is_some_and(|remaining| remaining <= 0.0) {
            return None;
        }
        let change = match self.timing {
            Timing::Steps(count, _) => {
                let step = duration / f64::from(count.max(1));
                step - elapsed % step
            }
            Timing::Linear | Timing::CubicBezier(..) => 0.0,
        };
        let change = remaining.map_or(change, |remaining| change.min(remaining));
        Some(change.ceil() as u64)
    }
}

// an animation script made with Element.animate, as style sampling needs it
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ScriptAnimation {
    // offsets from 0 to 1, each with the css properties and values it sets
    pub(crate) keyframes: Vec<(f32, Vec<(String, String)>)>,
    pub(crate) timing: ScriptTiming,
    pub(crate) clock: ScriptClock,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ScriptTiming {
    pub(crate) delay: f64,
    pub(crate) duration: f64,
    // infinity for an animation that never ends
    pub(crate) iterations: f64,
    pub(crate) direction: ScriptDirection,
    pub(crate) easing: Timing,
    pub(crate) fill_backwards: bool,
    pub(crate) fill_forwards: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScriptDirection {
    Normal,
    Reverse,
    Alternate,
    AlternateReverse,
}

// a running animation counts its local time from a page time, a paused one holds it
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ScriptClock {
    Running(u64),
    Held(f64),
}

impl ScriptTiming {
    pub(crate) fn active_duration(&self) -> f64 {
        if self.duration <= 0.0 || self.iterations <= 0.0 {
            0.0
        } else {
            self.duration * self.iterations
        }
    }

    // the eased progress through the keyframes at a local time, none where the animation
    // has no effect
    pub(crate) fn progress(&self, local: f64) -> Option<f32> {
        let active = self.active_duration();
        let (iteration, progress) = if local < self.delay {
            if !self.fill_backwards {
                return None;
            }
            (0.0, 0.0)
        } else if local >= self.delay + active {
            if !self.fill_forwards {
                return None;
            }
            // an animation ends at the end of its last iteration, not the start of the next
            let iterations = self.iterations.max(0.0);
            match iterations.fract() {
                0.0 if iterations > 0.0 => (iterations - 1.0, 1.0),
                fraction => (iterations.floor(), fraction),
            }
        } else if self.duration <= 0.0 {
            (0.0, 1.0)
        } else {
            let elapsed = local - self.delay;
            (
                (elapsed / self.duration).floor(),
                (elapsed % self.duration) / self.duration,
            )
        };
        let odd = iteration as u64 % 2 == 1;
        let forward = match self.direction {
            ScriptDirection::Normal => true,
            ScriptDirection::Reverse => false,
            ScriptDirection::Alternate => !odd,
            ScriptDirection::AlternateReverse => odd,
        };
        let progress = if forward { progress } else { 1.0 - progress };
        Some(self.easing.apply(progress as f32))
    }
}

impl ScriptAnimation {
    pub(crate) fn local_time(&self, clock: u64) -> f64 {
        match self.clock {
            ScriptClock::Running(start) => clock.saturating_sub(start) as f64,
            ScriptClock::Held(time) => time,
        }
    }

    // the values it sets at a page time, and how soon they change again while it runs
    fn sample(&self, clock: u64) -> (Vec<(String, String)>, Option<u64>) {
        self.sample_with(clock, |_| None)
    }

    fn sample_with<'a>(
        &self,
        clock: u64,
        syntax_of: impl Fn(&str) -> Option<&'a PropertySyntax>,
    ) -> (Vec<(String, String)>, Option<u64>) {
        let local = self.local_time(clock);
        let wake = match self.clock {
            ScriptClock::Held(_) => None,
            ScriptClock::Running(_) if local < self.timing.delay => {
                Some((self.timing.delay - local).ceil() as u64)
            }
            ScriptClock::Running(_)
                if local < self.timing.delay + self.timing.active_duration() =>
            {
                Some(0)
            }
            ScriptClock::Running(_) => None,
        };
        let Some(progress) = self.timing.progress(local) else {
            return (Vec::new(), wake);
        };
        let mut properties: Vec<&str> = Vec::new();
        for (_, values) in &self.keyframes {
            for (property, _) in values {
                if !properties.contains(&property.as_str()) {
                    properties.push(property);
                }
            }
        }
        let values = properties
            .into_iter()
            .filter_map(|property| {
                let stops: Vec<(f32, &str)> = self
                    .keyframes
                    .iter()
                    .filter_map(|(offset, values)| {
                        values
                            .iter()
                            .find(|(name, _)| name == property)
                            .map(|(_, value)| (*offset, value.as_str()))
                    })
                    .collect();
                let (first, last) = (stops.first()?, stops.last()?);
                let value = if progress <= first.0 {
                    first.1.to_string()
                } else if progress >= last.0 {
                    last.1.to_string()
                } else {
                    let at = stops.windows(2).find(|pair| progress <= pair[1].0)?;
                    let (from, to) = (at[0], at[1]);
                    let span = (to.0 - from.0).max(f32::EPSILON);
                    let local = (progress - from.0) / span;
                    if property.starts_with("--") {
                        crate::interpolate::interpolate_custom_property(
                            syntax_of(property),
                            from.1,
                            to.1,
                            local,
                        )
                    } else {
                        crate::interpolate::interpolate_value(property, from.1, to.1, local)
                            .unwrap_or_else(|| if local < 0.5 { from.1 } else { to.1 }.to_string())
                    }
                };
                Some((property.to_string(), value))
            })
            .collect();
        (values, wake)
    }
}

// the values a script animation sets at a page time
pub(crate) fn sample_script_values(
    animation: &ScriptAnimation,
    clock: u64,
) -> Vec<(String, String)> {
    animation.sample(clock).0
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Animation {
    pub(crate) name: String,
    pub(crate) duration: u64,
    pub(crate) delay: u64,
    pub(crate) timing: Timing,
    pub(crate) iterations: Option<f32>,
    pub(crate) alternate: bool,
    pub(crate) reverse: bool,
    pub(crate) fill_backwards: bool,
    pub(crate) fill_forwards: bool,
}

impl Stylesheet {
    #[inline]
    fn has_generated_content(&self) -> bool {
        self.has_generated_content
    }
}

type ShadowSelectors = Vec<(u32, u16)>;

fn collect_shadow_selectors(rules: &[Rule]) -> (ShadowSelectors, ShadowSelectors) {
    let mut slotted = Vec::new();
    let mut part = Vec::new();
    for (rule_index, rule) in rules.iter().enumerate() {
        if rule.starting_style {
            continue;
        }
        for (selector_index, selector) in rule.selectors.iter().enumerate() {
            let Some(subject) = selector.parts.last().map(|item| &item.compound) else {
                continue;
            };
            match &subject.shadow_pseudo {
                Some(ShadowPseudo::Slotted(_)) => {
                    slotted.push((rule_index as u32, selector_index as u16));
                }
                Some(ShadowPseudo::Part { .. }) => {
                    part.push((rule_index as u32, selector_index as u16));
                }
                None => {}
            }
        }
    }
    (slotted, part)
}

impl Stylesheet {
    #[cfg_attr(debug_assertions, inline(never))]
    fn from_parsed(parsed: ParsedSheet) -> Self {
        let ParsedSheet {
            rules,
            keyframes,
            font_faces,
            scope_chains,
            position_tries,
            page_rules,
            counter_styles,
            registered_properties,
        } = parsed;
        let index = RuleIndex::build(&rules);
        let starting_index = RuleIndex::build_starting(&rules);
        let has_starting_style = starting_index.is_some();
        let (slotted_selectors, part_selectors) = collect_shadow_selectors(&rules);
        let motion_rules = motion_rules(&rules);
        let motion_index = RuleIndex::build_subset(&rules, &motion_rules);
        let custom_rules = custom_property_rules(&rules);
        let has_custom_properties = !custom_rules.is_empty();
        let custom_props_read_unversioned = custom_rules.iter().any(|&index| {
            let rule = &rules[index];
            rule.selectors.iter().any(Selector::reads_unversioned)
                || rule_scope_slice(rule, &scope_chains).iter().any(|scope| {
                    scope
                        .start
                        .iter()
                        .flatten()
                        .chain(scope.end.iter().flatten())
                        .any(Selector::reads_unversioned)
                })
        });
        let custom_prop_index = RuleIndex::build_subset(&rules, &custom_rules);
        let content_rules = generated_content_rules(&rules);
        let has_generated_content = !content_rules.is_empty();
        let generated_content_index = RuleIndex::build_subset(&rules, &content_rules);
        let has_transitions = rules
            .iter()
            .any(|rule| !rule.starting_style && rule_declares_transition(rule));
        let has_animations = !keyframes.is_empty()
            && rules.iter().any(|rule| {
                !rule.starting_style
                    && rule.declarations.iter().any(|declaration| {
                        declaration.property == "animation"
                            || declaration.property == "animation-name"
                    })
            });
        let has_container_queries = rules.iter().any(|rule| {
            rule.conditions
                .iter()
                .any(|condition| matches!(condition, RuleCondition::Container(_)))
        });
        let has_auto_content_visibility = rules.iter().any(|rule| {
            rule.declarations
                .iter()
                .any(|declaration| declaration.property == "content-visibility")
        });
        let writing_rules: Vec<usize> = rules
            .iter()
            .enumerate()
            .filter(|(_, rule)| {
                !rule.starting_style
                    && rule.declarations.iter().any(|declaration| {
                        declaration.property == "writing-mode"
                            || declaration.property == "direction"
                    })
            })
            .map(|(index, _)| index)
            .collect();
        let writing_mode_index = RuleIndex::build_subset(&rules, &writing_rules);
        let has_logical_properties = rules.iter().any(|rule| {
            rule.declarations.iter().any(|declaration| {
                let p = declaration.property.as_str();
                logical_corner_index(p, WritingMode::HorizontalTb, false).is_some()
                    || map_logical_single(p, WritingMode::HorizontalTb, false).is_some()
                    || map_logical_pair(p, WritingMode::HorizontalTb, false).is_some()
            })
        });
        let has_bidi_properties = rules.iter().any(|rule| {
            rule.declarations.iter().any(|declaration| {
                matches!(declaration.property.as_str(), "direction" | "unicode-bidi")
            })
        });
        let has_css_counters = rules_use_css_counters(&rules);
        let has_subgrid = rules_use_subgrid(&rules);
        let has_registered_properties = !registered_properties.is_empty();
        let has_scroll_timelines = rules_use_scroll_timelines(&rules);
        let styled_pseudo = styled_pseudo_elements(&rules);
        Self {
            identity: next_identity(),
            hovers: hover_uses(&rules, &scope_chains),
            has_anchors: has_anchors(&rules, &scope_chains),
            media: media_lists(&rules),
            reads_unversioned: reads_unversioned(&rules, &scope_chains),
            custom_props_read_unversioned,
            reach: selector_reach(&rules, &scope_chains),
            sibling_keys: sibling_keys(&rules, &scope_chains),
            cascades: RefCell::default(),
            rules,
            keyframes,
            index,
            motion_index,
            custom_prop_index,
            generated_content_index,
            writing_mode_index,
            slotted_selectors,
            part_selectors,
            has_custom_properties,
            has_transitions,
            has_animations,
            has_container_queries,
            has_auto_content_visibility,
            has_logical_properties,
            has_bidi_properties,
            has_generated_content,
            has_css_counters,
            has_subgrid,
            has_registered_properties,
            has_scroll_timelines,
            has_starting_style,
            starting_index,
            starting_transitions: RefCell::default(),
            registered_properties,
            shadow_sheets: RefCell::default(),
            styled_pseudo_elements: styled_pseudo,
            font_faces,
            scope_chains,
            position_tries,
            page_rules,
            counter_styles,
        }
    }

    pub fn parse(source: &str) -> Result<Self, String> {
        let (source, shifts) = strip_comments(source);
        let mut parsed = parse_stylesheet(&source, None)?;
        unshift_rules(&mut parsed.rules, &shifts);
        Ok(Self::from_parsed(parsed))
    }

    // page rendering follows CSS error handling: an unsupported rule is dropped, the rest applies
    pub fn parse_recovering(source: &str) -> (Self, Vec<String>) {
        let (source, shifts) = strip_comments(source);
        let mut dropped = Vec::new();
        let mut parsed = parse_stylesheet(&source, Some(&mut dropped)).unwrap_or_default();
        unshift_rules(&mut parsed.rules, &shifts);
        (Self::from_parsed(parsed), dropped)
    }

    pub fn register_property(
        &mut self,
        name: &str,
        syntax: &str,
        inherits: bool,
        initial_value: Option<&str>,
    ) -> Result<(), PropertyRegistrationError> {
        let registration = parse_property_registration(name, syntax, inherits, initial_value)?;
        if self.registered_properties.contains_key(&registration.name) {
            return Err(PropertyRegistrationError::AlreadyRegistered);
        }
        self.registered_properties
            .insert(registration.name.clone(), registration);
        self.has_registered_properties = true;
        self.identity = next_identity();
        Ok(())
    }

    pub fn registered_property<'a>(
        &'a self,
        document: &'a Document,
        name: &str,
    ) -> Option<&'a PropertyRegistration> {
        // js registerProperty takes precedence over stylesheet @property rules
        document
            .registered_properties()
            .iter()
            .find(|reg| reg.name == name)
            .or_else(|| self.registered_properties.get(name))
    }

    #[inline]
    pub(crate) fn has_scroll_timelines(&self) -> bool {
        self.has_scroll_timelines
    }

    pub(crate) fn scroll_animation_paint_only(
        &self,
        document: &Document,
        node: NodeId,
        state: &StyleState,
    ) -> bool {
        let cascaded = self.cascaded_values(document, node, None, state);
        if !cascaded.contains_key("animation") && !cascaded.contains_key("animation-name") {
            return true;
        }
        let custom_props = inherited_custom_properties(state, document, node);
        let identity = CascadeIdentity(
            cascaded,
            WritingMode::HorizontalTb,
            false,
            false,
            Display::Inline,
        );
        let Some(animation) = identity.animation(custom_props) else {
            return true;
        };
        let Some(frames) = self.keyframes.iter().find(|f| f.name == animation.name) else {
            return true;
        };
        frames.stops.iter().all(|stop| {
            stop.declarations.iter().all(|decl| {
                matches!(
                    decl.property.as_str(),
                    "opacity"
                        | "background"
                        | "background-color"
                        | "border-color"
                        | "border-top-color"
                        | "border-right-color"
                        | "border-bottom-color"
                        | "border-left-color"
                        | "outline-color"
                        | "box-shadow"
                        | "transform"
                        | "translate"
                        | "rotate"
                        | "scale"
                )
            })
        })
    }

    pub(crate) fn has_css_counters(&self) -> bool {
        self.has_css_counters
    }

    pub(crate) fn has_subgrid(&self) -> bool {
        self.has_subgrid
    }

    pub(crate) fn has_bidi_properties(&self) -> bool {
        self.has_bidi_properties
    }

    #[inline]
    pub(crate) fn style_pass() -> u64 {
        STYLE_PASS.with(std::cell::Cell::get)
    }

    #[inline]
    pub(crate) fn in_style_pass() -> bool {
        STYLE_MEMO.with(|memo| memo.borrow().is_some())
    }

    // resolves @page box geometry for a 0-based page index and optional named page
    pub(crate) fn resolve_page_box(
        &self,
        page_index: usize,
        page_name: Option<&str>,
        blank: bool,
        default_page: crate::layout::Size,
        state: &StyleState,
    ) -> PageBox {
        let mut matched: Vec<((u8, u8, u8), usize, &PageRule)> = Vec::new();
        for (order, rule) in self.page_rules.iter().enumerate() {
            let cond_ok = rule.conditions.iter().all(|condition| match condition {
                RuleCondition::Media(media) => media.matches(state),
                RuleCondition::TypedMedia { screen, print } => {
                    if is_print_media() {
                        print.matches(state)
                    } else {
                        screen.matches(state)
                    }
                }
                RuleCondition::Container(_) => true,
            });
            if !cond_ok {
                continue;
            }
            if let Some(best) = rule
                .selectors
                .iter()
                .filter(|sel| sel.matches(page_index, page_name, blank))
                .map(PageSelector::specificity)
                .max()
            {
                matched.push((best, order, rule));
            }
        }
        matched.sort_by_key(|(spec, order, _)| (*spec, *order));
        let mut size = default_page;
        let mut margin_top = Length::px(0.0);
        let mut margin_right = Length::px(0.0);
        let mut margin_bottom = Length::px(0.0);
        let mut margin_left = Length::px(0.0);
        let mut background = Color::WHITE;
        for (_, _, rule) in matched {
            if let Some(rule_size) = rule.size {
                size = match rule_size {
                    PageSize::Auto => default_page,
                    PageSize::Portrait => crate::layout::Size {
                        width: default_page.width.min(default_page.height),
                        height: default_page.width.max(default_page.height),
                    },
                    PageSize::Landscape => crate::layout::Size {
                        width: default_page.width.max(default_page.height),
                        height: default_page.width.min(default_page.height),
                    },
                    PageSize::Explicit(w, h) => crate::layout::Size {
                        width: w,
                        height: h,
                    },
                };
            }
            if let Some(v) = rule.margin_top {
                margin_top = v;
            }
            if let Some(v) = rule.margin_right {
                margin_right = v;
            }
            if let Some(v) = rule.margin_bottom {
                margin_bottom = v;
            }
            if let Some(v) = rule.margin_left {
                margin_left = v;
            }
            if let Some(bg) = rule.background {
                background = bg;
            }
        }
        let mt = margin_top
            .resolve(size.height, 16.0)
            .unwrap_or(0.0)
            .max(0.0);
        let mr = margin_right
            .resolve(size.width, 16.0)
            .unwrap_or(0.0)
            .max(0.0);
        let mb = margin_bottom
            .resolve(size.height, 16.0)
            .unwrap_or(0.0)
            .max(0.0);
        let ml = margin_left
            .resolve(size.width, 16.0)
            .unwrap_or(0.0)
            .max(0.0);
        PageBox {
            size,
            margin: [mt, mr, mb, ml],
            background,
        }
    }

    pub fn page_geometry(
        &self,
        page_index: usize,
        default_page: crate::layout::Size,
    ) -> (crate::layout::Size, [f32; 4]) {
        let _guard = use_print_media(true);
        let state = StyleState {
            viewport_width: default_page.width,
            viewport_height: default_page.height,
            ..StyleState::default()
        };
        let resolved = self.resolve_page_box(page_index, None, false, default_page, &state);
        (resolved.size, resolved.margin)
    }

    fn find_counter_style(&self, name: &str) -> Option<&CounterStyleRule> {
        self.counter_styles
            .iter()
            .rev()
            .find(|rule| rule.name == name)
            .or_else(|| {
                let lower = name.to_ascii_lowercase();
                self.counter_styles
                    .iter()
                    .rev()
                    .find(|rule| rule.name.eq_ignore_ascii_case(&lower))
            })
    }

    fn resolve_effective_counter_style(
        &self,
        name: &str,
        visited: &mut Vec<String>,
    ) -> Option<CounterStyleRule> {
        let author = self.find_counter_style(name);
        let base_rule = match author {
            Some(rule) => rule.clone(),
            None => return predefined_counter_rule(name),
        };
        let CounterSystem::Extends(ref parent_name) = base_rule.system else {
            return Some(base_rule);
        };
        if visited.iter().any(|seen| seen == &base_rule.name) {
            // cyclic extends falls back to extending decimal per css counter styles level 3
            let mut merged = predefined_counter_rule("decimal")?;
            if base_rule.negative.is_some() {
                merged.negative = base_rule.negative;
            }
            if base_rule.prefix.is_some() {
                merged.prefix = base_rule.prefix;
            }
            if base_rule.suffix.is_some() {
                merged.suffix = base_rule.suffix;
            }
            if base_rule.range.is_some() {
                merged.range = base_rule.range;
            }
            if base_rule.pad.is_some() {
                merged.pad = base_rule.pad;
            }
            if base_rule.fallback.is_some() {
                merged.fallback = base_rule.fallback;
            }
            return Some(merged);
        }
        visited.push(base_rule.name.clone());
        let mut parent = self
            .resolve_effective_counter_style(parent_name, visited)
            .or_else(|| predefined_counter_rule("decimal"))?;
        visited.pop();
        parent.name = base_rule.name;
        if base_rule.negative.is_some() {
            parent.negative = base_rule.negative;
        }
        if base_rule.prefix.is_some() {
            parent.prefix = base_rule.prefix;
        }
        if base_rule.suffix.is_some() {
            parent.suffix = base_rule.suffix;
        }
        if base_rule.range.is_some() {
            parent.range = base_rule.range;
        }
        if base_rule.pad.is_some() {
            parent.pad = base_rule.pad;
        }
        if base_rule.fallback.is_some() {
            parent.fallback = base_rule.fallback;
        }
        Some(parent)
    }

    fn format_counter_inner(
        &self,
        style_name: &str,
        value: i32,
        include_affixes: bool,
        fallback_seen: &mut Vec<String>,
    ) -> String {
        if style_name.eq_ignore_ascii_case("none") {
            return String::new();
        }
        if self.find_counter_style(style_name).is_none()
            && let Some(predefined) = format_predefined_counter(style_name, value, include_affixes)
        {
            return predefined;
        }
        let key = style_name.to_string();
        if fallback_seen.iter().any(|seen| seen == &key) {
            return format_predefined_counter("decimal", value, include_affixes)
                .unwrap_or_else(|| value.to_string());
        }
        let mut ext_seen = Vec::new();
        let Some(rule) = self.resolve_effective_counter_style(style_name, &mut ext_seen) else {
            return format_predefined_counter("decimal", value, include_affixes)
                .unwrap_or_else(|| value.to_string());
        };
        let in_range = match &rule.range {
            Some(ranges) => ranges.iter().any(|&(lo, hi)| {
                lo.is_none_or(|min| value >= min) && hi.is_none_or(|max| value <= max)
            }),
            None => match rule.system {
                CounterSystem::Cyclic | CounterSystem::Numeric | CounterSystem::Fixed(_) => true,
                CounterSystem::Alphabetic | CounterSystem::Symbolic => value >= 1,
                CounterSystem::Additive => value >= 0,
                CounterSystem::Extends(_) => true,
            },
        };
        let uses_negative = matches!(
            rule.system,
            CounterSystem::Symbolic
                | CounterSystem::Alphabetic
                | CounterSystem::Numeric
                | CounterSystem::Additive
        );
        let v = i64::from(value);
        let initial = if !in_range {
            None
        } else {
            let mag = if uses_negative && v < 0 { -v } else { v };
            match rule.system {
                CounterSystem::Cyclic => {
                    if rule.symbols.is_empty() {
                        None
                    } else {
                        let n = rule.symbols.len() as i64;
                        let idx = (v - 1).rem_euclid(n) as usize;
                        Some(rule.symbols[idx].clone())
                    }
                }
                CounterSystem::Fixed(first) => {
                    let offset = v - i64::from(first);
                    if offset >= 0 && (offset as usize) < rule.symbols.len() {
                        Some(rule.symbols[offset as usize].clone())
                    } else {
                        None
                    }
                }
                CounterSystem::Symbolic => {
                    if mag < 1 || rule.symbols.is_empty() {
                        None
                    } else {
                        let n = rule.symbols.len() as i64;
                        let idx = ((mag - 1) % n) as usize;
                        let repeat = ((mag - 1) / n + 1).min(512) as usize;
                        Some(rule.symbols[idx].repeat(repeat))
                    }
                }
                CounterSystem::Alphabetic => {
                    let refs: Vec<&str> = rule.symbols.iter().map(String::as_str).collect();
                    format_alphabetic_slice(mag, &refs)
                }
                CounterSystem::Numeric => {
                    let refs: Vec<&str> = rule.symbols.iter().map(String::as_str).collect();
                    format_numeric_slice(mag, &refs)
                }
                CounterSystem::Additive => {
                    let table: Vec<(i64, &str)> = rule
                        .additive_symbols
                        .iter()
                        .map(|(w, s)| (i64::from(*w), s.as_str()))
                        .collect();
                    format_additive_table(mag, &table)
                }
                CounterSystem::Extends(_) => None,
            }
        };
        let Some(body) = initial else {
            fallback_seen.push(key);
            let fb = rule.fallback.as_deref().unwrap_or("decimal");
            let out = self.format_counter_inner(fb, value, include_affixes, fallback_seen);
            fallback_seen.pop();
            return out;
        };
        let (neg_prefix, neg_suffix) = rule
            .negative
            .as_ref()
            .map_or(("-", ""), |(pre, suf)| (pre.as_str(), suf.as_str()));
        let is_neg = uses_negative && v < 0;
        let padded = if let Some((pad_width, pad_sym)) = &rule.pad {
            let neg_len = if is_neg {
                neg_prefix.chars().count() + neg_suffix.chars().count()
            } else {
                0
            };
            let current = body.chars().count() + neg_len;
            if *pad_width > current && !pad_sym.is_empty() {
                let extra = (*pad_width - current).min(256);
                format!("{}{body}", pad_sym.repeat(extra))
            } else {
                body
            }
        } else {
            body
        };
        let signed = if is_neg {
            format!("{neg_prefix}{padded}{neg_suffix}")
        } else {
            padded
        };
        if !include_affixes {
            return signed;
        }
        let prefix = rule.prefix.as_deref().unwrap_or("");
        let suffix = rule.suffix.as_deref().unwrap_or(". ");
        format!("{prefix}{signed}{suffix}")
    }

    pub(crate) fn format_counter_value(
        &self,
        style_name: &str,
        value: i32,
        include_affixes: bool,
    ) -> String {
        let mut seen = Vec::new();
        self.format_counter_inner(style_name, value, include_affixes, &mut seen)
    }

    pub(crate) fn format_list_marker(
        &self,
        list_style: ListStyleType,
        ordinal: i32,
        inside: bool,
    ) -> Option<MarkerRender> {
        match list_style {
            ListStyleType::None => None,
            ListStyleType::Literal(id) => Some(MarkerRender::Text(css_string(id)?)),
            ListStyleType::Custom(id) => {
                let name = css_string(id)?;
                Some(MarkerRender::Text(
                    self.format_counter_value(&name, ordinal, true),
                ))
            }
            builtin => {
                let name = builtin.builtin_name()?;
                if self.find_counter_style(name).is_some() {
                    return Some(MarkerRender::Text(
                        self.format_counter_value(name, ordinal, true),
                    ));
                }
                match builtin {
                    ListStyleType::Disc => Some(MarkerRender::Bullet(BulletKind::Disc)),
                    ListStyleType::Circle => Some(MarkerRender::Bullet(BulletKind::Circle)),
                    ListStyleType::Square => Some(MarkerRender::Bullet(BulletKind::Square)),
                    ListStyleType::DisclosureOpen => Some(MarkerRender::Text(if inside {
                        "\u{25BE} ".to_string()
                    } else {
                        "\u{25BE}".to_string()
                    })),
                    ListStyleType::DisclosureClosed => Some(MarkerRender::Text(if inside {
                        "\u{25B8} ".to_string()
                    } else {
                        "\u{25B8}".to_string()
                    })),
                    _ => {
                        let label = builtin.marker_text(ordinal)?;
                        Some(MarkerRender::Text(if inside {
                            format!("{label} ")
                        } else {
                            label
                        }))
                    }
                }
            }
        }
    }

    // evaluates a css content declaration including string literals, counter(), counters(), and attr()
    pub(crate) fn evaluate_content(
        &self,
        context: StyleContext<'_>,
        lookup_counter: &dyn Fn(&str) -> Vec<i32>,
    ) -> ContentResult {
        if !self.has_generated_content() && !context.document.has_shadow_roots() {
            return ContentResult::Normal;
        }
        let values = self.cascaded_values(
            context.document,
            context.node,
            context.pseudo,
            context.state,
        );
        let Some((_, _, raw)) = values.get("content") else {
            return ContentResult::Normal;
        };
        let empty = BTreeMap::new();
        let custom_properties =
            inherited_custom_properties(context.state, context.document, context.node)
                .unwrap_or(&empty);
        let Some(resolved) = resolve_custom_value(raw, custom_properties) else {
            return ContentResult::Normal;
        };
        let resolved = strip_content_alt_text(resolved.trim());
        if resolved.eq_ignore_ascii_case("normal") {
            return ContentResult::Normal;
        }
        if resolved.eq_ignore_ascii_case("none") {
            return ContentResult::None;
        }
        let tokens = split_css_tokens(resolved);
        if tokens.is_empty() {
            return ContentResult::Normal;
        }
        let mut out = String::new();
        let mut any = false;
        for token in tokens {
            if let Some(s) = parse_css_string(token) {
                out.push_str(&s);
                any = true;
            } else if let Some(inner) = strip_ci_fn(token, "counter") {
                let args = split_top_level(inner);
                if let Some(name) = args.first().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                    let style = args
                        .get(1)
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("decimal");
                    let value = lookup_counter(name).last().copied().unwrap_or(0);
                    out.push_str(&self.format_counter_value(style, value, false));
                    any = true;
                }
            } else if let Some(inner) = strip_ci_fn(token, "counters") {
                let args = split_top_level(inner);
                if args.len() >= 2 {
                    let name = args[0].trim();
                    let sep = parse_css_string(args[1].trim()).unwrap_or_default();
                    let style = args
                        .get(2)
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("decimal");
                    let vals = lookup_counter(name);
                    if vals.is_empty() {
                        out.push_str(&self.format_counter_value(style, 0, false));
                    } else {
                        for (idx, val) in vals.into_iter().enumerate() {
                            if idx > 0 {
                                out.push_str(&sep);
                            }
                            out.push_str(&self.format_counter_value(style, val, false));
                        }
                    }
                    any = true;
                }
            } else if let Some(inner) = strip_ci_fn(token, "attr") {
                let attr_name = inner.trim();
                if let Some(val) = context
                    .document
                    .element(context.node)
                    .and_then(|el| el.attr(attr_name))
                {
                    out.push_str(val);
                }
                any = true;
            }
        }
        if any {
            ContentResult::Text(out)
        } else {
            ContentResult::Normal
        }
    }

    pub(crate) fn apply_position_try(&self, style: &mut Style, name: &str) -> bool {
        let Some(rule) = self
            .position_tries
            .iter()
            .rev()
            .find(|rule| rule.name == name)
        else {
            return false;
        };
        let rtl = style.rtl;
        for declaration in &rule.declarations {
            if let Some(physical) =
                map_logical_single(&declaration.property, style.writing_mode, rtl)
            {
                apply_declaration(style, physical, &declaration.value);
            } else if let Some([first, second]) =
                map_logical_pair(&declaration.property, style.writing_mode, rtl)
            {
                let words = split_words(&declaration.value);
                if let Some(&one) = words.first() {
                    let two = words.get(1).copied().unwrap_or(one);
                    apply_declaration(style, first, one);
                    apply_declaration(style, second, two);
                }
            } else {
                apply_declaration(style, &declaration.property, &declaration.value);
            }
        }
        true
    }

    // the animated values of an element at a normalized eased progress, blended between keyframes
    #[allow(clippy::too_many_arguments)]
    fn animated_values_at_progress(
        &self,
        document: &Document,
        animation_name: &str,
        progress: f32,
        base: &BTreeMap<String, String>,
        custom_properties: &BTreeMap<String, String>,
        writing_mode: WritingMode,
        rtl: bool,
    ) -> Vec<(String, String)> {
        let Some(keyframes) = self
            .keyframes
            .iter()
            .find(|frames| frames.name == animation_name)
        else {
            return Vec::new();
        };
        if keyframes.stops.is_empty() {
            return Vec::new();
        }
        let keyframes =
            with_synthesized_endpoints(keyframes, base, custom_properties, writing_mode, rtl);
        let keyframes = &keyframes;
        if keyframes.stops.len() < 2 {
            return Vec::new();
        }
        let progress = progress.clamp(0.0, 1.0);
        let mut values = Vec::new();
        for pair in keyframes.stops.windows(2) {
            let (start, end) = (&pair[0], &pair[1]);
            if progress > end.progress && end.progress < 1.0 {
                continue;
            }
            let span = (end.progress - start.progress).max(f32::EPSILON);
            let local = ((progress - start.progress) / span).clamp(0.0, 1.0);
            for declaration in &start.declarations {
                let target = end
                    .declarations
                    .iter()
                    .find(|other| other.property == declaration.property);
                let value = match target {
                    Some(target) if declaration.property.starts_with("--") => {
                        let syntax = self
                            .registered_property(document, &declaration.property)
                            .map(|reg| &reg.syntax);
                        crate::interpolate::interpolate_custom_property(
                            syntax,
                            &declaration.value,
                            &target.value,
                            local,
                        )
                    }
                    Some(target) => crate::interpolate::interpolate_value(
                        &declaration.property,
                        &declaration.value,
                        &target.value,
                        local,
                    )
                    .unwrap_or_else(|| declaration.value.clone()),
                    None => declaration.value.clone(),
                };
                values.push((declaration.property.clone(), value));
            }
            break;
        }
        values
    }

    // the animated values of an element at the current clock, blended between keyframes
    #[allow(clippy::too_many_arguments)]
    fn animated_values_for(
        &self,
        document: &Document,
        animation: &Animation,
        now: u64,
        base: &BTreeMap<String, String>,
        custom_properties: &BTreeMap<String, String>,
        writing_mode: WritingMode,
        rtl: bool,
    ) -> Vec<(String, String)> {
        let Some(keyframes) = self
            .keyframes
            .iter()
            .find(|frames| frames.name == animation.name)
        else {
            return Vec::new();
        };
        if animation.duration == 0 || keyframes.stops.is_empty() {
            return Vec::new();
        }
        let keyframes =
            with_synthesized_endpoints(keyframes, base, custom_properties, writing_mode, rtl);
        let keyframes = &keyframes;
        if keyframes.stops.len() < 2 {
            return Vec::new();
        }
        let elapsed = now.saturating_sub(animation.delay);
        if now < animation.delay {
            return keyframes
                .stops
                .first()
                .map(|stop| declaration_pairs(&stop.declarations))
                .unwrap_or_default();
        }
        let cycle = elapsed as f32 / animation.duration as f32;
        if let Some(iterations) = animation.iterations
            && cycle >= iterations
        {
            let ended = if animation.alternate && (iterations.ceil() as u64).is_multiple_of(2) {
                keyframes.stops.first()
            } else {
                keyframes.stops.last()
            };
            return ended
                .map(|stop| declaration_pairs(&stop.declarations))
                .unwrap_or_default();
        }
        let mut progress = cycle.fract();
        if animation.alternate && !(cycle.floor() as u64).is_multiple_of(2) {
            progress = 1.0 - progress;
        }
        let progress = animation.timing.apply(progress);
        let mut values = Vec::new();
        for pair in keyframes.stops.windows(2) {
            let (start, end) = (&pair[0], &pair[1]);
            if progress > end.progress && end.progress < 1.0 {
                continue;
            }
            let span = (end.progress - start.progress).max(f32::EPSILON);
            let local = ((progress - start.progress) / span).clamp(0.0, 1.0);
            for declaration in &start.declarations {
                let target = end
                    .declarations
                    .iter()
                    .find(|other| other.property == declaration.property);
                let value = match target {
                    Some(target) if declaration.property.starts_with("--") => {
                        let syntax = self
                            .registered_property(document, &declaration.property)
                            .map(|reg| &reg.syntax);
                        crate::interpolate::interpolate_custom_property(
                            syntax,
                            &declaration.value,
                            &target.value,
                            local,
                        )
                    }
                    Some(target) => crate::interpolate::interpolate_value(
                        &declaration.property,
                        &declaration.value,
                        &target.value,
                        local,
                    )
                    .unwrap_or_else(|| declaration.value.clone()),
                    None => declaration.value.clone(),
                };
                values.push((declaration.property.clone(), value));
            }
            break;
        }
        values
    }

    // a pass over the whole document, which script asks for on every computed style and box
    // size it reads, so the last two are kept by the sheet, the document version and the state
    // they read; layout and transition sampling read different states
    pub(crate) fn populate_custom_properties(&self, document: &Document, state: &mut StyleState) {
        let versioned = self.custom_props_follow_versions()
            && !document.has_shadow_roots()
            && !self.has_registered_properties
            && !document.has_registered_properties();
        let document_key = if !versioned {
            (document.version(), 0)
        } else {
            (document.selector_version(), document.custom_style_version())
        };
        let doc_id = document.identity();
        let rules_version = document.rules_version();
        let state_key = StyleState {
            clock: 0,
            transitions: Shared::default(),
            animation_starts: Shared::default(),
            custom_properties: Shared::default(),
            root: None,
            ..state.clone()
        };
        let known = CUSTOM_PROPERTY_PASSES.with(|passes| {
            passes
                .borrow()
                .iter()
                .find(|pass| {
                    pass.sheet == self.identity
                        && pass.document == doc_id
                        && pass.rules_version == rules_version
                        && pass.version == document_key
                        && pass.state == state_key
                })
                .map(|pass| (pass.properties.clone(), pass.root))
        });
        if let Some((properties, root)) = known {
            state.custom_properties = properties;
            state.root = root;
            return;
        }
        // when only selector_version moved, reuse the last pass if nothing written or reached
        // could add, remove, or change any element's custom properties
        if versioned {
            let candidate = CUSTOM_PROPERTY_PASSES.with(|passes| {
                passes
                    .borrow()
                    .iter()
                    .enumerate()
                    .find(|(_, pass)| {
                        pass.sheet == self.identity
                            && pass.document == doc_id
                            && pass.rules_version == rules_version
                            && pass.version.1 == document_key.1
                            && pass.since != 0
                            && pass.state == state_key
                    })
                    .map(|(index, pass)| (index, pass.since, pass.properties.clone(), pass.root))
            });
            if let Some((index, since, properties, root)) = candidate
                && self.custom_properties_unchanged_since(document, state, since, root, &properties)
            {
                let stamp = document.change_stamp();
                CUSTOM_PROPERTY_PASSES.with(|passes| {
                    if let Some(pass) = passes.borrow_mut().get_mut(index) {
                        pass.version = document_key;
                        pass.since = stamp;
                    }
                });
                if cfg!(feature = "recheck") {
                    let mut fresh = state.clone();
                    self.populate_custom_properties_afresh(document, &mut fresh);
                    assert_eq!(
                        properties, fresh.custom_properties,
                        "incremental custom property reuse went stale"
                    );
                    assert_eq!(
                        root, fresh.root,
                        "incremental root element reuse went stale"
                    );
                }
                state.custom_properties = properties;
                state.root = root;
                return;
            }
        }
        crate::profile::count("style: custom properties worked out again");
        let stamp = document.change_stamp();
        self.populate_custom_properties_afresh(document, state);
        CUSTOM_PROPERTY_PASSES.with(|passes| {
            let mut passes = passes.borrow_mut();
            passes.insert(
                0,
                CustomPropertyPass {
                    sheet: self.identity,
                    document: doc_id,
                    rules_version,
                    version: document_key,
                    since: stamp,
                    state: state_key,
                    properties: state.custom_properties.clone(),
                    root: state.root,
                },
            );
            passes.truncate(2);
        });
    }

    fn custom_properties_unchanged_since(
        &self,
        document: &Document,
        state: &mut StyleState,
        since: u64,
        cached_root: Option<NodeId>,
        cached: &HashMap<NodeId, BTreeMap<String, String>>,
    ) -> bool {
        let written = document.written_since(since);
        if written.is_empty() {
            return cached.keys().all(|&node| document.is_connected(node))
                && cached_root.is_none_or(|root| document.is_connected(root));
        }
        let mut roots = Vec::with_capacity(written.len());
        let mut reach = self.selector_reach();
        let has_written_element = written.iter().any(|&node| document.element(node).is_some());
        if reach == SelectorReach::Anywhere && has_written_element {
            let Some(has_roots) = self.has_reach(
                document,
                written
                    .iter()
                    .copied()
                    .filter(|&node| document.element(node).is_some()),
            ) else {
                return false;
            };
            roots.extend(has_roots);
            reach = SelectorReach::Siblings;
        }
        if reach == SelectorReach::Siblings {
            let Some(changes) = document.selector_changes_since(since) else {
                return false;
            };
            for (node, _) in changes.filter(|(_, changed)| self.reaches_siblings(changed)) {
                let Some(parent) = document.parent(node) else {
                    continue;
                };
                if !document.is_connected(parent) {
                    continue;
                }
                for &sibling in document.children(parent) {
                    if sibling != node {
                        roots.push(sibling);
                    }
                }
            }
        }
        roots.extend(written);
        let mut dirty = crate::hashing::HashSet::default();
        let mut stack = Vec::new();
        let doc_root = document.root();
        for root in roots {
            if !dirty.insert(root) {
                continue;
            }
            stack.push(root);
            while let Some(node) = stack.pop() {
                if node == doc_root {
                    return false;
                }
                for &child in document.children(node) {
                    if dirty.insert(child) {
                        stack.push(child);
                    }
                }
            }
        }
        if cached_root.is_some_and(|root| !document.is_connected(root) || dirty.contains(&root)) {
            return false;
        }
        if cached
            .keys()
            .any(|&node| !document.is_connected(node) || dirty.contains(&node))
        {
            return false;
        }
        let saved_root = state.root;
        state.root = cached_root;
        let unchanged = !dirty.iter().any(|&node| {
            document.element(node).is_some_and(|element| {
                self.may_declare_custom_property(document, node, element, state)
            })
        });
        state.root = saved_root;
        unchanged
    }

    fn may_declare_custom_property(
        &self,
        document: &Document,
        node: NodeId,
        element: &Element,
        state: &StyleState,
    ) -> bool {
        if !document.style_blocked(node)
            && element
                .attr("style")
                .is_some_and(|inline| inline.contains("--"))
        {
            return true;
        }
        if !self.has_custom_properties {
            return false;
        }
        let is_root = is_root_element(document, node, state);
        if !self
            .custom_prop_index
            .has_candidates(element, None, is_root)
        {
            return false;
        }
        let elem_bloom = element.class_bloom();
        let ancestors = ancestor_bloom(document, node);
        let active_flags = active_state_flags(state);
        self.custom_prop_index
            .any_candidate(element, None, is_root, |entry| {
                if !entry.passes_prefilter(elem_bloom, ancestors, active_flags) {
                    return false;
                }
                let rule = &self.rules[entry.rule as usize];
                let selector = &rule.selectors[entry.selector_index()];
                if !rule.applies(document, node, state) {
                    return false;
                }
                if rule.scopes == 0 {
                    selector.matches_checked(document, node, None, state)
                } else {
                    match_scoped_rule(
                        &self.scope_chains[rule.scopes as usize - 1],
                        selector,
                        document,
                        node,
                        None,
                        state,
                    )
                    .is_some()
                }
            })
    }

    // resolves one --* custom property on `node` by walking only `node` and its ancestors,
    // without running a full-document custom-property pass
    pub(crate) fn custom_property_value(
        &self,
        document: &Document,
        node: NodeId,
        name: &str,
        state: &StyleState,
    ) -> Option<String> {
        document.element(node)?;
        if let Some(animated) = self.animated_custom_property_value(document, node, name, state) {
            return Some(animated);
        }
        let has_regs = self.has_registered_properties || document.has_registered_properties();
        let versioned =
            self.custom_props_follow_versions() && !document.has_shadow_roots() && !has_regs;
        let document_key = if !versioned {
            (document.version(), 0)
        } else {
            (document.selector_version(), document.custom_style_version())
        };
        let doc_id = document.identity();
        let rules_version = document.rules_version();
        let state_key = StyleState {
            clock: 0,
            transitions: Shared::default(),
            animation_starts: Shared::default(),
            custom_properties: Shared::default(),
            root: None,
            ..state.clone()
        };
        let cached = CUSTOM_PROPERTY_PASSES.with(|passes| {
            passes
                .borrow()
                .iter()
                .find(|pass| {
                    pass.sheet == self.identity
                        && pass.document == doc_id
                        && pass.rules_version == rules_version
                        && pass.version == document_key
                        && pass.state == state_key
                })
                .map(|pass| pass.properties.clone())
        });
        if let Some(properties) = cached {
            let mut current = Some(node);
            while let Some(id) = current {
                if let Some(map) = properties.get(&id) {
                    let raw = map.get(name)?;
                    return resolve_custom_value(raw, map).map(std::borrow::Cow::into_owned);
                }
                current = document.parent(id);
            }
            return self
                .registered_property(document, name)
                .and_then(|reg| reg.initial_value.clone());
        }
        if has_regs {
            let mut probe_state = state.clone();
            self.populate_custom_properties(document, &mut probe_state);
            let map = inherited_custom_properties(&probe_state, document, node)?;
            let raw = map.get(name)?;
            return resolve_custom_value(raw, map).map(std::borrow::Cow::into_owned);
        }
        let mut chain = std::iter::once(node)
            .chain(document.ancestors(node))
            .filter(|&id| document.element(id).is_some())
            .collect::<Vec<_>>();
        chain.reverse();
        let mut probe_state = state.clone();
        if probe_state.root.is_none() {
            probe_state.root = root_element(document);
        }
        let shadows = document.has_shadow_roots();
        let _styles = memoize_styles();
        let mut collected: Option<BTreeMap<String, String>> = None;
        for current in chain {
            let check = shadows
                || document.element(current).is_some_and(|element| {
                    self.may_declare_custom_property(document, current, element, &probe_state)
                });
            if !check {
                continue;
            }
            for (property, (_, _, value)) in self
                .cascaded_values(document, current, None, &probe_state)
                .iter()
            {
                if !property.starts_with("--") {
                    continue;
                }
                let properties = collected.get_or_insert_with(BTreeMap::new);
                match value.trim().to_ascii_lowercase().as_str() {
                    "initial" => {
                        properties.remove(property);
                    }
                    "inherit" | "unset" => {}
                    _ => {
                        properties.insert(property.clone(), value.clone());
                    }
                }
            }
        }
        let map = collected?;
        let raw = map.get(name)?;
        resolve_custom_value(raw, &map).map(std::borrow::Cow::into_owned)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn own_animated_custom_properties(
        &self,
        document: &Document,
        node: NodeId,
        state: &StyleState,
    ) -> Option<BTreeMap<String, String>> {
        if state.reduced_motion {
            return None;
        }
        let mut out: Option<BTreeMap<String, String>> = None;
        let empty = BTreeMap::new();
        let custom_props = inherited_custom_properties(state, document, node).unwrap_or(&empty);
        if self.has_starting_style {
            let entries: Vec<(AnimatableProperty, TransitionState)> = {
                let store = self.starting_transitions.borrow();
                if store.document == document.identity() {
                    store
                        .active
                        .get(&node)
                        .map(|map| {
                            map.iter()
                                .filter(|(p, _)| p.is_custom())
                                .map(|(&p, t)| (p, t.clone()))
                                .collect()
                        })
                        .unwrap_or_default()
                } else {
                    Vec::new()
                }
            };
            for (property, active) in entries {
                if let Some(explicit) = state.transitions.get(&(node, property))
                    && explicit.started >= active.started
                {
                    continue;
                }
                let name = property.name();
                let elapsed = state.clock.saturating_sub(active.started);
                let val = if elapsed < active.delay {
                    active.from.clone()
                } else {
                    let progress = if active.duration == 0 {
                        1.0
                    } else {
                        ((elapsed - active.delay) as f32 / active.duration as f32).min(1.0)
                    };
                    if progress >= 1.0 {
                        continue;
                    }
                    let syntax = self
                        .registered_property(document, name)
                        .map(|reg| &reg.syntax);
                    crate::interpolate::interpolate_custom_property(
                        syntax,
                        &active.from,
                        &active.to,
                        active.timing.apply(progress),
                    )
                };
                out.get_or_insert_with(BTreeMap::new)
                    .insert(name.to_string(), val);
            }
        }
        if !state.transitions.is_empty() {
            let range =
                (node, AnimatableProperty::CUSTOM_FIRST)..=(node, AnimatableProperty::CUSTOM_LAST);
            for ((_, property), active) in state.transitions.range(range) {
                let name = property.name();
                let elapsed = state.clock.saturating_sub(active.started);
                let val = if elapsed < active.delay {
                    active.from.clone()
                } else {
                    let progress = if active.duration == 0 {
                        1.0
                    } else {
                        ((elapsed - active.delay) as f32 / active.duration as f32).min(1.0)
                    };
                    if progress >= 1.0 {
                        continue;
                    }
                    let syntax = self
                        .registered_property(document, name)
                        .map(|reg| &reg.syntax);
                    crate::interpolate::interpolate_custom_property(
                        syntax,
                        &active.from,
                        &active.to,
                        active.timing.apply(progress),
                    )
                };
                out.get_or_insert_with(BTreeMap::new)
                    .insert(name.to_string(), val);
            }
        }
        if self.has_animations || has_active_scroll_timelines() {
            let cascaded = self.cascaded_values(document, node, None, state);
            if cascaded.contains_key("animation") || cascaded.contains_key("animation-name") {
                let non_auto_timeline = cascaded.get("animation-timeline").is_some_and(|tl| {
                    let reset_by_shorthand = cascaded
                        .get("animation")
                        .is_some_and(|sh| (sh.0, sh.1) > (tl.0, tl.1));
                    !reset_by_shorthand
                        && parse_animation_timeline(&tl.2)
                            .is_some_and(|parsed| !matches!(parsed, AnimationTimeline::Auto))
                });
                let identity = CascadeIdentity(
                    cascaded,
                    WritingMode::HorizontalTb,
                    false,
                    false,
                    Display::Block,
                );
                if let Some(animation) = identity.animation(Some(custom_props)) {
                    let base = BTreeMap::new();
                    if let Some(raw_progress) = scroll_timeline_progress_for(node) {
                        if let Some(eased) =
                            eval_scroll_animation_progress(&animation, raw_progress)
                        {
                            for (prop, val) in self.animated_values_at_progress(
                                document,
                                &animation.name,
                                eased,
                                &base,
                                custom_props,
                                WritingMode::HorizontalTb,
                                false,
                            ) {
                                if prop.starts_with("--") {
                                    out.get_or_insert_with(BTreeMap::new).insert(prop, val);
                                }
                            }
                        }
                    } else if !non_auto_timeline && animation.duration > 0 {
                        let started = state.animation_starts.get(&node).copied().unwrap_or(0);
                        let now = state.clock.saturating_sub(started);
                        for (prop, val) in self.animated_values_for(
                            document,
                            &animation,
                            now,
                            &base,
                            custom_props,
                            WritingMode::HorizontalTb,
                            false,
                        ) {
                            if prop.starts_with("--") {
                                out.get_or_insert_with(BTreeMap::new).insert(prop, val);
                            }
                        }
                    }
                }
            }
        }
        if let Some(animations) = state.script_animations.get(&node) {
            for animation in animations {
                let (vals, _) = animation.sample_with(state.clock, |p| {
                    self.registered_property(document, p).map(|reg| &reg.syntax)
                });
                for (prop, val) in vals {
                    if prop.starts_with("--") {
                        out.get_or_insert_with(BTreeMap::new).insert(prop, val);
                    }
                }
            }
        }
        out
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn animated_custom_property_value(
        &self,
        document: &Document,
        node: NodeId,
        name: &str,
        state: &StyleState,
    ) -> Option<String> {
        if state.reduced_motion
            || (state.transitions.is_empty()
                && !self.has_animations
                && state.script_animations.is_empty())
        {
            return None;
        }
        if let Some(own) = self.own_animated_custom_properties(document, node, state)
            && let Some(val) = own.get(name)
        {
            return Some(val.clone());
        }
        // check ancestors only if property inherits (unregistered or registered with inherits: true)
        let inherits = self
            .registered_property(document, name)
            .is_none_or(|reg| reg.inherits);
        if !inherits {
            return None;
        }
        for ancestor in document.ancestors(node) {
            if document.element(ancestor).is_none() {
                continue;
            }
            if let Some(anc) = self.own_animated_custom_properties(document, ancestor, state)
                && let Some(val) = anc.get(name)
            {
                return Some(val.clone());
            }
        }
        None
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn collect_inherited_animated_custom_properties(
        &self,
        document: &Document,
        node: NodeId,
        state: &StyleState,
        into: &mut Option<BTreeMap<String, String>>,
    ) {
        for ancestor in document.ancestors(node) {
            if document.element(ancestor).is_none() {
                continue;
            }
            let Some(anc_map) = self.own_animated_custom_properties(document, ancestor, state)
            else {
                continue;
            };
            for (prop, val) in anc_map {
                let inherits = self
                    .registered_property(document, &prop)
                    .is_none_or(|reg| reg.inherits);
                if inherits {
                    into.get_or_insert_with(BTreeMap::new)
                        .entry(prop)
                        .or_insert(val);
                }
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn reapply_var_declarations_with_overrides(
        &self,
        style: &mut Style,
        cascaded: &Cascade,
        base_custom: &BTreeMap<String, String>,
        overrides: &BTreeMap<String, String>,
        extra_animated: &[(String, String)],
    ) {
        let mut merged = base_custom.clone();
        for (k, v) in overrides {
            merged.insert(k.clone(), v.clone());
        }
        let mut entries: Vec<(u8, Specificity, usize, &str, &str)> = Vec::new();
        for (property, (rank, order, value)) in cascaded.iter() {
            let prop = property.as_str();
            if prop.starts_with("--") || find_var_function(value).is_none() {
                continue;
            }
            let priority = match prop {
                "writing-mode" | "direction" | "text-orientation" => 0,
                "color" => 1,
                _ => 2,
            };
            entries.push((priority, *rank, *order, prop, value.as_str()));
        }
        if entries.len() > 1 {
            entries.sort_unstable_by_key(|&(p, r, o, _, _)| (p, r, o));
        }
        for (_, _, _, property, raw) in entries {
            if let Some(resolved) = resolve_custom_value(raw, &merged) {
                apply_declaration(style, property, &resolved);
            }
        }
        for (property, raw) in extra_animated {
            if !property.starts_with("--")
                && find_var_function(raw).is_some()
                && let Some(resolved) = resolve_custom_value(raw, &merged)
            {
                apply_declaration(style, property, &resolved);
            }
        }
    }

    pub(crate) fn resolved_custom_properties(
        &self,
        document: &Document,
        node: NodeId,
        state: &StyleState,
    ) -> BTreeMap<String, String> {
        let Some(map) = inherited_custom_properties(state, document, node) else {
            return BTreeMap::new();
        };
        map.iter()
            .filter_map(|(name, raw)| {
                Some((name.clone(), resolve_custom_value(raw, map)?.into_owned()))
            })
            .collect()
    }

    fn effective_registrations<'a>(
        &'a self,
        document: &'a Document,
    ) -> BTreeMap<&'a str, &'a PropertyRegistration> {
        let mut regs: BTreeMap<&'a str, &'a PropertyRegistration> = self
            .registered_properties
            .iter()
            .map(|(k, v)| (k.as_str(), v))
            .collect();
        for reg in document.registered_properties() {
            regs.insert(reg.name.as_str(), reg);
        }
        regs
    }

    fn populate_custom_properties_afresh(&self, document: &Document, state: &mut StyleState) {
        let _profile = crate::profile::scope("style: custom properties");
        state.custom_properties = Shared::default();
        let top = document
            .element_children(document.root())
            .collect::<Vec<_>>();
        state.root = root_element_from(document, &top);
        let mut custom = HashMap::default();
        // only cascades are asked for here, and they read none of what this pass writes
        let _styles = memoize_styles();
        let shadows = document.has_shadow_roots();
        if self.has_registered_properties || document.has_registered_properties() {
            let regs = self.effective_registrations(document);
            let mut initial_map = BTreeMap::new();
            for (&name, &reg) in &regs {
                if let Some(init) = &reg.initial_value {
                    initial_map.insert(name.to_string(), init.clone());
                }
            }
            for node in top {
                self.populate_element_custom_properties_registered(
                    document,
                    node,
                    &initial_map,
                    &regs,
                    16.0,
                    true,
                    state,
                    shadows,
                    &mut custom,
                );
            }
        } else {
            let inherited = BTreeMap::new();
            for node in top {
                self.populate_element_custom_properties(
                    document,
                    node,
                    &inherited,
                    state,
                    shadows,
                    &mut custom,
                );
            }
        }
        state.custom_properties = Shared::from_value(custom);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    #[allow(clippy::too_many_arguments)]
    fn populate_element_custom_properties_registered(
        &self,
        document: &Document,
        node: NodeId,
        inherited: &BTreeMap<String, String>,
        regs: &BTreeMap<&str, &PropertyRegistration>,
        parent_font_size: f32,
        is_top: bool,
        state: &StyleState,
        shadows: bool,
        custom: &mut HashMap<NodeId, BTreeMap<String, String>>,
    ) {
        let mut own: Option<BTreeMap<String, String>> = None;
        // reset non-inherited registered properties to their initial value unless parent already matches
        for (&name, &reg) in regs {
            if reg.inherits {
                continue;
            }
            let parent_val = inherited.get(name).map(String::as_str);
            let init_val = reg.initial_value.as_deref();
            if parent_val != init_val {
                let properties = own.get_or_insert_with(|| inherited.clone());
                match init_val {
                    Some(v) => {
                        properties.insert(name.to_string(), v.to_string());
                    }
                    None => {
                        properties.remove(name);
                    }
                }
            }
        }
        if is_top && !inherited.is_empty() && own.is_none() {
            own = Some(inherited.clone());
        }
        let mut font_size = parent_font_size;
        let check = shadows
            || document.element(node).is_some_and(|element| {
                self.may_declare_custom_property(document, node, element, state)
            });
        let cascaded = if check {
            Some(self.cascaded_values(document, node, None, state))
        } else {
            None
        };
        if let Some(cascaded) = &cascaded {
            if let Some((_, _, fs_raw)) = cascaded.get("font-size")
                && let Some(resolved_fs) =
                    resolve_custom_value(fs_raw, own.as_ref().unwrap_or(inherited))
                && let Some(len) = parse_length(&resolved_fs)
                && let Some(px) = len.resolve(parent_font_size, parent_font_size)
                && px > 0.0
            {
                font_size = px;
            }
            let mut declared_custom: Vec<(&str, &str)> = Vec::new();
            for (property, (_, _, value)) in cascaded.iter() {
                if property.starts_with("--") {
                    declared_custom.push((property.as_str(), value.as_str()));
                }
            }
            if !declared_custom.is_empty() {
                let properties = own.get_or_insert_with(|| inherited.clone());
                let fallback_for = |prop: &str| -> Option<String> {
                    if let Some(&reg) = regs.get(prop) {
                        if reg.inherits {
                            inherited
                                .get(prop)
                                .cloned()
                                .or_else(|| reg.initial_value.clone())
                        } else {
                            reg.initial_value.clone()
                        }
                    } else {
                        inherited.get(prop).cloned()
                    }
                };
                // stage raw declarations so sibling var(--other) references resolve on the same element
                let mut staged = properties.clone();
                for &(prop, raw) in &declared_custom {
                    match raw.trim().to_ascii_lowercase().as_str() {
                        "initial" => {
                            if let Some(init) =
                                regs.get(prop).and_then(|r| r.initial_value.as_ref())
                            {
                                staged.insert(prop.to_string(), init.clone());
                            } else {
                                staged.remove(prop);
                            }
                        }
                        "inherit" => {
                            if let Some(v) = inherited.get(prop) {
                                staged.insert(prop.to_string(), v.clone());
                            } else {
                                staged.remove(prop);
                            }
                        }
                        "unset" => match fallback_for(prop) {
                            Some(v) => {
                                staged.insert(prop.to_string(), v);
                            }
                            None => {
                                staged.remove(prop);
                            }
                        },
                        _ => {
                            staged.insert(prop.to_string(), raw.to_string());
                        }
                    }
                }
                for &(prop, raw) in &declared_custom {
                    let lower = raw.trim().to_ascii_lowercase();
                    match lower.as_str() {
                        "initial" => {
                            if let Some(init) =
                                regs.get(prop).and_then(|r| r.initial_value.as_ref())
                            {
                                properties.insert(prop.to_string(), init.clone());
                            } else {
                                properties.remove(prop);
                            }
                        }
                        "inherit" => {
                            if let Some(v) = inherited.get(prop) {
                                properties.insert(prop.to_string(), v.clone());
                            } else {
                                properties.remove(prop);
                            }
                        }
                        "unset" => match fallback_for(prop) {
                            Some(v) => {
                                properties.insert(prop.to_string(), v);
                            }
                            None => {
                                properties.remove(prop);
                            }
                        },
                        _ => {
                            if let Some(&reg) = regs.get(prop) {
                                let substituted = resolve_custom_value(raw, &staged);
                                let validated = substituted.as_deref().and_then(|sub| {
                                    validate_registered_value(&reg.syntax, sub, false, font_size)
                                });
                                match validated {
                                    Some(canon) => {
                                        properties.insert(prop.to_string(), canon);
                                    }
                                    None => match fallback_for(prop) {
                                        Some(v) => {
                                            properties.insert(prop.to_string(), v);
                                        }
                                        None => {
                                            properties.remove(prop);
                                        }
                                    },
                                }
                            } else {
                                properties.insert(prop.to_string(), raw.to_string());
                            }
                        }
                    }
                }
            }
        }
        let properties = own.as_ref().unwrap_or(inherited);
        for child in document.element_children(node) {
            self.populate_element_custom_properties_registered(
                document, child, properties, regs, font_size, false, state, shadows, custom,
            );
        }
        if shadows && let Some(shadow) = document.shadow_root(node) {
            for child in document.element_children(shadow) {
                self.populate_element_custom_properties_registered(
                    document, child, properties, regs, font_size, false, state, shadows, custom,
                );
            }
        }
        if let Some(own) = own {
            custom.insert(node, own);
        }
    }

    fn populate_element_custom_properties(
        &self,
        document: &Document,
        node: NodeId,
        inherited: &BTreeMap<String, String>,
        state: &StyleState,
        shadows: bool,
        custom: &mut HashMap<NodeId, BTreeMap<String, String>>,
    ) {
        // most elements declare none and pass on the map they inherited as it is
        let mut own = None;
        let check = shadows
            || document.element(node).is_some_and(|element| {
                self.may_declare_custom_property(document, node, element, state)
            });
        if check {
            for (property, (_, _, value)) in
                self.cascaded_values(document, node, None, state).iter()
            {
                if !property.starts_with("--") {
                    continue;
                }
                let properties = own.get_or_insert_with(|| inherited.clone());
                match value.trim().to_ascii_lowercase().as_str() {
                    "initial" => {
                        properties.remove(property);
                    }
                    "inherit" | "unset" => {}
                    _ => {
                        properties.insert(property.clone(), value.clone());
                    }
                }
            }
        }
        let properties = own.as_ref().unwrap_or(inherited);
        for child in document.element_children(node) {
            self.populate_element_custom_properties(
                document, child, properties, state, shadows, custom,
            );
        }
        if shadows && let Some(shadow) = document.shadow_root(node) {
            for child in document.element_children(shadow) {
                self.populate_element_custom_properties(
                    document, child, properties, state, shadows, custom,
                );
            }
        }
        if let Some(own) = own {
            custom.insert(node, own);
        }
    }

    // checks ::before and ::after together so elements without matching content rules skip memo lookups
    pub(crate) fn generated_content_pair(
        &self,
        document: &Document,
        node: NodeId,
        state: &StyleState,
    ) -> [Option<String>; 2] {
        if !self.has_generated_content() && !document.has_shadow_roots() {
            return [None, None];
        }
        let mut check = [true, true];
        if !document.has_shadow_roots() {
            let Some(element) = document.element(node) else {
                return [None, None];
            };
            let is_root = is_root_element(document, node, state);
            let before_has = self.generated_content_index.has_candidates(
                element,
                Some(PseudoElement::Before),
                is_root,
            );
            let after_has = self.generated_content_index.has_candidates(
                element,
                Some(PseudoElement::After),
                is_root,
            );
            if !before_has && !after_has {
                return [None, None];
            }
            // run cheap bloom and state prefilter once before touching content memo
            let elem_bloom = element.class_bloom();
            let ancestors = ancestor_bloom(document, node);
            let active_flags = active_state_flags(state);
            check = [
                before_has
                    && self.generated_content_index.any_candidate(
                        element,
                        Some(PseudoElement::Before),
                        is_root,
                        |entry| entry.passes_prefilter(elem_bloom, ancestors, active_flags),
                    ),
                after_has
                    && self.generated_content_index.any_candidate(
                        element,
                        Some(PseudoElement::After),
                        is_root,
                        |entry| entry.passes_prefilter(elem_bloom, ancestors, active_flags),
                    ),
            ];
            if !check[0] && !check[1] {
                return [None, None];
            }
        }
        [
            (check[0], PseudoElement::Before),
            (check[1], PseudoElement::After),
        ]
        .map(|(enabled, pseudo)| {
            enabled
                .then(|| {
                    self.generated_content(StyleContext {
                        document,
                        node,
                        pseudo: Some(pseudo),
                        parent_font_size: 16.0,
                        parent_color: Color::BLACK,
                        parent_weight: FontWeight::NORMAL,
                        parent_text: SharedText::default(),
                        state,
                    })
                })
                .flatten()
        })
    }

    // the content string of a generated box, which is what decides whether it exists
    pub(crate) fn generated_content(&self, context: StyleContext<'_>) -> Option<String> {
        if !self.has_generated_content() && !context.document.has_shadow_roots() {
            return None;
        }
        let key = (context.node, context.pseudo);
        let known = CONTENT_MEMO.with(|memo| memo.borrow().as_ref()?.get(&key).cloned());
        if let Some(content) = known {
            return content;
        }
        let content = self.cascade_content(context);
        CONTENT_MEMO.with(|memo| {
            if let Some(memo) = memo.borrow_mut().as_mut() {
                memo.insert(key, content.clone());
            }
        });
        content
    }

    fn cascade_content(&self, context: StyleContext<'_>) -> Option<String> {
        if !context.document.has_shadow_roots() {
            let element = context.document.element(context.node)?;
            let is_root = is_root_element(context.document, context.node, context.state);
            let elem_bloom = element.class_bloom();
            let ancestors = ancestor_bloom(context.document, context.node);
            let active_flags = active_state_flags(context.state);
            let may_generate = self.generated_content_index.any_candidate(
                element,
                context.pseudo,
                is_root,
                |entry| {
                    if !entry.passes_prefilter(elem_bloom, ancestors, active_flags) {
                        return false;
                    }
                    let rule = &self.rules[entry.rule as usize];
                    if !rule.applies(context.document, context.node, context.state) {
                        return false;
                    }
                    let selector = &rule.selectors[entry.selector_index()];
                    if rule.scopes == 0 {
                        selector.matches_checked(
                            context.document,
                            context.node,
                            context.pseudo,
                            context.state,
                        )
                    } else {
                        match_scoped_rule(
                            &self.scope_chains[rule.scopes as usize - 1],
                            selector,
                            context.document,
                            context.node,
                            context.pseudo,
                            context.state,
                        )
                        .is_some()
                    }
                },
            );
            if !may_generate {
                return None;
            }
        }
        let values = self.cascaded_values(
            context.document,
            context.node,
            context.pseudo,
            context.state,
        );
        let (_, _, raw) = values.get("content")?;
        let empty = BTreeMap::new();
        let custom_properties =
            inherited_custom_properties(context.state, context.document, context.node)
                .unwrap_or(&empty);
        let resolved = resolve_custom_value(raw, custom_properties)?;
        let resolved = resolved.trim();
        if resolved.eq_ignore_ascii_case("none") || resolved.eq_ignore_ascii_case("normal") {
            return None;
        }
        let quoted = resolved
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .or_else(|| {
                resolved
                    .strip_prefix('\'')
                    .and_then(|rest| rest.strip_suffix('\''))
            })?;
        Some(quoted.to_string())
    }

    pub(crate) fn has_auto_content_visibility(&self) -> bool {
        self.has_auto_content_visibility
    }

    pub(crate) fn style_for(&self, context: StyleContext<'_>) -> Style {
        if !STYLE_MEMO.with(|memo| memo.borrow().is_some()) {
            return self.compute_style(context);
        }
        *self.style_for_rc(context)
    }

    pub(crate) fn style_for_rc(&self, context: StyleContext<'_>) -> Rc<Style> {
        let key = (context.node, context.pseudo);
        let environment = layout_environment();
        let zero_font = ZERO_FONT.with(std::cell::Cell::get);
        let lookup = STYLE_MEMO.with(|memo| {
            let borrow = memo.borrow();
            let memo = borrow.as_ref()?;
            Some(memo.entries.get(&key).and_then(|entries| {
                entries
                    .iter()
                    .find(|(seen, _, _, _)| {
                        seen.stylesheet == self
                            && seen.document == context.document
                            && seen.state == context.state
                            && seen.parent.0 == context.parent_font_size
                            && seen.parent.1 == context.parent_color
                            && seen.parent.2 == context.parent_weight
                            && seen.parent.3 == context.parent_text
                            && seen.environment == environment
                            && seen.zero_font == zero_font
                    })
                    .map(|(_, style, wake, moving)| (style.clone(), *wake, *moving))
            }))
        });
        let Some(known) = lookup else {
            return Rc::new(self.compute_style(context));
        };
        if let Some((style, wake, moving)) = known {
            if let Some(delay) = wake {
                note_animation_wake(delay);
            }
            // a style is only moving through what it sampled of motion, which reads the clock
            if moving {
                report_clock_read();
            }
            return style;
        }
        let inputs = StyleInputs {
            stylesheet: self,
            document: context.document,
            state: context.state,
            parent: (
                context.parent_font_size,
                context.parent_color,
                context.parent_weight,
                context.parent_text.clone(),
            ),
            environment,
            zero_font,
        };
        let own = context.pseudo.is_none().then_some(context.node);
        let element = own.and_then(|node| context.document.element(node));
        let name = match context.pseudo {
            Some(pseudo) => pseudo.tag(),
            None => element.map_or("", |element| element.name.as_str()),
        };
        let hidden = element
            .and_then(|element| element.attr("hidden"))
            .is_some_and(|hidden| !hidden.eq_ignore_ascii_case("until-found"));
        let cascaded = self.cascaded_values_with_memo(
            context.document,
            context.node,
            context.pseudo,
            context.state,
            true,
        );
        let custom_properties =
            inherited_custom_properties(context.state, context.document, context.node);
        let has_reg_motion = (self.has_registered_properties
            || context.document.has_registered_properties())
            && !context.state.reduced_motion
            && (!context.state.transitions.is_empty()
                || self.has_animations
                || !context.state.script_animations.is_empty()
                || has_active_scroll_timelines());
        let eligible = self.follows_versions()
            && !context.document.has_shadow_roots()
            && context.state.forced_colors.is_none()
            && name != "svg"
            && !has_reg_motion
            && !has_active_scroll_timelines()
            && own.is_none_or(|node| {
                let sized_media = matches!(name, "img" | "canvas" | "video")
                    && context.state.image_sizes.contains_key(&node);
                !sized_media
                    && !context.state.script_animations.contains_key(&node)
                    && !has_node_transition(context.state, node)
                    && !self.has_starting_transition(context.document, node)
            });
        let cascade_key = eligible.then(|| {
            let key = CascadeStyleKey {
                stylesheet: self,
                state: context.state,
                cascade: Rc::as_ptr(&cascaded),
                custom_properties: custom_properties.map_or(std::ptr::null(), std::ptr::from_ref),
                default_display: default_display(name),
                default_tag: default_tag_kind(name),
                hidden,
                color_scheme: context.state.color_scheme,
                reduced_motion: context.state.reduced_motion,
                parent: (
                    context.parent_font_size,
                    context.parent_color,
                    context.parent_weight,
                    context.parent_text.clone(),
                ),
                environment,
                zero_font,
            };
            let hash = key.hash_key();
            (hash, key)
        });
        let mut inputs = Some(inputs);
        if let Some((hash, ref ckey)) = cascade_key {
            let hit = STYLE_MEMO.with(|memo| {
                let mut memo = memo.borrow_mut();
                let memo = memo.as_mut()?;
                let shared = memo
                    .by_cascade
                    .get(&hash)?
                    .iter()
                    .find(|(seen, _, _)| seen == ckey)
                    .map(|(_, _, style)| style.clone())?;
                memo.entries
                    .entry(key)
                    .or_insert_with(|| Vec::with_capacity(1))
                    .push((inputs.take().unwrap(), shared.clone(), None, false));
                Some(shared)
            });
            if let Some(style) = hit {
                if cfg!(feature = "recheck") {
                    let mut ignored = true;
                    let fresh = self.compute_style_with(
                        &context,
                        name,
                        hidden,
                        &cascaded,
                        custom_properties,
                        &mut ignored,
                    );
                    assert_eq!(*style, fresh, "cascade-keyed style cache went stale");
                }
                return style;
            }
        }
        let inputs = inputs.unwrap();
        let outer = ANIMATION_WAKE.with(std::cell::Cell::take);
        let reported = moment_reports();
        let mut shareable = cascade_key.is_some();
        let style = self.compute_style_with(
            &context,
            name,
            hidden,
            &cascaded,
            custom_properties,
            &mut shareable,
        );
        let moving = moment_reports() != reported;
        let wake = ANIMATION_WAKE.with(|current| current.replace(outer));
        if let Some(delay) = wake {
            note_animation_wake(delay);
        }
        let shared = STYLE_MEMO.with(|memo| {
            if let Some(memo) = memo.borrow_mut().as_mut() {
                let shared = memo.share(style);
                // most elements are styled under one set of inputs a pass
                memo.entries
                    .entry(key)
                    .or_insert_with(|| Vec::with_capacity(1))
                    .push((inputs, shared.clone(), wake, moving));
                if shareable
                    && !moving
                    && wake.is_none()
                    && let Some((hash, ckey)) = cascade_key
                {
                    memo.by_cascade
                        .entry(hash)
                        .or_insert_with(|| Vec::with_capacity(1))
                        .push((ckey, cascaded, shared.clone()));
                }
                return Some(shared);
            }
            None
        });
        shared.unwrap_or_else(|| Rc::new(style))
    }

    fn compute_style(&self, context: StyleContext<'_>) -> Style {
        let own = context.pseudo.is_none().then_some(context.node);
        let element = own.and_then(|node| context.document.element(node));
        let name = match context.pseudo {
            Some(pseudo) => pseudo.tag(),
            None => element.map_or("", |element| element.name.as_str()),
        };
        let hidden = element
            .and_then(|element| element.attr("hidden"))
            .is_some_and(|hidden| !hidden.eq_ignore_ascii_case("until-found"));
        let cascaded = self.cascaded_values(
            context.document,
            context.node,
            context.pseudo,
            context.state,
        );
        let custom_properties =
            inherited_custom_properties(context.state, context.document, context.node);
        let mut shareable = false;
        self.compute_style_with(
            &context,
            name,
            hidden,
            &cascaded,
            custom_properties,
            &mut shareable,
        )
    }

    #[cfg_attr(debug_assertions, inline(never))]
    #[allow(clippy::too_many_arguments)]
    fn apply_css_wide_keyword(
        &self,
        style: &mut Style,
        name: &str,
        hidden: bool,
        context: &StyleContext<'_>,
        property: &str,
        keyword: &str,
        shareable: &mut bool,
    ) {
        let initial = || {
            Style::default_for(
                "",
                16.0,
                Color::BLACK,
                FontWeight::NORMAL,
                Default::default(),
            )
        };
        let inherited = || {
            let mut base = Style::default_for(
                name,
                context.parent_font_size,
                context.parent_color,
                context.parent_weight,
                *context.parent_text,
            );
            if hidden {
                base.display = Display::None;
            }
            base
        };
        let from = if keyword == "initial" {
            initial()
        } else {
            inherited()
        };
        if !reset_inherited_property(style, &from, property) {
            let from = match keyword {
                "inherit" => {
                    *shareable = false;
                    self.parent_style(context)
                }
                "revert" | "revert-layer" => Some(from),
                _ => Some(initial()),
            };
            if let Some(from) = from {
                reset_property(style, &from, property);
            }
        }
    }

    fn compute_style_with(
        &self,
        context: &StyleContext<'_>,
        name: &str,
        hidden: bool,
        cascaded: &Cascade,
        custom_properties: Option<&BTreeMap<String, String>>,
        shareable: &mut bool,
    ) -> Style {
        let _profile = crate::profile::scope("style: compute");
        let StyleContext {
            document,
            node,
            pseudo,
            parent_font_size,
            parent_color,
            parent_weight,
            ref parent_text,
            state,
        } = *context;
        let parent_text_value = **parent_text;
        let mut style = Style::default_for(
            name,
            parent_font_size,
            parent_color,
            parent_weight,
            parent_text_value,
        );
        // the user agent hides elements with the hidden attribute, below any author display
        if hidden {
            style.display = Display::None;
        }
        crate::colors::use_system_colors(state.system_colors());
        let empty_properties = BTreeMap::new();
        let custom_properties = custom_properties.unwrap_or(&empty_properties);
        // motion state belongs to the element itself, not to its generated boxes
        let own = pseudo.is_none().then_some(node);
        let mut animation_builder: Option<AnimationBuilder> = None;
        let mut base_values = BTreeMap::new();
        // declarations apply in cascade order, with writing-mode/direction and color resolved first
        let mut values: Vec<(u8, Specificity, usize, &str, &str)> =
            Vec::with_capacity(cascaded.len());
        let mut has_animation = false;
        let mut all_index = None;
        let mut sorted = true;
        for (property, (rank, order, value)) in cascaded.iter() {
            let prop = property.as_str();
            if prop.starts_with("--") {
                continue;
            }
            let priority = match prop {
                "writing-mode" | "direction" | "text-orientation" => 0,
                "color" => 1,
                "animation" | "animation-name" => {
                    has_animation = true;
                    2
                }
                "all" => {
                    all_index = Some(values.len());
                    2
                }
                _ => 2,
            };
            if sorted
                && let Some(&(prev_p, prev_r, prev_o, _, _)) = values.last()
                && (priority, *rank, *order) < (prev_p, prev_r, prev_o)
            {
                sorted = false;
            }
            values.push((priority, *rank, *order, prop, value.as_str()));
        }
        let needs_base = !state.reduced_motion && has_animation;
        if has_animation {
            animation_builder = Some(AnimationBuilder::default());
        }
        // all resets every declaration beneath it, so only those that outrank it remain
        if let Some(index) = all_index {
            let (_, rank, order, _, value) = values.swap_remove(index);
            apply_all_reset(
                &mut style,
                value,
                parent_font_size,
                parent_color,
                parent_weight,
                parent_text_value,
            );
            values.retain(|&(_, other_rank, other_order, _, _)| {
                (other_rank, other_order) > (rank, order)
            });
            sorted = false;
        }
        if !sorted && values.len() > 1 {
            if values.len() == 2 {
                if (values[1].0, values[1].1, values[1].2) < (values[0].0, values[0].1, values[0].2)
                {
                    values.swap(0, 1);
                }
            } else {
                values
                    .sort_unstable_by_key(|&(priority, rank, order, _, _)| (priority, rank, order));
            }
        }
        for (_, _, _, property, value) in values {
            let Some(value) = resolve_custom_value(value, custom_properties) else {
                continue;
            };
            if let Some(keyword) = css_wide_keyword(&value) {
                if let Some(builder) = animation_builder.as_mut()
                    && builder.apply(property, &value)
                {
                    continue;
                }
                self.apply_css_wide_keyword(
                    &mut style, name, hidden, context, property, keyword, shareable,
                );
                continue;
            }
            if let Some(builder) = animation_builder.as_mut()
                && builder.apply(property, &value)
            {
                if property == "animation" && style.scroll_timeline.is_some() {
                    mutate_scroll_timeline(&mut style, |data| {
                        data.animation_timeline = None;
                        data.animation_range = None;
                    });
                }
                continue;
            }
            apply_declaration(&mut style, property, &value);
            if needs_base {
                for (longhand, part) in
                    expand_declaration_for_motion(property, &value, style.writing_mode, style.rtl)
                {
                    base_values.insert(longhand, part);
                }
            }
        }
        let mut custom_overrides: Option<BTreeMap<String, String>> = None;
        let mut animated_var_decls: Vec<(String, String)> = Vec::new();
        // inherited animated custom properties from ancestors
        if !state.reduced_motion
            && (self.has_registered_properties || document.has_registered_properties())
            && (!state.transitions.is_empty()
                || self.has_starting_style
                || self.has_animations
                || !state.script_animations.is_empty()
                || has_active_scroll_timelines())
        {
            self.collect_inherited_animated_custom_properties(
                document,
                node,
                state,
                &mut custom_overrides,
            );
        }
        // a running transition replaces the declared value while it is in flight
        if let Some(node) = own
            && self.has_starting_style
            && !state.reduced_motion
        {
            self.apply_starting_transitions(
                document,
                node,
                state,
                &mut style,
                &mut custom_overrides,
                shareable,
            );
        }
        if let Some(node) = own
            && !state.transitions.is_empty()
            && !state.reduced_motion
        {
            let range = (node, AnimatableProperty::FIRST)..=(node, AnimatableProperty::LAST);
            for ((_, property), active) in state.transitions.range(range) {
                note_motion(own, std::iter::once(property.name()));
                let elapsed = state.clock.saturating_sub(active.started);
                if elapsed < active.delay {
                    if property.is_custom() {
                        custom_overrides
                            .get_or_insert_with(BTreeMap::new)
                            .insert(property.name().to_string(), active.from.clone());
                    } else {
                        apply_declaration(&mut style, property.name(), &active.from);
                    }
                    continue;
                }
                let progress = if active.duration == 0 {
                    1.0
                } else {
                    ((elapsed - active.delay) as f32 / active.duration as f32).min(1.0)
                };
                if progress >= 1.0 {
                    continue;
                }
                if property.is_custom() {
                    let syntax = self
                        .registered_property(document, property.name())
                        .map(|reg| &reg.syntax);
                    let value = crate::interpolate::interpolate_custom_property(
                        syntax,
                        &active.from,
                        &active.to,
                        active.timing.apply(progress),
                    );
                    custom_overrides
                        .get_or_insert_with(BTreeMap::new)
                        .insert(property.name().to_string(), value);
                } else if let Some(value) = crate::interpolate::interpolate_value(
                    property.name(),
                    &active.from,
                    &active.to,
                    active.timing.apply(progress),
                ) {
                    apply_declaration(&mut style, property.name(), &value);
                }
            }
        }
        // animated values win over the normal cascade, as the animation origin requires
        let animation = animation_builder.and_then(AnimationBuilder::finish);
        if let Some(animation) = animation.filter(|_| !state.reduced_motion) {
            let non_auto_timeline = style
                .scroll_timeline
                .as_ref()
                .and_then(|h| h.data().animation_timeline.clone())
                .is_some_and(|tl| !matches!(tl, AnimationTimeline::Auto));
            if non_auto_timeline {
                *shareable = false;
                report_moment();
                if let Some(raw_progress) = own.and_then(scroll_timeline_progress_for)
                    && let Some(eased) = eval_scroll_animation_progress(&animation, raw_progress)
                {
                    for (property, value) in self.animated_values_at_progress(
                        document,
                        &animation.name,
                        eased,
                        &base_values,
                        custom_properties,
                        style.writing_mode,
                        style.rtl,
                    ) {
                        if property.starts_with("--") {
                            custom_overrides
                                .get_or_insert_with(BTreeMap::new)
                                .insert(property, value);
                            continue;
                        }
                        if find_var_function(&value).is_some() {
                            animated_var_decls.push((property.clone(), value.clone()));
                        }
                        let Some(value) = resolve_custom_value(&value, custom_properties) else {
                            continue;
                        };
                        apply_declaration(&mut style, &property, &value);
                    }
                }
            } else if animation.duration > 0 {
                *shareable = false;
                let started = own
                    .and_then(|node| state.animation_starts.get(&node).copied())
                    .unwrap_or(0);
                let now = state.clock.saturating_sub(started);
                let keyframes = self
                    .keyframes
                    .iter()
                    .find(|frames| frames.name == animation.name);
                // a finished animation holds its values whatever the time, so the style stops
                // reading the clock and a layout of it can stand from one frame to the next
                if let Some(delay) = animation.next_change(now) {
                    note_motion(
                        own,
                        keyframes
                            .into_iter()
                            .flat_map(|frames| &frames.stops)
                            .flat_map(|stop| &stop.declarations)
                            .map(|declaration| declaration.property.as_str()),
                    );
                    note_animation_wake(delay);
                }
                for (property, value) in self.animated_values_for(
                    document,
                    &animation,
                    now,
                    &base_values,
                    custom_properties,
                    style.writing_mode,
                    style.rtl,
                ) {
                    if property.starts_with("--") {
                        custom_overrides
                            .get_or_insert_with(BTreeMap::new)
                            .insert(property, value);
                        continue;
                    }
                    if find_var_function(&value).is_some() {
                        animated_var_decls.push((property.clone(), value.clone()));
                    }
                    let Some(value) = resolve_custom_value(&value, custom_properties) else {
                        continue;
                    };
                    apply_declaration(&mut style, &property, &value);
                }
            }
        }
        // script animations come above css ones, the latest made on top
        if let Some(animations) = own.and_then(|node| state.script_animations.get(&node)) {
            for animation in animations {
                let (values, wake) = animation.sample_with(state.clock, |p| {
                    self.registered_property(document, p).map(|reg| &reg.syntax)
                });
                if let Some(wake) = wake {
                    note_motion(own, values.iter().map(|(property, _)| property.as_str()));
                    note_animation_wake(wake);
                }
                for (property, value) in values {
                    if property.starts_with("--") {
                        custom_overrides
                            .get_or_insert_with(BTreeMap::new)
                            .insert(property, value);
                        continue;
                    }
                    if find_var_function(&value).is_some() {
                        animated_var_decls.push((property.clone(), value.clone()));
                    }
                    if let Some(value) = resolve_custom_value(&value, custom_properties) {
                        apply_declaration(&mut style, &property, &value);
                    }
                }
            }
        }
        if let Some(overrides) = custom_overrides {
            *shareable = false;
            report_moment();
            self.reapply_var_declarations_with_overrides(
                &mut style,
                cascaded,
                custom_properties,
                &overrides,
                &animated_var_decls,
            );
        }
        // an image with no declared size takes its natural size; with one side
        // declared, the other follows the natural ratio
        if let Some(&(width, height)) = own.and_then(|node| state.image_sizes.get(&node))
            && matches!(name, "img" | "canvas" | "video")
        {
            if width > 0 && height > 0 {
                style
                    .aspect_ratio
                    .get_or_insert(width as f32 / height as f32);
            }
            if style.width == Length::Auto && style.height == Length::Auto {
                style.width = Length::px(width as f32);
                style.height = Length::px(height as f32);
            }
        }
        // an outer svg takes its natural ratio from the viewBox, and without one an auto side
        // takes the default 300 by 150
        if let Some(element) = own.and_then(|node| document.element(node))
            && name == "svg"
            && element.namespace == Namespace::Svg
        {
            let ratio = crate::svg::view_box(element)
                .map(|view| view.2 / view.3)
                .filter(|ratio| ratio.is_finite() && *ratio > 0.0);
            if let Some(ratio) = ratio {
                style.aspect_ratio.get_or_insert(ratio);
            } else {
                if style.width == Length::Auto {
                    style.width = Length::px(300.0);
                }
                if style.height == Length::Auto {
                    style.height = Length::px(150.0);
                }
            }
        }
        // a line height with units is computed here, so descendants inherit the pixels
        if style.line_height_absolute {
            let font_size = style
                .font_size
                .resolve(parent_font_size, parent_font_size)
                .unwrap_or(parent_font_size);
            let height = style
                .line_height
                .resolve(font_size, font_size)
                .unwrap_or_else(|| crate::layout::normal_line_height(style.font_family, font_size));
            style.line_height = Length::px(height);
        }
        if let Some(palette) = state.forced_colors.filter(|_| !style.keep_colors) {
            // a colour the author gave as a system colour stands, any other is forced
            let stands = |properties: &[&str]| {
                cascaded.iter().any(|(property, (_, _, value))| {
                    properties.iter().any(|prefix| property.starts_with(prefix))
                        && resolve_custom_value(value, custom_properties)
                            .is_some_and(|value| crate::colors::names_system_color(&value))
                })
            };
            let element = own.and_then(|node| document.element(node));
            let attribute = |name: &str| element.and_then(|element| element.attr(name));
            let kind = attribute("type").unwrap_or("").to_ascii_lowercase();
            let (text, back) = match element.map_or("", |element| element.name.as_str()) {
                _ if own.is_some_and(|node| state.disabled.contains(&node)) => {
                    (palette.gray_text, palette.canvas)
                }
                "a" | "area" if attribute("href").is_some() => (palette.link_text, palette.canvas),
                "button" | "select" => (palette.button_text, palette.button_face),
                "input" if matches!(kind.as_str(), "button" | "submit" | "reset") => {
                    (palette.button_text, palette.button_face)
                }
                "input" | "textarea" => (palette.field_text, palette.field),
                // anything else takes its text colour from where it sits
                _ if own.is_none() || element.is_none() => (parent_color, palette.canvas),
                _ => (palette.canvas_text, palette.canvas),
            };
            let inherits = !matches!(
                element.map_or("", |element| element.name.as_str()),
                "a" | "area" | "button" | "select" | "input" | "textarea"
            ) && !own.is_some_and(|node| state.disabled.contains(&node))
                && document.parent_element(node).is_some();
            if !stands(&["color"]) {
                // a forced colour inherits like any other, so a link's text stays a link's
                style.color = if inherits { parent_color } else { text };
            }
            if !stands(&["background"]) && style.background.alpha > 0 {
                style.background = Color {
                    alpha: style.background.alpha,
                    ..back
                };
            }
            if !stands(&["border"]) {
                for side in &mut style.border {
                    side.color = None;
                }
            }
            if !stands(&["outline"]) {
                style.outline.side.color = None;
            }
            if !stands(&["text-decoration"]) {
                style.text_decoration.color = None;
            }
            style.text_decoration.shadows = TextShadowList::default();
            style.shadows = None;
            style.accent_color = None;
            style.scrollbar_color = None;
            // images stay, gradients and other generated backgrounds go
            let pictured = cascaded.iter().any(|(property, (_, _, value))| {
                property.starts_with("background") && value.contains("url(")
            });
            if !pictured {
                style.backgrounds = None;
            }
        }
        style
    }

    // the parent's own cascade, for a property that does not inherit by default; its
    // inherited values are approximated by the child's, which only its own non-inherited
    // properties are read from anyway
    fn parent_style(&self, context: &StyleContext<'_>) -> Option<Style> {
        let node = match context.pseudo {
            Some(_) => context.node,
            None => context
                .document
                .parent(context.node)
                .filter(|&parent| context.document.element(parent).is_some())?,
        };
        Some(self.style_for(StyleContext {
            node,
            pseudo: None,
            ..context.clone()
        }))
    }

    pub(crate) fn has_transitions(&self) -> bool {
        self.has_transitions
    }

    // an element's style with the inherited values of its ancestors, as layout computes it,
    // and its font size in pixels
    pub(crate) fn computed_style(
        &self,
        document: &Document,
        node: NodeId,
        state: &StyleState,
    ) -> Option<(Style, f32)> {
        document.element(node)?;
        let mut chain = std::iter::once(node)
            .chain(document.ancestors(node))
            .filter(|&current| document.element(current).is_some())
            .collect::<Vec<_>>();
        chain.reverse();
        let mut font_size = 16.0;
        let mut color = Color::BLACK;
        let mut weight = FontWeight::NORMAL;
        let mut text = SharedText::default();
        let mut computed = None;
        for current in chain {
            let style = self.style_for(StyleContext {
                document,
                node: current,
                pseudo: None,
                parent_font_size: font_size,
                parent_color: color,
                parent_weight: weight,
                parent_text: text.clone(),
                state,
            });
            font_size = style
                .font_size
                .resolve(font_size, font_size)
                .unwrap_or(font_size)
                .max(0.0);
            color = style.color;
            weight = style.font_weight;
            text = text.child(&style);
            computed = Some((style, font_size));
        }
        computed
    }

    // a child's style under a parent style already computed, and its font size in pixels
    pub(crate) fn child_style(
        &self,
        document: &Document,
        node: NodeId,
        parent: &Style,
        parent_font_size: f32,
        state: &StyleState,
    ) -> (Style, f32) {
        let parent_text = SharedText::of(&inherited_text(parent));
        let (style, font_size) = self.child_style_rc(
            document,
            node,
            parent,
            &parent_text,
            parent_font_size,
            state,
        );
        (*style, font_size)
    }

    pub(crate) fn child_style_rc(
        &self,
        document: &Document,
        node: NodeId,
        parent: &Style,
        parent_text: &SharedText,
        parent_font_size: f32,
        state: &StyleState,
    ) -> (Rc<Style>, f32) {
        let style = self.style_for_rc(StyleContext {
            document,
            node,
            pseudo: None,
            parent_font_size,
            parent_color: parent.color,
            parent_weight: parent.font_weight,
            parent_text: parent_text.clone(),
            state,
        });
        let font_size = style
            .font_size
            .resolve(parent_font_size, parent_font_size)
            .unwrap_or(parent_font_size)
            .max(0.0);
        (style, font_size)
    }

    // declared values after custom property substitution, from one cascade
    // the kept cascade of an element, which stays the same object while nothing a selector
    // reads of it has changed, so a caller can tell an unchanged element by it
    pub(crate) fn cascade_identity(&self, context: StyleContext<'_>) -> CascadeIdentity {
        let cascade = self.cascaded_values(
            context.document,
            context.node,
            context.pseudo,
            context.state,
        );
        let (mode, rtl) =
            self.resolve_writing_context(context.document, context.node, context.state, &cascade);
        let has_logical = (self.has_logical_properties
            || context
                .document
                .element(context.node)
                .is_some_and(|element| element.attr("style").is_some()))
            && cascade.keys().any(|property| {
                let p = property.as_str();
                logical_corner_index(p, mode, rtl).is_some()
                    || map_logical_single(p, mode, rtl).is_some()
                    || map_logical_pair(p, mode, rtl).is_some()
            });
        let default_disp = context
            .document
            .element(context.node)
            .map_or(Display::Inline, |el| default_display(&el.name));
        CascadeIdentity(cascade, mode, rtl, has_logical, default_disp)
    }

    #[inline]
    pub(crate) fn has_starting_style(&self) -> bool {
        self.has_starting_style
    }

    pub(crate) fn has_starting_transition(&self, document: &Document, node: NodeId) -> bool {
        if !self.has_starting_style {
            return false;
        }
        let store = self.starting_transitions.borrow();
        store.document == document.identity()
            && store.active.get(&node).is_some_and(|map| !map.is_empty())
    }

    // collects nodes whose discrete overlay transition keeps them in the top layer while exiting
    pub(crate) fn active_overlay_transitions(state: &StyleState) -> Vec<NodeId> {
        if state.transitions.is_empty() || state.reduced_motion {
            return Vec::new();
        }
        let mut extra = Vec::new();
        for (&(node, property), active) in &state.transitions {
            if property != AnimatableProperty::Overlay || state.top_layer.contains(&node) {
                continue;
            }
            let elapsed = state.clock.saturating_sub(active.started);
            let value = if elapsed < active.delay {
                active.from.as_str()
            } else if active.duration == 0 {
                continue;
            } else {
                let progress = ((elapsed - active.delay) as f32 / active.duration as f32).min(1.0);
                if progress >= 1.0 {
                    continue;
                }
                if active.from.eq_ignore_ascii_case("auto")
                    || active.to.eq_ignore_ascii_case("auto")
                {
                    "auto"
                } else {
                    "none"
                }
            };
            if value.eq_ignore_ascii_case("auto") {
                extra.push(node);
            }
        }
        extra
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn apply_starting_transitions(
        &self,
        document: &Document,
        node: NodeId,
        state: &StyleState,
        style: &mut Style,
        custom_overrides: &mut Option<BTreeMap<String, String>>,
        shareable: &mut bool,
    ) {
        let entries: Vec<(AnimatableProperty, TransitionState)> = {
            let store = self.starting_transitions.borrow();
            if store.document != document.identity() {
                return;
            }
            let Some(map) = store.active.get(&node) else {
                return;
            };
            map.iter().map(|(&p, t)| (p, t.clone())).collect()
        };
        if entries.is_empty() {
            return;
        }
        *shareable = false;
        for (property, active) in entries {
            // an explicit later transition on the same property supersedes the starting transition
            if let Some(explicit) = state.transitions.get(&(node, property))
                && explicit.started >= active.started
            {
                continue;
            }
            let elapsed = state.clock.saturating_sub(active.started);
            if elapsed < active.delay {
                note_motion(Some(node), std::iter::once(property.name()));
                note_animation_wake(active.delay - elapsed);
                if property.is_custom() {
                    custom_overrides
                        .get_or_insert_with(BTreeMap::new)
                        .insert(property.name().to_string(), active.from.clone());
                } else {
                    apply_declaration(style, property.name(), &active.from);
                }
                continue;
            }
            let progress = if active.duration == 0 {
                1.0
            } else {
                ((elapsed - active.delay) as f32 / active.duration as f32).min(1.0)
            };
            if progress >= 1.0 {
                continue;
            }
            note_motion(Some(node), std::iter::once(property.name()));
            note_animation_wake(0);
            if property.is_custom() {
                let syntax = self
                    .registered_property(document, property.name())
                    .map(|reg| &reg.syntax);
                let value = crate::interpolate::interpolate_custom_property(
                    syntax,
                    &active.from,
                    &active.to,
                    active.timing.apply(progress),
                );
                custom_overrides
                    .get_or_insert_with(BTreeMap::new)
                    .insert(property.name().to_string(), value);
            } else if let Some(value) = crate::interpolate::interpolate_value(
                property.name(),
                &active.from,
                &active.to,
                active.timing.apply(progress),
            ) {
                apply_declaration(style, property.name(), &value);
            }
        }
    }

    // builds the before-change starting-style cascade by overlaying matching @starting-style
    // rules onto the normal cascade in normal layer/specificity/source order
    #[cfg_attr(debug_assertions, inline(never))]
    fn starting_cascade_for(
        &self,
        document: &Document,
        node: NodeId,
        state: &StyleState,
    ) -> Option<Rc<Cascade>> {
        let starting_index = self.starting_index.as_ref()?;
        let element = document.element(node)?;
        let is_root = is_root_element(document, node, state);
        if !starting_index.has_candidates(element, None, is_root) {
            return None;
        }
        let elem_bloom = element.class_bloom();
        let ancestors = ancestor_bloom(document, node);
        let active_flags = active_state_flags(state);
        let mut matched: Vec<MatchedRuleKey> = Vec::new();
        if let Some(buckets) = starting_index.buckets(None) {
            buckets.for_each_candidate(element, is_root, |entry| {
                if !entry.passes_prefilter(elem_bloom, ancestors, active_flags) {
                    return;
                }
                let rule = &self.rules[entry.rule as usize];
                if !rule.applies(document, node, state) {
                    return;
                }
                let selector = &rule.selectors[entry.selector_index()];
                let proximity = if rule.scopes == 0 {
                    if !selector.matches_checked_element(element, document, node, None, state) {
                        return;
                    }
                    0
                } else {
                    let Some(hops) = match_scoped_rule(
                        &self.scope_chains[rule.scopes as usize - 1],
                        selector,
                        document,
                        node,
                        None,
                        state,
                    ) else {
                        return;
                    };
                    scope_proximity_bits(hops)
                };
                matched.push(MatchedRuleKey {
                    author: true,
                    rule: entry.rule,
                    specificity: selector.specificity(),
                    proximity,
                });
            });
        }
        if matched.is_empty() {
            return None;
        }
        let normal = self.cascaded_values(document, node, None, state);
        let mut merged: Cascade = (*normal).clone();
        for key in matched {
            let rule = &self.rules[key.rule as usize];
            for (position, decl) in rule.declarations.iter().enumerate() {
                let rank = key.specificity.ranked(decl.important, rule.layer);
                let order = key.proximity | (rule.order << 16) | position;
                let replace =
                    merged
                        .get(&decl.property)
                        .is_none_or(|(prev_rank, prev_order, _)| {
                            (rank, order) >= (*prev_rank, *prev_order)
                        });
                if replace {
                    merged.insert(decl.property.clone(), (rank, order, decl.value.clone()));
                }
            }
        }
        Some(Rc::new(merged))
    }

    // advances @starting-style entry transitions once per (document, version, clock) pass so
    // layout caching and recheck stay deterministic within a pass
    #[cfg_attr(debug_assertions, inline(never))]
    pub(crate) fn sync_starting_styles(&self, document: &Document, state: &StyleState) {
        if !self.has_starting_style || state.reduced_motion {
            return;
        }
        let sync_state = StyleState {
            custom_properties: Shared::default(),
            root: None,
            ..state.clone()
        };
        let sync_head = (
            document.identity(),
            document.version(),
            document.selector_version(),
        );
        {
            let store = self.starting_transitions.borrow();
            if store.document == document.identity()
                && store.last_sync.as_ref().is_some_and(|(d, v, sv, s)| {
                    (*d, *v, *sv) == sync_head && s.eq_ignoring_scroll(&sync_state)
                })
            {
                return;
            }
        }
        let clock = state.clock;
        let doc_id = document.identity();
        let mut store = self.starting_transitions.borrow_mut();
        if store.document != doc_id {
            store.document = doc_id;
            store.rendered.clear();
            store.active.clear();
        }
        store.last_sync = Some((sync_head.0, sync_head.1, sync_head.2, Box::new(sync_state)));
        // drop finished transitions and disconnected nodes
        store.active.retain(|&node, map| {
            if !document.is_connected(node) {
                return false;
            }
            map.retain(|_, active| active.started <= clock && clock < active.finishes);
            !map.is_empty()
        });
        store
            .rendered
            .retain(|&node, _| document.is_connected(node));
        let Some(starting_index) = self.starting_index.as_ref() else {
            return;
        };
        let default_text = SharedText::default();
        let elements: Vec<NodeId> = document
            .connected_elements()
            .filter_map(|(node, el)| {
                let is_root = is_root_element(document, node, state);
                starting_index
                    .has_candidates(el, None, is_root)
                    .then_some(node)
            })
            .collect();
        drop(store);
        type StartingUpdate = (NodeId, bool, Vec<(AnimatableProperty, TransitionState)>);
        let mut updates: Vec<StartingUpdate> = Vec::new();
        for node in elements {
            let Some(el) = document.element(node) else {
                continue;
            };
            let hidden = el
                .attr("hidden")
                .is_some_and(|h| !h.eq_ignore_ascii_case("until-found"));
            let context = StyleContext {
                document,
                node,
                pseudo: None,
                parent_font_size: 16.0,
                parent_color: Color::BLACK,
                parent_weight: FontWeight::NORMAL,
                parent_text: default_text.clone(),
                state,
            };
            let identity = self.cascade_identity(context);
            let custom_props = inherited_custom_properties(state, document, node);
            let disp_val = identity
                .value("display", custom_props)
                .map(|v| v.to_ascii_lowercase());
            let mut now_rendered = !hidden && disp_val.as_deref() != Some("none");
            // an active discrete display exit transition keeps the box rendered until it finishes
            if !now_rendered
                && let Some(active_disp) =
                    state.transitions.get(&(node, AnimatableProperty::Display))
                && clock < active_disp.finishes
                && !active_disp.from.eq_ignore_ascii_case("none")
            {
                now_rendered = true;
            }
            // an element inside a display: none ancestor generates no box either
            if now_rendered {
                for ancestor in document.ancestors(node) {
                    let Some(anc_el) = document.element(ancestor) else {
                        continue;
                    };
                    let anc_hidden = anc_el
                        .attr("hidden")
                        .is_some_and(|h| !h.eq_ignore_ascii_case("until-found"));
                    let anc_ctx = StyleContext {
                        document,
                        node: ancestor,
                        pseudo: None,
                        parent_font_size: 16.0,
                        parent_color: Color::BLACK,
                        parent_weight: FontWeight::NORMAL,
                        parent_text: default_text.clone(),
                        state,
                    };
                    let anc_id = self.cascade_identity(anc_ctx);
                    let anc_props = inherited_custom_properties(state, document, ancestor);
                    let anc_disp = anc_id
                        .value("display", anc_props)
                        .map(|v| v.to_ascii_lowercase());
                    let mut anc_rendered = !anc_hidden && anc_disp.as_deref() != Some("none");
                    if !anc_rendered
                        && let Some(active_disp) = state
                            .transitions
                            .get(&(ancestor, AnimatableProperty::Display))
                        && clock < active_disp.finishes
                        && !active_disp.from.eq_ignore_ascii_case("none")
                    {
                        anc_rendered = true;
                    }
                    if !anc_rendered {
                        now_rendered = false;
                        break;
                    }
                }
            }
            let was_rendered = self
                .starting_transitions
                .borrow()
                .rendered
                .get(&node)
                .copied()
                .unwrap_or(false);
            if !now_rendered {
                updates.push((node, false, Vec::new()));
                continue;
            }
            if was_rendered {
                updates.push((node, true, Vec::new()));
                continue;
            }
            let transitions = identity.transitions(custom_props);
            if transitions.iter().all(Option::is_none) {
                updates.push((node, true, Vec::new()));
                continue;
            }
            let Some(starting_cascade) = self.starting_cascade_for(document, node, state) else {
                updates.push((node, true, Vec::new()));
                continue;
            };
            let starting_identity = CascadeIdentity(
                starting_cascade,
                identity.1,
                identity.2,
                identity.3,
                identity.4,
            );
            let mut started = Vec::new();
            for transition in transitions.into_iter().flatten() {
                if transition.duration == 0 {
                    continue;
                }
                for property in transition.property.expand() {
                    let Some(to_val) = identity.value(property.name(), custom_props) else {
                        continue;
                    };
                    let Some(from_val) = starting_identity.value(property.name(), custom_props)
                    else {
                        continue;
                    };
                    if from_val.as_ref() == to_val.as_ref() {
                        continue;
                    }
                    started.push((
                        property,
                        TransitionState {
                            from: from_val.into_owned(),
                            to: to_val.into_owned(),
                            started: clock,
                            finishes: clock
                                .saturating_add(transition.delay)
                                .saturating_add(transition.duration),
                            delay: transition.delay,
                            duration: transition.duration,
                            timing: transition.timing,
                        },
                    ));
                }
            }
            updates.push((node, true, started));
        }
        let mut store = self.starting_transitions.borrow_mut();
        for (node, rendered, started) in updates {
            store.rendered.insert(node, rendered);
            if !rendered {
                store.active.remove(&node);
            } else if !started.is_empty() {
                let entry = store.active.entry(node).or_default();
                for (prop, state) in started {
                    entry.insert(prop, state);
                }
            }
        }
    }

    fn resolve_writing_context(
        &self,
        document: &Document,
        node: NodeId,
        state: &StyleState,
        self_cascade: &Cascade,
    ) -> (WritingMode, bool) {
        type ContextStamp = (u64, u64, u64, u8, Option<NodeId>, u32, u32, ColorScheme);
        struct WritingContextCache {
            stamp: ContextStamp,
            entries: HashMap<NodeId, (WritingMode, bool)>,
        }
        thread_local! {
            static WRITING_CONTEXTS: RefCell<WritingContextCache> = RefCell::new(WritingContextCache {
                stamp: (0, 0, 0, 0, None, 0, 0, ColorScheme::Light),
                entries: HashMap::default(),
            });
        }
        fn apply_cascade(
            cascade: &Cascade,
            document: &Document,
            node: NodeId,
            state: &StyleState,
            mode: &mut Option<WritingMode>,
            rtl: &mut Option<bool>,
        ) {
            let wm_raw = mode
                .is_none()
                .then(|| cascade.get("writing-mode").map(|(_, _, raw)| raw.as_str()))
                .flatten();
            let dir_raw = rtl
                .is_none()
                .then(|| cascade.get("direction").map(|(_, _, raw)| raw.as_str()))
                .flatten();
            if wm_raw.is_none() && dir_raw.is_none() {
                return;
            }
            let props = inherited_custom_properties(state, document, node);
            let resolve_val = |raw: &str| -> Option<String> {
                match props {
                    Some(map) => resolve_custom_value(raw, map).map(Cow::into_owned),
                    None => {
                        let empty = BTreeMap::new();
                        resolve_custom_value(raw, &empty).map(Cow::into_owned)
                    }
                }
            };
            if let Some(raw) = wm_raw
                && let Some(val) = resolve_val(raw)
            {
                if css_wide_keyword(&val).is_some_and(|keyword| keyword == "initial") {
                    *mode = Some(WritingMode::HorizontalTb);
                } else if let Some(parsed) = WritingMode::parse(&val) {
                    *mode = Some(parsed);
                }
            }
            if let Some(raw) = dir_raw
                && let Some(val) = resolve_val(raw)
            {
                match val.trim().to_ascii_lowercase().as_str() {
                    "rtl" => *rtl = Some(true),
                    "ltr" | "initial" => *rtl = Some(false),
                    _ => {}
                }
            }
        }
        let use_cache = state.container_sizes.is_empty();
        let stamp = (
            document.identity(),
            document.change_stamp(),
            self.identity,
            active_state_flags(state),
            state.hovered,
            state.viewport_width.to_bits(),
            state.viewport_height.to_bits(),
            state.color_scheme,
        );
        if use_cache {
            let hit = WRITING_CONTEXTS.with(|cache| {
                let mut cache = cache.borrow_mut();
                if cache.stamp != stamp {
                    cache.stamp = stamp;
                    cache.entries.clear();
                    return None;
                }
                cache.entries.get(&node).copied()
            });
            if let Some(cached) = hit {
                return cached;
            }
        }
        let mut mode: Option<WritingMode> = None;
        let mut rtl: Option<bool> = None;
        apply_cascade(self_cascade, document, node, state, &mut mode, &mut rtl);
        let result = if let (Some(mode), Some(rtl)) = (mode, rtl) {
            (mode, rtl)
        } else {
            let mut current = document.parent_element(node);
            let writing_buckets = self.writing_mode_index.buckets(None);
            let active_flags = if writing_buckets.is_some() {
                stamp.3
            } else {
                0
            };
            let has_shadow = document.has_shadow_roots();
            while let Some(ancestor) = current {
                if mode.is_some() && rtl.is_some() {
                    break;
                }
                if use_cache {
                    let anc_hit = WRITING_CONTEXTS
                        .with(|cache| cache.borrow().entries.get(&ancestor).copied());
                    if let Some((anc_mode, anc_rtl)) = anc_hit {
                        mode.get_or_insert(anc_mode);
                        rtl.get_or_insert(anc_rtl);
                        break;
                    }
                }
                if has_shadow {
                    let anc_cascade = self.cascaded_values(document, ancestor, None, state);
                    apply_cascade(&anc_cascade, document, ancestor, state, &mut mode, &mut rtl);
                    current = document.parent_element(ancestor);
                    continue;
                }
                let Some(element) = document.element(ancestor) else {
                    current = document.parent_element(ancestor);
                    continue;
                };
                let has_inline_wm = element.attr("style").is_some_and(|inline| {
                    let bytes = inline.as_bytes();
                    bytes.windows(9).any(|w| {
                        w.eq_ignore_ascii_case(b"direction") || w.eq_ignore_ascii_case(b"writing-m")
                    })
                });
                let mut matched_rule = false;
                if !has_inline_wm && let Some(buckets) = writing_buckets {
                    let is_root = is_root_element(document, ancestor, state);
                    let elem_bloom = element.class_bloom();
                    let ancestors = ancestor_bloom(document, ancestor);
                    buckets.for_each_candidate(element, is_root, |entry| {
                        if matched_rule
                            || !entry.passes_prefilter(elem_bloom, ancestors, active_flags)
                        {
                            return;
                        }
                        if let Some(rule) = self.rules.get(entry.rule as usize)
                            && rule.applies(document, ancestor, state)
                        {
                            let selector = &rule.selectors[entry.selector_index()];
                            let hit = if rule.scopes == 0 {
                                selector.matches_checked(document, ancestor, None, state)
                            } else {
                                match_scoped_rule(
                                    &self.scope_chains[rule.scopes as usize - 1],
                                    selector,
                                    document,
                                    ancestor,
                                    None,
                                    state,
                                )
                                .is_some()
                            };
                            if hit {
                                matched_rule = true;
                            }
                        }
                    });
                }
                if has_inline_wm || matched_rule {
                    let anc_cascade = self.cascaded_values(document, ancestor, None, state);
                    apply_cascade(&anc_cascade, document, ancestor, state, &mut mode, &mut rtl);
                } else if rtl.is_none()
                    && let Some(dir) = element.attr("dir")
                {
                    if dir.eq_ignore_ascii_case("rtl") {
                        rtl = Some(true);
                    } else if dir.eq_ignore_ascii_case("ltr") {
                        rtl = Some(false);
                    }
                }
                current = document.parent_element(ancestor);
            }
            (
                mode.unwrap_or(WritingMode::HorizontalTb),
                rtl.unwrap_or(false),
            )
        };
        if use_cache {
            WRITING_CONTEXTS.with(|cache| {
                cache.borrow_mut().entries.insert(node, result);
            });
        }
        result
    }
    pub(crate) fn declared_values(&self, context: StyleContext<'_>) -> BTreeMap<String, String> {
        let values = self.cascaded_values(
            context.document,
            context.node,
            context.pseudo,
            context.state,
        );
        let empty = BTreeMap::new();
        let custom_properties =
            inherited_custom_properties(context.state, context.document, context.node)
                .unwrap_or(&empty);
        values
            .iter()
            .filter_map(|(property, (_, _, raw))| {
                Some((
                    property.clone(),
                    resolve_custom_value(raw, custom_properties)?.into_owned(),
                ))
            })
            .collect()
    }

    // the rules that match an element in the document, the user agent's first and then in
    // cascade order, for devtools; a shadow tree's own sheets are left out
    pub(crate) fn matched_rules(
        &self,
        document: &Document,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        state: &StyleState,
    ) -> Vec<MatchedRule> {
        let Some(element) = document.element(node) else {
            return Vec::new();
        };
        let mut matched = Vec::new();
        let is_root = is_root_element(document, node, state);
        with_user_agent_sheet(|ua| {
            for (user_agent, sheet) in [(true, ua), (false, self)] {
                for position in sheet.index.rule_candidates(element, pseudo, is_root) {
                    let Some(rule) = sheet.rules.get(position) else {
                        continue;
                    };
                    if !rule.applies(document, node, state) {
                        continue;
                    }
                    let mut matching = Vec::new();
                    let mut best: Option<(Specificity, usize)> = None;
                    for (index, selector) in rule.selectors.iter().enumerate() {
                        let proximity = if rule.scopes == 0 {
                            if !selector.matches_checked(document, node, pseudo, state) {
                                continue;
                            }
                            0
                        } else {
                            let Some(hops) = match_scoped_rule(
                                &sheet.scope_chains[rule.scopes as usize - 1],
                                selector,
                                document,
                                node,
                                pseudo,
                                state,
                            ) else {
                                continue;
                            };
                            scope_proximity_bits(hops)
                        };
                        matching.push(index);
                        let candidate = (selector.specificity(), proximity);
                        if best.is_none_or(|current| candidate > current) {
                            best = Some(candidate);
                        }
                    }
                    let Some((specificity, proximity)) = best else {
                        continue;
                    };
                    let rank = (
                        user_agent,
                        specificity.ranked(false, rule.layer),
                        proximity | rule.order,
                    );
                    matched.push((
                        rank,
                        MatchedRule {
                            user_agent,
                            header: rule.header.clone(),
                            block: rule.block.clone(),
                            matching,
                        },
                    ));
                }
            }
        });
        matched.sort_by_key(|((user_agent, specificity, order), _)| {
            (!*user_agent, *specificity, *order)
        });
        matched.dedup_by_key(|(rank, _)| *rank);
        matched.into_iter().map(|(_, rule)| rule).collect()
    }

    // the winning declaration of each property among the rules that match, borrowed from
    // this sheet
    fn borrowed_declarations<'a>(
        &'a self,
        element: &Element,
        document: &Document,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        state: &StyleState,
        host_only: bool,
    ) -> HashMap<Cow<'a, str>, (Specificity, usize, Cow<'a, str>)> {
        let mut values = HashMap::default();
        self.collect_declarations(
            CascadeTarget {
                element,
                document,
                node,
                pseudo,
                state,
                host_only,
            },
            &mut values,
        );
        values
    }

    fn collect_matched_rules(
        &self,
        target: CascadeTarget<'_>,
        ancestors: u128,
        author: bool,
        matched: &mut Vec<MatchedRuleKey>,
    ) {
        let CascadeTarget {
            element,
            document,
            node,
            pseudo,
            state,
            host_only,
        } = target;
        let is_root = is_root_element(document, node, state);
        let Some(buckets) = self.index.buckets(pseudo) else {
            return;
        };
        let elem_bloom = element.class_bloom();
        let active_flags = active_state_flags(state);
        buckets.for_each_candidate(element, is_root, |entry| {
            if !entry.passes_prefilter(elem_bloom, ancestors, active_flags) {
                return;
            }
            let Some(rule) = self.rules.get(entry.rule as usize) else {
                return;
            };
            let selector = &rule.selectors[entry.selector_index()];
            if host_only && !selector.names_host() {
                return;
            }
            if !rule.applies(document, node, state) {
                return;
            }
            let proximity = if rule.scopes == 0 {
                if !selector.matches_checked_element(element, document, node, pseudo, state) {
                    return;
                }
                0
            } else {
                let Some(hops) = match_scoped_rule(
                    &self.scope_chains[rule.scopes as usize - 1],
                    selector,
                    document,
                    node,
                    pseudo,
                    state,
                ) else {
                    return;
                };
                scope_proximity_bits(hops)
            };
            matched.push(MatchedRuleKey {
                author,
                rule: entry.rule,
                specificity: selector.specificity(),
                proximity,
            });
        });
    }

    // adds the declarations of matching rules, keeping whichever wins the cascade
    fn collect_declarations<'a>(
        &'a self,
        target: CascadeTarget<'_>,
        values: &mut HashMap<Cow<'a, str>, (Specificity, usize, Cow<'a, str>)>,
    ) {
        let ancestors = ancestor_bloom(target.document, target.node);
        self.collect_declarations_with_bloom(target, ancestors, values);
    }

    fn collect_declarations_with_bloom<'a>(
        &'a self,
        target: CascadeTarget<'_>,
        ancestors: u128,
        values: &mut HashMap<Cow<'a, str>, (Specificity, usize, Cow<'a, str>)>,
    ) {
        let CascadeTarget {
            element,
            document,
            node,
            pseudo,
            state,
            host_only,
        } = target;
        let is_root = is_root_element(document, node, state);
        let Some(buckets) = self.index.buckets(pseudo) else {
            return;
        };
        let elem_bloom = element.class_bloom();
        let active_flags = active_state_flags(state);
        buckets.for_each_candidate(element, is_root, |entry| {
            if !entry.passes_prefilter(elem_bloom, ancestors, active_flags) {
                return;
            }
            let Some(rule) = self.rules.get(entry.rule as usize) else {
                return;
            };
            let selector = &rule.selectors[entry.selector_index()];
            if host_only && !selector.names_host() {
                return;
            }
            if !rule.applies(document, node, state) {
                return;
            }
            let proximity = if rule.scopes == 0 {
                if !selector.matches_checked_element(element, document, node, pseudo, state) {
                    return;
                }
                0
            } else {
                let Some(hops) = match_scoped_rule(
                    &self.scope_chains[rule.scopes as usize - 1],
                    selector,
                    document,
                    node,
                    pseudo,
                    state,
                ) else {
                    return;
                };
                scope_proximity_bits(hops)
            };
            let specificity = selector.specificity();
            push_rule_declarations(rule, specificity, proximity, values);
        });
    }

    fn matched_declarations(
        &self,
        element: &Element,
        document: &Document,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        state: &StyleState,
        host_only: bool,
    ) -> Vec<(String, (Specificity, usize, String))> {
        self.borrowed_declarations(element, document, node, pseudo, state, host_only)
            .into_iter()
            .map(|(property, (specificity, order, value))| {
                (
                    property.into_owned(),
                    (specificity, order, value.into_owned()),
                )
            })
            .collect()
    }

    // the parsed style elements of a shadow root, parsed once per distinct text
    fn shadow_sheet(&self, document: &Document, root: NodeId) -> Option<Rc<Stylesheet>> {
        let text = document.shadow_style_text(root);
        if text.trim().is_empty() {
            return None;
        }
        let mut sheets = self.shadow_sheets.borrow_mut();
        if let Some(sheet) = sheets.get(&text) {
            return Some(sheet.clone());
        }
        let sheet = Rc::new(Stylesheet::parse_recovering(&text).0);
        sheets.insert(text, sheet.clone());
        Some(sheet)
    }

    // a cheap check before a full cascade: only rules that declare motion, or inline style
    pub(crate) fn may_animate_element(
        &self,
        document: &Document,
        node: NodeId,
        element: &Element,
        state: &StyleState,
    ) -> bool {
        if state.script_animations.contains_key(&node) {
            return true;
        }
        if !document.style_blocked(node)
            && element
                .attr("style")
                .is_some_and(|inline| inline.contains("transition") || inline.contains("animation"))
        {
            return true;
        }
        let is_root = is_root_element(document, node, state);
        let elem_bloom = element.class_bloom();
        let ancestors = ancestor_bloom(document, node);
        let active_flags = active_state_flags(state);
        self.motion_index
            .any_candidate(element, None, is_root, |entry| {
                if !entry.passes_prefilter(elem_bloom, ancestors, active_flags) {
                    return false;
                }
                let rule = &self.rules[entry.rule as usize];
                let selector = &rule.selectors[entry.selector_index()];
                if !rule.applies(document, node, state) {
                    return false;
                }
                if rule.scopes == 0 {
                    selector.matches_checked(document, node, None, state)
                } else {
                    match_scoped_rule(
                        &self.scope_chains[rule.scopes as usize - 1],
                        selector,
                        document,
                        node,
                        None,
                        state,
                    )
                    .is_some()
                }
            })
    }

    // whether this sheet or the user agent's styles the pseudo-element
    pub(crate) fn styles_pseudo(&self, pseudo: PseudoElement) -> bool {
        self.styled_pseudo_elements.contains(&pseudo)
            || with_user_agent_sheet(|ua| ua.styled_pseudo_elements.contains(&pseudo))
    }

    pub(crate) fn font_faces(&self) -> &[FontFaceRule] {
        &self.font_faces
    }

    pub(crate) fn identity(&self) -> u64 {
        self.identity
    }

    // the elements a move of the pointer from over one element to over another can restyle,
    // each standing for its whole subtree, or none where that is not worked out. only the
    // elements on one of the two ancestor chains and not the other change whether they are
    // hovered, and a rule follows that only through a :hover compound one of them fits; what
    // the rule then styles is that element, or lies beside or below it
    pub(crate) fn hover_reach(
        &self,
        document: &Document,
        from: Option<NodeId>,
        to: Option<NodeId>,
    ) -> Option<Vec<NodeId>> {
        let chain = |node: Option<NodeId>| {
            std::iter::successors(node, |&node| document.parent(node)).collect::<Vec<_>>()
        };
        let (left, entered) = (chain(from), chain(to));
        let changed = left
            .iter()
            .filter(|node| !entered.contains(node))
            .chain(entered.iter().filter(|node| !left.contains(node)));
        let mut roots = Vec::new();
        with_user_agent_sheet(|ua| {
            for &node in changed {
                let Some(element) = document.element(node) else {
                    continue;
                };
                for sheet in [self, ua] {
                    for hover in sheet.hovers.as_ref()? {
                        let fits = hover.tag.as_deref().is_none_or(|tag| tag == element.name)
                            && hover
                                .id
                                .as_deref()
                                .is_none_or(|id| element.id_attr() == Some(id))
                            && hover
                                .classes
                                .iter()
                                .all(|class| element.has_class_token_plain(class));
                        let root = match document.parent(node) {
                            Some(parent) if !hover.subject => parent,
                            _ => node,
                        };
                        if fits && !roots.contains(&root) {
                            roots.push(root);
                        }
                    }
                }
            }
            Some(roots)
        })
    }

    pub(crate) fn selector_reach(&self) -> SelectorReach {
        self.reach.max(with_user_agent_sheet(|ua| ua.reach))
    }

    // drops the kept cascades a write since the stamp can reach: the written element, what lies
    // below it and what it inherits into, its siblings where a sibling selector can see the
    // change, and everything where :has() can
    fn drop_reached_cascades(
        &self,
        entries: &mut HashMap<(NodeId, Option<PseudoElement>), KeptCascade>,
        seen_pseudos: &[PseudoElement],
        document: &Document,
        since: u64,
    ) {
        crate::profile::count("kept: cascades dropped where written");
        let written = document.written_since(since);
        if written.is_empty() {
            return;
        }
        let mut extra_roots = crate::hashing::HashSet::default();
        let mut reach = self.selector_reach();
        if reach == SelectorReach::Anywhere {
            let Some(roots) = self.has_reach_since(document, &written, since) else {
                entries.clear();
                return;
            };
            extra_roots.extend(roots);
            reach = self.reach_besides_has();
        }
        match reach {
            SelectorReach::Subtree => {}
            SelectorReach::Anywhere => {
                entries.clear();
                return;
            }
            SelectorReach::Siblings => {
                let Some(changes) = document.selector_changes_since(since) else {
                    entries.clear();
                    return;
                };
                for (node, _) in changes.filter(|(_, changed)| self.reaches_siblings(changed)) {
                    if let Some(parent) = document.parent(node) {
                        extra_roots.extend(document.children(parent).iter().copied());
                    }
                }
            }
        }
        // for localized writes walk only the dirty subtrees instead of scanning every kept entry
        if (written.len() + extra_roots.len()).saturating_mul(16) < entries.len() {
            let mut visited = crate::hashing::HashSet::default();
            for root in written.into_iter().chain(extra_roots) {
                document.walk_subtree(root, |node| {
                    if !visited.insert(node) {
                        return false;
                    }
                    entries.remove(&(node, None));
                    for &pseudo in seen_pseudos {
                        entries.remove(&(node, Some(pseudo)));
                    }
                    true
                });
            }
            return;
        }
        if extra_roots.is_empty() {
            entries.retain(|(node, _), _| document.unwritten_chain_since(*node, since));
        } else {
            entries.retain(|(node, _), _| {
                document.unwritten_chain_since(*node, since)
                    && !extra_roots.contains(node)
                    && !document
                        .ancestors(*node)
                        .any(|above| extra_roots.contains(&above))
            });
        }
    }

    // where written elements reach through :has(), pruning by relative combinator and changed keys
    pub(crate) fn has_reach(
        &self,
        document: &Document,
        written: impl Iterator<Item = NodeId>,
    ) -> Option<Vec<NodeId>> {
        let written: Vec<NodeId> = written.collect();
        self.has_reach_internal(document, &written, None)
    }

    pub(crate) fn has_reach_since(
        &self,
        document: &Document,
        written: &[NodeId],
        since: u64,
    ) -> Option<Vec<NodeId>> {
        self.has_reach_internal(document, written, Some(since))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn has_reach_internal(
        &self,
        document: &Document,
        written: &[NodeId],
        since: Option<u64>,
    ) -> Option<Vec<NodeId>> {
        with_user_agent_sheet(|ua| {
            let sheets = [self, ua];
            let anchors: Vec<&HasAnchor> = sheets
                .iter()
                .map(|sheet| sheet.has_anchors.as_ref())
                .collect::<Option<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect();
            if anchors.is_empty() || written.is_empty() {
                return Some(Vec::new());
            }
            let attr_only = since.is_some_and(|s| document.structural_stamp() <= s);
            let mut changed_by_node: HashMap<NodeId, Vec<String>> = HashMap::default();
            let mut key_filter_valid = false;
            if attr_only
                && let Some(s) = since
                && let Some(changes) = document.selector_changes_since(s)
            {
                key_filter_valid = true;
                for (node, keys) in changes {
                    changed_by_node
                        .entry(node)
                        .or_default()
                        .extend(keys.iter().cloned());
                }
            }
            let mut roots = Vec::new();
            let mut root_set = crate::hashing::HashSet::default();
            let mut push_effect = |candidate: NodeId, effect: HasEffect| {
                let mut add = |id: NodeId| {
                    if root_set.insert(id) {
                        roots.push(id);
                    }
                };
                match effect {
                    HasEffect::SelfSubtree => add(candidate),
                    HasEffect::NextSibling => {
                        add(candidate);
                        if let Some(next) = document.element_sibling(candidate, true) {
                            add(next);
                        }
                    }
                    HasEffect::FollowingSiblings => {
                        add(candidate);
                        let mut cur = document.element_sibling(candidate, true);
                        while let Some(next) = cur {
                            add(next);
                            cur = document.element_sibling(next, true);
                        }
                    }
                    HasEffect::ParentSubtree => {
                        add(document.parent(candidate).unwrap_or(candidate));
                    }
                }
            };
            for &node in written {
                let is_el = document.element(node).is_some();
                let node_keys = if key_filter_valid {
                    changed_by_node.get(&node).map(Vec::as_slice)
                } else {
                    None
                };
                for anchor in &anchors {
                    if key_filter_valid
                        && let Some(keys) = node_keys
                        && !anchor.keys_overlap(keys)
                    {
                        continue;
                    }
                    if key_filter_valid && node_keys.is_none() && is_el {
                        // inline-style or text-only write cannot change selector keys when no structural edit occurred
                        continue;
                    }
                    match anchor.relation {
                        HasRelation::Child => {
                            if !attr_only
                                && let Some(el) = document.element(node)
                                && anchor.matches_element(el)
                            {
                                push_effect(node, anchor.effect);
                            }
                            if let Some(parent) = document.parent_element(node)
                                && let Some(el) = document.element(parent)
                                && anchor.matches_element(el)
                            {
                                push_effect(parent, anchor.effect);
                            }
                        }
                        HasRelation::Descendant => {
                            let start = if attr_only {
                                document.parent(node)
                            } else {
                                Some(node)
                            };
                            let mut cur = start;
                            while let Some(above) = cur {
                                if let Some(el) = document.element(above)
                                    && anchor.matches_element(el)
                                {
                                    push_effect(above, anchor.effect);
                                }
                                cur = document.parent(above);
                            }
                        }
                        HasRelation::NextSibling => {
                            if let Some(prev) = document.element_sibling(node, false)
                                && let Some(el) = document.element(prev)
                                && anchor.matches_element(el)
                            {
                                push_effect(prev, anchor.effect);
                            }
                            if !attr_only {
                                for child in document.element_children(node) {
                                    if let Some(el) = document.element(child)
                                        && anchor.matches_element(el)
                                    {
                                        push_effect(child, anchor.effect);
                                    }
                                }
                            }
                        }
                        HasRelation::SubsequentSibling => {
                            let mut prev = document.element_sibling(node, false);
                            while let Some(sib) = prev {
                                if let Some(el) = document.element(sib)
                                    && anchor.matches_element(el)
                                {
                                    push_effect(sib, anchor.effect);
                                }
                                prev = document.element_sibling(sib, false);
                            }
                            if !attr_only {
                                for child in document.element_children(node) {
                                    if let Some(el) = document.element(child)
                                        && anchor.matches_element(el)
                                    {
                                        push_effect(child, anchor.effect);
                                    }
                                }
                            }
                        }
                        HasRelation::NextSiblingDescendant => {
                            let mut cur = Some(node);
                            while let Some(above) = cur {
                                if let Some(prev) = document.element_sibling(above, false)
                                    && let Some(el) = document.element(prev)
                                    && anchor.matches_element(el)
                                {
                                    push_effect(prev, anchor.effect);
                                }
                                cur = document.parent(above);
                            }
                        }
                        HasRelation::SubsequentSiblingDescendant => {
                            let mut cur = Some(node);
                            while let Some(above) = cur {
                                let mut prev = document.element_sibling(above, false);
                                while let Some(sib) = prev {
                                    if let Some(el) = document.element(sib)
                                        && anchor.matches_element(el)
                                    {
                                        push_effect(sib, anchor.effect);
                                    }
                                    prev = document.element_sibling(sib, false);
                                }
                                cur = document.parent(above);
                            }
                        }
                    }
                }
            }
            Some(roots)
        })
    }

    // what a write reaches besides through :has(), once has_reach has accounted for that
    fn reach_besides_has(&self) -> SelectorReach {
        match self.selector_reach() {
            SelectorReach::Anywhere => SelectorReach::Siblings,
            reach => reach,
        }
    }

    // whether an attribute change the document names so can restyle the element's siblings
    pub(crate) fn reaches_siblings(&self, changed: &[String]) -> bool {
        with_user_agent_sheet(|ua| {
            [self, ua].iter().any(|sheet| {
                let keys = &sheet.sibling_keys;
                keys.contains("*")
                    || changed
                        .iter()
                        .any(|change| change == "*" && !keys.is_empty() || keys.contains(change))
            })
        })
    }

    // whether everything its selectors read moves the document's selector version, with the
    // user agent's sheet beside it
    pub(crate) fn follows_versions(&self) -> bool {
        !self.reads_unversioned && with_user_agent_sheet(|ua| !ua.reads_unversioned)
    }

    fn custom_props_follow_versions(&self) -> bool {
        !self.custom_props_read_unversioned
            && with_user_agent_sheet(|ua| !ua.custom_props_read_unversioned)
    }

    pub(crate) fn has_container_queries(&self) -> bool {
        self.has_container_queries
    }

    pub(crate) fn has_keyframes(&self, name: &str) -> bool {
        self.keyframes.iter().any(|frames| frames.name == name)
    }

    pub(crate) fn has_animations(&self) -> bool {
        self.has_animations
    }

    pub(crate) fn forget_cascades(&self) {
        *self.cascades.borrow_mut() = Cascades::default();
        if self.has_starting_style {
            self.starting_transitions.borrow_mut().last_sync = None;
        }
    }

    // the cascade of an element or one of its generated boxes, kept from one layout to the
    // next while a style memo is live and nothing a selector reads has changed
    fn cascaded_values(
        &self,
        document: &Document,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        state: &StyleState,
    ) -> Rc<Cascade> {
        let memo_live = STYLE_MEMO.with(|memo| memo.borrow().is_some());
        self.cascaded_values_with_memo(document, node, pseudo, state, memo_live)
    }

    fn cascaded_values_with_memo(
        &self,
        document: &Document,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        state: &StyleState,
        memo_live: bool,
    ) -> Rc<Cascade> {
        let cascade = || Rc::new(self.cascade(document, node, pseudo, state));
        // a shadow tree's sheet is its style elements' text, which no version follows
        if !self.follows_versions() {
            crate::profile::count("style: cascade unkept, sheet reads unversioned state");
            return cascade();
        }
        if document.has_shadow_roots() {
            crate::profile::count("style: cascade unkept, shadow roots");
            return cascade();
        }
        if !memo_live {
            crate::profile::count("style: cascade unkept, outside a style pass");
            return cascade();
        }
        let inline = document
            .element(node)
            .and_then(|element| element.attr("style"))
            .filter(|_| pseudo.is_none() && !document.style_blocked(node));
        let key = (node, pseudo);
        {
            let mut cascades = self.cascades.borrow_mut();
            let pass = STYLE_PASS.with(std::cell::Cell::get);
            if cascades.pass != pass {
                let matching = Matching::of(document, state, self);
                let written_only = cascades.matching.as_ref().is_some_and(|kept| {
                    *kept
                        == Matching {
                            selector_version: kept.selector_version,
                            ..matching.clone()
                        }
                });
                if written_only && cascades.matching.as_ref() != Some(&matching) {
                    // writes to the tree restyle what they reach, not the whole document
                    let since = cascades.since;
                    let Cascades {
                        entries,
                        seen_pseudos,
                        ..
                    } = &mut *cascades;
                    self.drop_reached_cascades(entries, seen_pseudos, document, since);
                    cascades.matching = Some(matching);
                } else if cascades.matching.as_ref() != Some(&matching) {
                    crate::profile::count("kept: all cascades dropped");
                    if let Some(kept) = &cascades.matching {
                        kept.count_differences(&matching);
                    }
                    cascades.entries.clear();
                    cascades.seen_pseudos.clear();
                    cascades.matching = Some(matching);
                }
                if cascades.hovered != state.hovered {
                    match self.hover_reach(document, cascades.hovered, state.hovered) {
                        Some(roots) => {
                            let restyled = roots
                                .iter()
                                .flat_map(|&root| document.subtree(root))
                                .collect::<std::collections::HashSet<_>>();
                            cascades
                                .entries
                                .retain(|(node, _), _| !restyled.contains(node));
                        }
                        None => {
                            cascades.entries.clear();
                            cascades.seen_pseudos.clear();
                        }
                    }
                }
                cascades.hovered = state.hovered;
                cascades.pass = pass;
                cascades.since = document.change_stamp();
            }
            if let Some((kept, values)) = cascades.entries.get(&key)
                && kept.as_deref() == inline
            {
                if cfg!(feature = "recheck") {
                    assert_eq!(*values, cascade(), "a kept cascade went stale");
                }
                return values.clone();
            }
        }
        let values = self.cascade_shared(document, node, pseudo, state);
        let mut cascades = self.cascades.borrow_mut();
        if let Some(pseudo) = pseudo
            && !cascades.seen_pseudos.contains(&pseudo)
        {
            cascades.seen_pseudos.push(pseudo);
        }
        cascades
            .entries
            .insert(key, (inline.map(str::to_string), values.clone()));
        values
    }

    fn cascade_shared(
        &self,
        document: &Document,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        state: &StyleState,
    ) -> Rc<Cascade> {
        let _profile = crate::profile::scope("style: cascade");
        // a generated box carries the id, classes and tag of the element that owns it
        let Some(element) = document.element(node) else {
            let mut cascades = self.cascades.borrow_mut();
            return share_borrowed_cascade(&mut cascades.shared, HashMap::default());
        };
        let has_inline =
            pseudo.is_none() && !document.style_blocked(node) && element.attr("style").is_some();
        let has_svg_hints = element.namespace == Namespace::Svg && pseudo.is_none();
        if !document.has_shadow_roots() && !has_inline && !has_svg_hints {
            return with_user_agent_sheet(|ua| {
                let target = CascadeTarget {
                    element,
                    document,
                    node,
                    pseudo,
                    state,
                    host_only: false,
                };
                let ancestors = ancestor_bloom(document, node);
                let mut matched = MATCHED_SCRATCH.with(|buf| {
                    let mut buf = buf.borrow_mut();
                    let mut vec = std::mem::take(&mut *buf);
                    vec.clear();
                    vec
                });
                ua.collect_matched_rules(target, ancestors, false, &mut matched);
                self.collect_matched_rules(target, ancestors, true, &mut matched);
                use std::hash::{Hash, Hasher};
                let mut hasher = crate::hashing::Fast::default();
                matched.as_slice().hash(&mut hasher);
                let hash = hasher.finish();
                let hit = {
                    let mut cascades = self.cascades.borrow_mut();
                    cascades.rule_sets.get_mut(&hash).and_then(|bucket| {
                        bucket.retain(|(_, weak)| weak.strong_count() > 0);
                        bucket
                            .iter()
                            .find(|(keys, _)| keys.as_ref() == matched.as_slice())
                            .and_then(|(_, weak)| weak.upgrade())
                    })
                };
                if let Some(found) = hit {
                    MATCHED_SCRATCH.with(|buf| *buf.borrow_mut() = matched);
                    return found;
                }
                let mut values: BorrowedCascade<'_> = HashMap::default();
                for key in &matched {
                    let rule = if key.author {
                        &self.rules[key.rule as usize]
                    } else {
                        &ua.rules[key.rule as usize]
                    };
                    push_rule_declarations(rule, key.specificity, key.proximity, &mut values);
                }
                let mut cascades = self.cascades.borrow_mut();
                let cascade = share_borrowed_cascade(&mut cascades.shared, values);
                if cascades.rule_sets.len() >= 2048 {
                    cascades.rule_sets.clear();
                }
                cascades
                    .rule_sets
                    .entry(hash)
                    .or_default()
                    .push((matched.as_slice().into(), Rc::downgrade(&cascade)));
                MATCHED_SCRATCH.with(|buf| *buf.borrow_mut() = matched);
                cascade
            });
        }
        with_user_agent_sheet(|ua| {
            let mut values: BorrowedCascade<'_> = HashMap::default();
            self.fill_cascade_borrowed(ua, element, document, node, pseudo, state, &mut values);
            let mut cascades = self.cascades.borrow_mut();
            share_borrowed_cascade(&mut cascades.shared, values)
        })
    }

    fn cascade(
        &self,
        document: &Document,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        state: &StyleState,
    ) -> Cascade {
        let _profile = crate::profile::scope("style: cascade");
        // a generated box carries the id, classes and tag of the element that owns it
        let Some(element) = document.element(node) else {
            return HashMap::default();
        };
        with_user_agent_sheet(|ua| {
            let mut values: BorrowedCascade<'_> = HashMap::default();
            self.fill_cascade_borrowed(ua, element, document, node, pseudo, state, &mut values);
            values
                .into_iter()
                .map(|(property, (rank, order, value))| {
                    (property.into_owned(), (rank, order, value.into_owned()))
                })
                .collect()
        })
    }

    fn collect_slotted_declarations(
        &self,
        document: &Document,
        nodes: (NodeId, NodeId),
        pseudo: Option<PseudoElement>,
        state: &StyleState,
        depth: u32,
        out: &mut HashMap<String, (u32, Specificity, usize, String)>,
    ) {
        let (slotted, slot) = nodes;
        for &(rule_idx, sel_idx) in &self.slotted_selectors {
            let Some(rule) = self.rules.get(rule_idx as usize) else {
                continue;
            };
            let selector = &rule.selectors[sel_idx as usize];
            if !rule.applies(document, slot, state) {
                continue;
            }
            let proximity = if rule.scopes == 0 {
                if !selector.matches_slotted(document, slotted, slot, pseudo, state) {
                    continue;
                }
                0
            } else {
                let Some(hops) = match_scoped_predicate(
                    &self.scope_chains[rule.scopes as usize - 1],
                    document,
                    slot,
                    state,
                    || selector.matches_slotted(document, slotted, slot, pseudo, state),
                ) else {
                    continue;
                };
                scope_proximity_bits(hops)
            };
            let specificity = selector.specificity();
            for (position, declaration) in rule.declarations.iter().enumerate() {
                insert_shadow_declaration(
                    out,
                    &declaration.property,
                    depth,
                    specificity.ranked(declaration.important, rule.layer),
                    proximity | (rule.order << 16) | position,
                    &declaration.value,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_part_declarations(
        &self,
        document: &Document,
        part_node: NodeId,
        host: NodeId,
        exposed_parts: &[&str],
        pseudo: Option<PseudoElement>,
        state: &StyleState,
        depth: u32,
        out: &mut HashMap<String, (u32, Specificity, usize, String)>,
    ) {
        for &(rule_idx, sel_idx) in &self.part_selectors {
            let Some(rule) = self.rules.get(rule_idx as usize) else {
                continue;
            };
            let selector = &rule.selectors[sel_idx as usize];
            if !rule.applies(document, host, state) {
                continue;
            }
            let proximity = if rule.scopes == 0 {
                if !selector.matches_part_selector(
                    document,
                    part_node,
                    host,
                    exposed_parts,
                    pseudo,
                    state,
                ) {
                    continue;
                }
                0
            } else {
                let Some(hops) = match_scoped_predicate(
                    &self.scope_chains[rule.scopes as usize - 1],
                    document,
                    host,
                    state,
                    || {
                        selector.matches_part_selector(
                            document,
                            part_node,
                            host,
                            exposed_parts,
                            pseudo,
                            state,
                        )
                    },
                ) else {
                    continue;
                };
                scope_proximity_bits(hops)
            };
            let specificity = selector.specificity();
            for (position, declaration) in rule.declarations.iter().enumerate() {
                insert_shadow_declaration(
                    out,
                    &declaration.property,
                    depth,
                    specificity.ranked(declaration.important, rule.layer),
                    proximity | (rule.order << 16) | position,
                    &declaration.value,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_shadow_cascade_borrowed<'a>(
        &'a self,
        ua: &'a Stylesheet,
        element: &'a Element,
        document: &Document,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        state: &StyleState,
        values: &mut BorrowedCascade<'a>,
    ) {
        let mut scoped: HashMap<String, (u32, Specificity, usize, String)> = HashMap::default();
        // user agent rules sit below every author declaration regardless of shadow depth
        for (property, (spec, order, value)) in
            ua.borrowed_declarations(element, document, node, pseudo, state, false)
        {
            insert_shadow_declaration(&mut scoped, &property, 0, spec, order, &value);
        }
        let root = document.tree_root(node);
        let node_depth = document.shadow_depth(node);
        let in_shadow = document.shadow_host(root).is_some();
        if in_shadow {
            if let Some(sheet) = self.shadow_sheet(document, root) {
                for (property, (spec, order, value)) in
                    sheet.matched_declarations(element, document, node, pseudo, state, false)
                {
                    insert_shadow_declaration(
                        &mut scoped,
                        &property,
                        node_depth,
                        spec,
                        order,
                        &value,
                    );
                }
            }
        } else {
            for (property, (spec, order, value)) in
                self.borrowed_declarations(element, document, node, pseudo, state, false)
            {
                insert_shadow_declaration(&mut scoped, &property, 0, spec, order, &value);
            }
        }
        // :host rules inside a host's shadow root belong to the inner shadow context
        if let Some(shadow) = document.shadow_root(node)
            && let Some(sheet) = self.shadow_sheet(document, shadow)
        {
            for (property, (spec, order, value)) in
                sheet.matched_declarations(element, document, node, pseudo, state, true)
            {
                insert_shadow_declaration(
                    &mut scoped,
                    &property,
                    node_depth + 1,
                    spec,
                    order,
                    &value,
                );
            }
        }
        // ::slotted() rules in every shadow tree whose slot this element is assigned to
        let mut assigned = document.assigned_slot(node);
        while let Some(slot) = assigned {
            let slot_root = document.tree_root(slot);
            if document.shadow_host(slot_root).is_some()
                && let Some(sheet) = self.shadow_sheet(document, slot_root)
                && !sheet.slotted_selectors.is_empty()
            {
                let slot_depth = document.shadow_depth(slot);
                sheet.collect_slotted_declarations(
                    document,
                    (node, slot),
                    pseudo,
                    state,
                    slot_depth,
                    &mut scoped,
                );
            }
            assigned = document.assigned_slot(slot);
        }
        // ::part() rules from enclosing host trees, following exportparts across nested shadows
        if in_shadow && let Some(raw_parts) = element.attr("part") {
            let mut exposed: Vec<&str> = raw_parts.split_ascii_whitespace().collect();
            let mut current = node;
            while !exposed.is_empty() {
                let current_root = document.tree_root(current);
                let Some((host, _)) = document.shadow_host(current_root) else {
                    break;
                };
                let host_root = document.tree_root(host);
                let host_depth = document.shadow_depth(host);
                if document.shadow_host(host_root).is_some() {
                    if let Some(sheet) = self.shadow_sheet(document, host_root)
                        && !sheet.part_selectors.is_empty()
                    {
                        sheet.collect_part_declarations(
                            document,
                            node,
                            host,
                            &exposed,
                            pseudo,
                            state,
                            host_depth,
                            &mut scoped,
                        );
                    }
                } else if !self.part_selectors.is_empty() {
                    self.collect_part_declarations(
                        document,
                        node,
                        host,
                        &exposed,
                        pseudo,
                        state,
                        host_depth,
                        &mut scoped,
                    );
                }
                let Some(host_el) = document.element(host) else {
                    break;
                };
                let mappings = Document::exportparts_mappings(host_el);
                if mappings.is_empty() {
                    break;
                }
                let mut next = Vec::new();
                for (inner_name, outer_name) in mappings {
                    if exposed.contains(&inner_name) && !next.contains(&outer_name) {
                        next.push(outer_name);
                    }
                }
                exposed = next;
                current = host;
            }
        }
        // svg presentation attributes beat user agent rules and lose to author rules
        if element.namespace == Namespace::Svg && pseudo.is_none() {
            let author = Specificity(1 << LAYER_SHIFT, 0, 0);
            for (property, value) in presentation_hints(element) {
                if scoped
                    .get(property)
                    .is_none_or(|current| current.1 < author)
                {
                    scoped.insert(
                        property.to_string(),
                        (node_depth, Specificity(0, 0, 0), 0, value.into_owned()),
                    );
                }
            }
        }
        let mut inline_dropped = Vec::new();
        if let Some(inline) = element
            .attr("style")
            .filter(|_| pseudo.is_none() && !document.style_blocked(node))
            && let Ok(declarations) = parse_declarations(inline, Some(&mut inline_dropped))
        {
            for (position, declaration) in declarations.into_iter().enumerate() {
                let specificity = if declaration.important {
                    Specificity::INLINE_IMPORTANT
                } else {
                    Specificity::INLINE
                };
                insert_shadow_declaration(
                    &mut scoped,
                    &declaration.property,
                    node_depth,
                    specificity,
                    (usize::MAX >> 1) | position,
                    &declaration.value,
                );
            }
        }
        for (property, (_, spec, order, value)) in scoped {
            values.insert(Cow::Owned(property), (spec, order, Cow::Owned(value)));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_cascade_borrowed<'a>(
        &'a self,
        ua: &'a Stylesheet,
        element: &'a Element,
        document: &Document,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        state: &StyleState,
        values: &mut BorrowedCascade<'a>,
    ) {
        if document.has_shadow_roots() {
            self.fill_shadow_cascade_borrowed(ua, element, document, node, pseudo, state, values);
            return;
        }
        // the user agent's rules go in first and lose to any author rule for a property
        let target = CascadeTarget {
            element,
            document,
            node,
            pseudo,
            state,
            host_only: false,
        };
        let ancestors = ancestor_bloom(document, node);
        ua.collect_declarations_with_bloom(target, ancestors, values);
        self.collect_declarations_with_bloom(target, ancestors, values);
        // svg presentation attributes beat the user agent's rules and lose to every author rule
        if element.namespace == Namespace::Svg && pseudo.is_none() {
            let author = Specificity(1 << LAYER_SHIFT, 0, 0);
            for (property, value) in presentation_hints(element) {
                if values
                    .get(property)
                    .is_none_or(|current| current.0 < author)
                {
                    values.insert(Cow::Borrowed(property), (Specificity(0, 0, 0), 0, value));
                }
            }
        }
        let mut inline_dropped = Vec::new();
        if let Some(inline) = element
            .attr("style")
            .filter(|_| pseudo.is_none() && !document.style_blocked(node))
            && let Ok(declarations) = parse_declarations(inline, Some(&mut inline_dropped))
        {
            for (position, declaration) in declarations.into_iter().enumerate() {
                let specificity = if declaration.important {
                    Specificity::INLINE_IMPORTANT
                } else {
                    Specificity::INLINE
                };
                let replace = values
                    .get(declaration.property.as_str())
                    .is_none_or(|current| specificity >= current.0);
                if replace {
                    values.insert(
                        Cow::Owned(declaration.property),
                        (
                            specificity,
                            (usize::MAX >> 1) | position,
                            Cow::Owned(declaration.value),
                        ),
                    );
                }
            }
        }
    }
}

fn push_rule_declarations<'a>(
    rule: &'a Rule,
    specificity: Specificity,
    proximity: usize,
    values: &mut HashMap<Cow<'a, str>, (Specificity, usize, Cow<'a, str>)>,
) {
    if values.is_empty() && !rule.declarations.is_empty() {
        values.reserve(16.max(rule.declarations.len()));
    }
    // later declarations in a rule follow earlier ones in the cascade order
    for (position, declaration) in rule.declarations.iter().enumerate() {
        let candidate = (
            specificity.ranked(declaration.important, rule.layer),
            proximity | (rule.order << 16) | position,
            Cow::Borrowed(declaration.value.as_str()),
        );
        match values.entry(Cow::Borrowed(declaration.property.as_str())) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(candidate);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                let current = slot.get_mut();
                if (candidate.0, candidate.1) >= (current.0, current.1) {
                    *current = candidate;
                }
            }
        }
    }
}

// compares declarations across shadow encapsulation contexts per css cascading 4
fn shadow_declaration_wins(
    candidate: (u32, Specificity, usize),
    current: (u32, Specificity, usize),
) -> bool {
    let (c_depth, c_spec, c_order) = candidate;
    let (e_depth, e_spec, e_order) = current;
    let c_imp = (c_spec.0 & IMPORTANT) != 0;
    let e_imp = (e_spec.0 & IMPORTANT) != 0;
    if c_imp != e_imp {
        return c_imp;
    }
    let c_ua = !c_imp && c_spec.0 < (1 << LAYER_SHIFT);
    let e_ua = !e_imp && e_spec.0 < (1 << LAYER_SHIFT);
    if c_ua != e_ua {
        return !c_ua;
    }
    if !c_ua && c_depth != e_depth {
        // outer tree wins for normal declarations; inner tree wins for !important
        return if c_imp {
            c_depth > e_depth
        } else {
            c_depth < e_depth
        };
    }
    (c_spec, c_order) >= (e_spec, e_order)
}

fn insert_shadow_declaration(
    scoped: &mut HashMap<String, (u32, Specificity, usize, String)>,
    property: &str,
    depth: u32,
    spec: Specificity,
    order: usize,
    value: &str,
) {
    let wins = scoped
        .get(property)
        .is_none_or(|&(e_depth, e_spec, e_order, _)| {
            shadow_declaration_wins((depth, spec, order), (e_depth, e_spec, e_order))
        });
    if wins {
        scoped.insert(
            property.to_string(),
            (depth, spec, order, value.to_string()),
        );
    }
}

// the attributes of an svg element that style it, with bare numbers on the outer svg's
// width and height read as pixels
fn presentation_hints(element: &Element) -> impl Iterator<Item = (&'static str, Cow<'_, str>)> {
    let is_svg = element.name == "svg";
    element.attrs.iter().filter_map(move |(attr_name, raw)| {
        let name = if is_svg && attr_name == "width" {
            "width"
        } else if is_svg && attr_name == "height" {
            "height"
        } else {
            crate::svg::presentation_attribute_name(attr_name.as_str())?
        };
        let value = raw.trim();
        let pixels =
            matches!(name, "width" | "height" | "font-size") && value.parse::<f32>().is_ok();
        Some((
            name,
            if pixels {
                Cow::Owned(format!("{value}px"))
            } else {
                Cow::Borrowed(value)
            },
        ))
    })
}

// a rule that matches an element, as devtools lists it: where its selector and its
// declaration block sit in the sheet's text, and which of its selectors match
pub(crate) struct MatchedRule {
    pub(crate) user_agent: bool,
    pub(crate) header: Range<usize>,
    pub(crate) block: Range<usize>,
    pub(crate) matching: Vec<usize>,
}

#[derive(Clone, Debug)]
struct Rule {
    selectors: Vec<Selector>,
    declarations: Vec<Declaration>,
    // where the selector the rule was written under and its declaration block sit in the text
    // it was parsed from
    header: Range<usize>,
    block: Range<usize>,
    order: usize,
    // media and container conditions that must all hold
    conditions: Vec<RuleCondition>,
    // 1-based index into Stylesheet.scope_chains (0 means unscoped)
    scopes: u32,
    // the rule's rank among cascade layers, with unlayered rules above every layer
    layer: u32,
    starting_style: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorScheme {
    #[default]
    Light,
    Dark,
}

// what the css system colour keywords stand for: the user's palette when colours are forced,
// and chromium's defaults for the colour scheme otherwise
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SystemColors {
    pub canvas: Color,
    pub canvas_text: Color,
    pub link_text: Color,
    pub visited_text: Color,
    pub active_text: Color,
    pub gray_text: Color,
    pub highlight: Color,
    pub highlight_text: Color,
    pub button_face: Color,
    pub button_text: Color,
    pub button_border: Color,
    pub field: Color,
    pub field_text: Color,
}

// colours are whole bytes, so equality is total
impl Eq for SystemColors {}

impl SystemColors {
    pub fn for_scheme(scheme: ColorScheme) -> Self {
        let rgb = |value: u32| Color::opaque((value >> 16) as u8, (value >> 8) as u8, value as u8);
        let [canvas, text, link, visited, face, border, field] = match scheme {
            ColorScheme::Light => [
                0xffffff, 0x000000, 0x0000ee, 0x551a8b, 0xefefef, 0x767676, 0xffffff,
            ],
            ColorScheme::Dark => [
                0x121212, 0xffffff, 0x9e9eff, 0xd0adf0, 0x6b6b6b, 0x6b6b6b, 0x3b3b3b,
            ],
        };
        Self {
            canvas: rgb(canvas),
            canvas_text: rgb(text),
            link_text: rgb(link),
            visited_text: rgb(visited),
            active_text: rgb(0xff0000),
            gray_text: rgb(0x808080),
            highlight: rgb(0x0078d7),
            highlight_text: rgb(0xffffff),
            button_face: rgb(face),
            button_text: rgb(text),
            button_border: rgb(border),
            field: rgb(field),
            field_text: rgb(text),
        }
    }

    // white on black with yellow links, the palette forced colours are emulated with
    pub fn high_contrast() -> Self {
        let rgb = |value: u32| Color::opaque((value >> 16) as u8, (value >> 8) as u8, value as u8);
        let (black, white) = (rgb(0x000000), rgb(0xffffff));
        Self {
            canvas: black,
            canvas_text: white,
            link_text: rgb(0xffff00),
            visited_text: rgb(0xffff00),
            active_text: rgb(0xffff00),
            gray_text: rgb(0x3ff23f),
            highlight: rgb(0x1aebff),
            highlight_text: black,
            button_face: black,
            button_text: white,
            button_border: white,
            field: black,
            field_text: white,
        }
    }

    // the wcag contrast ratio of the page's text against its background, from 1 to 21
    pub(crate) fn contrast(&self) -> f32 {
        let luminance = |color: Color| {
            let channel = |value: u8| {
                let value = f32::from(value) / 255.0;
                if value <= 0.04045 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(color.red)
                + 0.7152 * channel(color.green)
                + 0.0722 * channel(color.blue)
        };
        let (text, canvas) = (luminance(self.canvas_text), luminance(self.canvas));
        (text.max(canvas) + 0.05) / (text.min(canvas) + 0.05)
    }
}

#[derive(Clone, Debug)]
struct Declaration {
    property: String,
    value: String,
    important: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Selector {
    parts: Vec<SelectorPart>,
    ancestor_bloom: u128,
    specificity: Specificity,
}

#[derive(Clone, Debug)]
struct SelectorPart {
    combinator: Option<Combinator>,
    compound: CompoundSelector,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Combinator {
    Descendant,
    Child,
    NextSibling,
    SubsequentSibling,
}

#[derive(Clone, Debug)]
enum ShadowPseudo {
    Slotted(Box<CompoundSelector>),
    Part {
        names: Vec<String>,
        pseudo_classes: Vec<PseudoClass>,
    },
}

#[derive(Clone, Debug)]
struct CompoundSelector {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
    class_bloom: u64,
    attributes: Vec<AttributeSelector>,
    pseudo_classes: Vec<PseudoClass>,
    pseudo_element: Option<PseudoElement>,
    shadow_pseudo: Option<ShadowPseudo>,
    part_hover: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PseudoElement {
    Before,
    After,
    // the hint text of an empty text field
    Placeholder,
    // the highlight behind selected text
    Selection,
    Marker,
    // the parts of an input type=range, which draw only under appearance: none
    SliderTrack,
    SliderThumb,
    // the parts of a scrollbar; ::-webkit-scrollbar itself sizes the bars
    Scrollbar,
    ScrollbarTrack,
    ScrollbarThumb,
    ScrollbarCorner,
    // the box a modal dialog lays over the page beneath it
    Backdrop,
    // a pseudo-element the engine does not draw, such as ::placeholder; its rules parse and
    // never apply
    Unrendered,
}

impl PseudoElement {
    pub(crate) fn tag(self) -> &'static str {
        match self {
            Self::Before => "::before",
            Self::After => "::after",
            Self::Placeholder => "::placeholder",
            Self::Selection => "::selection",
            Self::Marker => "::marker",
            Self::SliderTrack => "::-webkit-slider-runnable-track",
            Self::SliderThumb => "::-webkit-slider-thumb",
            Self::Scrollbar => "::-webkit-scrollbar",
            Self::ScrollbarTrack => "::-webkit-scrollbar-track",
            Self::ScrollbarThumb => "::-webkit-scrollbar-thumb",
            Self::ScrollbarCorner => "::-webkit-scrollbar-corner",
            Self::Backdrop => "::backdrop",
            Self::Unrendered => "::unrendered",
        }
    }

    pub(crate) fn is_control_part(self) -> bool {
        matches!(
            self,
            Self::SliderTrack
                | Self::SliderThumb
                | Self::Scrollbar
                | Self::ScrollbarTrack
                | Self::ScrollbarThumb
                | Self::ScrollbarCorner
        )
    }
}

#[derive(Clone, Debug)]
enum AttributeSelector {
    Exists(String),
    Match {
        name: String,
        operator: AttributeOperator,
        value: String,
        // the `i` flag compares ASCII case-insensitively
        ignore_case: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttributeOperator {
    Equals,
    // ~= a whitespace-separated word
    Includes,
    // |= the value or the value followed by a hyphen
    DashMatch,
    Prefix,
    Suffix,
    Substring,
}

impl AttributeSelector {
    fn matches(&self, element: &Element) -> bool {
        match self {
            Self::Exists(name) => element.attr(name).is_some(),
            Self::Match {
                name,
                operator,
                value,
                ignore_case,
            } => {
                let Some(actual) = element.attr(name) else {
                    return false;
                };
                let (actual, value) = if *ignore_case {
                    (
                        Cow::Owned(actual.to_ascii_lowercase()),
                        Cow::Owned(value.to_ascii_lowercase()),
                    )
                } else {
                    (Cow::Borrowed(actual), Cow::Borrowed(value.as_str()))
                };
                match operator {
                    AttributeOperator::Equals => actual == value,
                    AttributeOperator::Includes => {
                        !value.is_empty()
                            && actual
                                .split_ascii_whitespace()
                                .any(|word| word == value.as_ref())
                    }
                    AttributeOperator::DashMatch => {
                        actual == value
                            || actual
                                .strip_prefix(value.as_ref())
                                .is_some_and(|rest| rest.starts_with('-'))
                    }
                    AttributeOperator::Prefix => {
                        !value.is_empty() && actual.starts_with(value.as_ref())
                    }
                    AttributeOperator::Suffix => {
                        !value.is_empty() && actual.ends_with(value.as_ref())
                    }
                    AttributeOperator::Substring => {
                        !value.is_empty() && actual.contains(value.as_ref())
                    }
                }
            }
        }
    }
}

// a selector inside :has(), with the combinator that relates it to the anchor element
#[derive(Clone, Debug)]
struct RelativeSelector {
    combinator: Combinator,
    selector: Selector,
}

#[derive(Clone, Debug)]
enum PseudoClass {
    Root,
    Scope,
    Hover,
    Focus,
    FocusVisible,
    FocusWithin,
    Active,
    Checked,
    Indeterminate,
    PopoverOpen,
    Disabled,
    Enabled,
    FirstChild,
    LastChild,
    OnlyChild,
    // an+b among the siblings, optionally only those matching an `of` selector list
    NthChild(NthPattern, Vec<Selector>),
    NthLastChild(NthPattern, Vec<Selector>),
    FirstOfType,
    LastOfType,
    OnlyOfType,
    NthOfType(NthPattern),
    NthLastOfType(NthPattern),
    Empty,
    PlaceholderShown,
    Link,
    // a :visited link never matches, so history cannot be read through style
    Visited,
    ReadOnly,
    ReadWrite,
    Required,
    Optional,
    Valid,
    Invalid,
    UserValid,
    UserInvalid,
    Defined,
    Modal,
    Not(Vec<Selector>),
    Is(Vec<Selector>),
    // as :is() but with no specificity
    Where(Vec<Selector>),
    Has(Vec<RelativeSelector>),
    // the shadow host, seen from its shadow tree's styles, optionally matching a compound
    Host(Vec<Selector>),
}

// an+b as defined by Selectors Level 4, with odd and even folded into it
#[derive(Clone, Copy, Debug)]
struct NthPattern {
    step: i32,
    offset: i32,
}

impl NthPattern {
    fn parse(argument: &str) -> Result<Self, String> {
        let argument = argument.trim().to_ascii_lowercase();
        match argument.as_str() {
            "odd" => return Ok(Self { step: 2, offset: 1 }),
            "even" => return Ok(Self { step: 2, offset: 0 }),
            _ => {}
        }
        if !argument.bytes().any(|b| b.is_ascii_whitespace())
            && let Ok(offset) = argument.parse::<i32>()
        {
            return Ok(Self { step: 0, offset });
        }
        let Some((step_text, offset_text)) = argument.split_once('n') else {
            return Err(format!("unsupported nth-child argument: {argument}"));
        };
        // css syntax forbids whitespace inside the an token (e.g. "2 n" or "+ 2n")
        if step_text.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(format!("unsupported nth-child step: {step_text}"));
        }
        let step = match step_text {
            "" | "+" => 1,
            "-" => -1,
            value => value
                .parse::<i32>()
                .map_err(|_| format!("unsupported nth-child step: {value}"))?,
        };
        let offset_trimmed = offset_text.trim();
        let offset = if offset_trimmed.is_empty() {
            0
        } else {
            let mut chars = offset_trimmed.chars();
            let sign = match chars.next() {
                Some('+') => 1,
                Some('-') => -1,
                _ => return Err(format!("unsupported nth-child offset: {offset_text}")),
            };
            let rest = chars.as_str().trim();
            if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("unsupported nth-child offset: {offset_text}"));
            }
            let mag = rest
                .parse::<i32>()
                .map_err(|_| format!("unsupported nth-child offset: {offset_text}"))?;
            sign * mag
        };
        Ok(Self { step, offset })
    }

    fn matches(&self, position: i32) -> bool {
        if self.step == 0 {
            return position == self.offset;
        }
        let distance = position - self.offset;
        distance % self.step == 0 && distance / self.step >= 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Specificity(u32, u32, u32);

// importance and inline style sit above every selector's specificity: normal rules, then
// inline style, then !important rules, then !important inline style; cascade layers sit
// between those tiers and the id count
const IMPORTANT: u32 = 1 << 30;
const LAYER_SHIFT: u32 = 19;
const UNLAYERED: u32 = 1023;
// the user agent's rules sit below every author layer
const USER_AGENT_LAYER: u32 = 0;

impl Specificity {
    const INLINE: Self = Self(1 << 29, 0, 0);
    const INLINE_IMPORTANT: Self = Self(u32::MAX, u32::MAX, u32::MAX);

    // later layers win among normal declarations and earlier ones among important ones
    fn ranked(self, important: bool, layer: u32) -> Self {
        let layer = layer.min(UNLAYERED);
        let layer = if important { UNLAYERED - layer } else { layer };
        let ids = self.0.min((1 << LAYER_SHIFT) - 1) | (layer << LAYER_SHIFT);
        if important {
            Self(ids + IMPORTANT, self.1, self.2)
        } else {
            Self(ids, self.1, self.2)
        }
    }
}

impl Selector {
    pub(crate) fn parse(source: &str) -> Result<Self, String> {
        let source = source.trim();
        if source.is_empty() {
            return Err("empty selector".to_string());
        }
        let mut cursor = 0;
        let mut parts = Vec::new();
        let mut combinator = None;
        while cursor < source.len() {
            let had_whitespace = skip_selector_whitespace(source, &mut cursor);
            if cursor >= source.len() {
                break;
            }
            let explicit = match source.as_bytes()[cursor] {
                b'>' => Some(Combinator::Child),
                b'+' => Some(Combinator::NextSibling),
                b'~' => Some(Combinator::SubsequentSibling),
                _ => None,
            };
            if let Some(explicit) = explicit {
                if parts.is_empty() || combinator.is_some() {
                    return Err(format!("invalid combinator in selector: {source}"));
                }
                combinator = Some(explicit);
                cursor += 1;
                continue;
            }
            if !parts.is_empty() && combinator.is_none() && had_whitespace {
                combinator = Some(Combinator::Descendant);
            }
            let compound = parse_compound_selector(source, &mut cursor)?;
            parts.push(SelectorPart {
                combinator: if parts.is_empty() {
                    None
                } else {
                    Some(combinator.take().unwrap_or(Combinator::Descendant))
                },
                compound,
            });
        }
        if parts.is_empty() || combinator.is_some() {
            return Err(format!("selector has no final compound: {source}"));
        }
        // pseudo-elements (including ::slotted and ::part) cannot be followed by combinators
        if parts[..parts.len() - 1].iter().any(|part| {
            part.compound.pseudo_element.is_some() || part.compound.shadow_pseudo.is_some()
        }) {
            return Err(format!(
                "combinator cannot follow a pseudo-element: {source}"
            ));
        }
        let ancestor_bloom = compute_ancestor_bloom(&parts);
        let specificity = parts
            .iter()
            .fold(Specificity(0, 0, 0), |specificity, part| {
                let part_specificity = part.compound.specificity();
                Specificity(
                    specificity.0 + part_specificity.0,
                    specificity.1 + part_specificity.1,
                    specificity.2 + part_specificity.2,
                )
            });
        Ok(Self {
            parts,
            ancestor_bloom,
            specificity,
        })
    }

    // a forgiving list, as :is() and :where() take it: parts that do not parse drop out
    fn parse_forgiving_list(source: &str) -> Vec<Self> {
        split_selector_list(source)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|part| Self::parse(part).ok())
            .collect()
    }

    pub(crate) fn parse_list(source: &str) -> Result<Vec<Self>, String> {
        split_selector_list(source)?
            .into_iter()
            .map(Self::parse)
            .collect()
    }

    pub(crate) fn matches(
        &self,
        document: &Document,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        state: &StyleState,
    ) -> bool {
        if self.ancestor_bloom != 0
            && (ancestor_bloom(document, node) & self.ancestor_bloom) != self.ancestor_bloom
        {
            return false;
        }
        self.matches_checked(document, node, pseudo, state)
    }

    fn matches_checked(
        &self,
        document: &Document,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        state: &StyleState,
    ) -> bool {
        let Some(element) = document.element(node) else {
            return false;
        };
        self.matches_checked_element(element, document, node, pseudo, state)
    }

    #[inline]
    fn matches_checked_element(
        &self,
        element: &Element,
        document: &Document,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        state: &StyleState,
    ) -> bool {
        let Some(last) = self.parts.last() else {
            return false;
        };
        last.compound.shadow_pseudo.is_none()
            && last.compound.pseudo_element == pseudo
            && (!last.compound.part_hover
                || pseudo.is_some_and(|part| state.hovered_part == Some((node, part))))
            && self.matches_part_element(self.parts.len() - 1, element, document, node, state)
    }

    fn matches_slotted(
        &self,
        document: &Document,
        slotted: NodeId,
        slot: NodeId,
        pseudo: Option<PseudoElement>,
        state: &StyleState,
    ) -> bool {
        let Some(last) = self.parts.last() else {
            return false;
        };
        let Some(ShadowPseudo::Slotted(inner)) = &last.compound.shadow_pseudo else {
            return false;
        };
        if last.compound.pseudo_element != pseudo {
            return false;
        }
        let Some(slotted_el) = document.element(slotted) else {
            return false;
        };
        inner.matches(slotted_el, document, slotted, state)
            && self.matches_part(self.parts.len() - 1, document, slot, state)
    }

    fn matches_part_selector(
        &self,
        document: &Document,
        part_node: NodeId,
        host: NodeId,
        exposed_parts: &[&str],
        pseudo: Option<PseudoElement>,
        state: &StyleState,
    ) -> bool {
        let Some(last) = self.parts.last() else {
            return false;
        };
        let Some(ShadowPseudo::Part {
            names,
            pseudo_classes,
        }) = &last.compound.shadow_pseudo
        else {
            return false;
        };
        if last.compound.pseudo_element != pseudo {
            return false;
        }
        if !names
            .iter()
            .all(|wanted| exposed_parts.iter().any(|&exposed| exposed == wanted))
        {
            return false;
        }
        let Some(part_el) = document.element(part_node) else {
            return false;
        };
        pseudo_classes
            .iter()
            .all(|class| class.matches(part_el, document, part_node, state))
            && self.matches_part(self.parts.len() - 1, document, host, state)
    }

    fn matches_part(
        &self,
        index: usize,
        document: &Document,
        node: NodeId,
        state: &StyleState,
    ) -> bool {
        let Some(element) = document.element(node) else {
            return false;
        };
        self.matches_part_element(index, element, document, node, state)
    }

    fn matches_part_element(
        &self,
        index: usize,
        element: &Element,
        document: &Document,
        node: NodeId,
        state: &StyleState,
    ) -> bool {
        if !self.parts[index]
            .compound
            .matches(element, document, node, state)
        {
            return false;
        }
        if index == 0 {
            return true;
        }
        // from inside a shadow tree the host is reachable only through :host
        let host = || {
            if !document.has_shadow_roots() {
                return None;
            }
            document
                .shadow_host(document.tree_root(node))
                .map(|(host, _)| host)
                .filter(|_| self.parts[index - 1].compound.names_host())
        };
        match self.parts[index].combinator {
            Some(Combinator::Child) => {
                let candidate = document.parent_element(node).or_else(host);
                candidate.is_some_and(|c| self.matches_part(index - 1, document, c, state))
            }
            Some(Combinator::Descendant) => {
                let mut cur = node;
                while let Some(ancestor) = document.parent(cur) {
                    if let Some(el) = document.element(ancestor)
                        && self.matches_part_element(index - 1, el, document, ancestor, state)
                    {
                        return true;
                    }
                    cur = ancestor;
                }
                host().is_some_and(|c| self.matches_part(index - 1, document, c, state))
            }
            Some(Combinator::NextSibling) => document
                .element_sibling(node, false)
                .is_some_and(|c| self.matches_part(index - 1, document, c, state)),
            Some(Combinator::SubsequentSibling) => {
                let mut sibling = document.element_sibling(node, false);
                while let Some(candidate) = sibling {
                    if self.matches_part(index - 1, document, candidate, state) {
                        return true;
                    }
                    sibling = document.element_sibling(candidate, false);
                }
                false
            }
            None => false,
        }
    }

    // a selector whose subject is the shadow host, as :host rules are
    fn names_host(&self) -> bool {
        self.parts
            .last()
            .is_some_and(|part| part.compound.names_host())
    }

    #[inline]
    fn specificity(&self) -> Specificity {
        self.specificity
    }
}

fn compute_ancestor_bloom(parts: &[SelectorPart]) -> u128 {
    let mut bloom = 0_u128;
    let mut index = parts.len().saturating_sub(1);
    while index > 0 {
        match parts[index].combinator {
            Some(Combinator::Child | Combinator::Descendant) => {
                let compound = &parts[index - 1].compound;
                // :host jumps across a shadow boundary that document.parent_element does not cross
                if compound.names_host() {
                    break;
                }
                bloom |= u128::from(compound.class_bloom);
                let mut tag_and_id = 0_u64;
                if let Some(tag) = compound.tag.as_deref() {
                    tag_and_id |= crate::dom::tag_bloom_mask(tag);
                }
                if let Some(id) = compound.id.as_deref() {
                    tag_and_id |= crate::dom::id_bloom_mask(id);
                }
                bloom |= u128::from(tag_and_id) << 64;
                index -= 1;
            }
            _ => break,
        }
    }
    bloom
}

// the keys a compound's matching reads from attributes; a pseudo-class that is not structural
// may read any of them
fn compound_keys(compound: &CompoundSelector, keys: &mut std::collections::BTreeSet<String>) {
    keys.extend(
        compound
            .classes
            .iter()
            .map(|class| format!("class:{class}")),
    );
    keys.extend(compound.id.iter().map(|id| format!("#{id}")));
    for attribute in &compound.attributes {
        let (AttributeSelector::Exists(name) | AttributeSelector::Match { name, .. }) = attribute;
        keys.insert(format!("[{}]", name.to_ascii_lowercase()));
    }
    for class in &compound.pseudo_classes {
        match class {
            PseudoClass::Root
            | PseudoClass::Scope
            | PseudoClass::FirstChild
            | PseudoClass::LastChild
            | PseudoClass::OnlyChild
            | PseudoClass::FirstOfType
            | PseudoClass::LastOfType
            | PseudoClass::OnlyOfType => {}
            PseudoClass::NthChild(_, of)
            | PseudoClass::NthLastChild(_, of)
            | PseudoClass::Not(of)
            | PseudoClass::Is(of)
            | PseudoClass::Where(of) => {
                for part in of.iter().flat_map(|selector| &selector.parts) {
                    compound_keys(&part.compound, keys);
                }
            }
            _ => {
                keys.insert("*".to_string());
            }
        }
    }
}

impl Selector {
    // the keys of the compounds a sibling's match hangs on: each one before a + or ~, and
    // each one an :nth-child() of S counts
    fn sibling_keys(&self, keys: &mut std::collections::BTreeSet<String>) {
        for (index, part) in self.parts.iter().enumerate() {
            if index > 0
                && matches!(
                    part.combinator,
                    Some(Combinator::NextSibling | Combinator::SubsequentSibling)
                )
            {
                compound_keys(&self.parts[index - 1].compound, keys);
            }
            for class in &part.compound.pseudo_classes {
                if let PseudoClass::NthChild(_, of) | PseudoClass::NthLastChild(_, of) = class {
                    for part in of.iter().flat_map(|selector| &selector.parts) {
                        compound_keys(&part.compound, keys);
                    }
                }
                for inner in class.inner() {
                    inner.sibling_keys(keys);
                }
            }
        }
    }

    fn reach(&self) -> SelectorReach {
        self.parts
            .iter()
            .map(|part| {
                let sideways = matches!(
                    part.combinator,
                    Some(Combinator::NextSibling | Combinator::SubsequentSibling)
                );
                let own = if sideways {
                    SelectorReach::Siblings
                } else {
                    SelectorReach::Subtree
                };
                part.compound
                    .pseudo_classes
                    .iter()
                    .map(|class| match class {
                        PseudoClass::Has(_) => SelectorReach::Anywhere,
                        PseudoClass::NthChild(_, of) | PseudoClass::NthLastChild(_, of)
                            if !of.is_empty() =>
                        {
                            SelectorReach::Siblings
                                .max(of.iter().map(Selector::reach).max().unwrap_or_default())
                        }
                        class => class
                            .inner()
                            .into_iter()
                            .map(Selector::reach)
                            .max()
                            .unwrap_or_default(),
                    })
                    .fold(own, Ord::max)
            })
            .max()
            .unwrap_or_default()
    }

    // whether matching reads text nodes or the style attribute
    fn reads_unversioned(&self) -> bool {
        self.parts.iter().any(|part| {
            let compound = &part.compound;
            compound.attributes.iter().any(|attribute| {
                let (AttributeSelector::Exists(name) | AttributeSelector::Match { name, .. }) =
                    attribute;
                name.eq_ignore_ascii_case("style")
            }) || compound.pseudo_classes.iter().any(|class| {
                matches!(class, PseudoClass::Empty)
                    || class.inner().into_iter().any(Selector::reads_unversioned)
            })
        })
    }

    fn mentions_has(&self) -> bool {
        self.parts.iter().any(|part| {
            part.compound.pseudo_classes.iter().any(|class| {
                matches!(class, PseudoClass::Has(_))
                    || class.inner().into_iter().any(Selector::mentions_has)
            })
        })
    }

    fn mentions_hover(&self) -> bool {
        self.parts.iter().any(|part| {
            part.compound.pseudo_classes.iter().any(|class| {
                matches!(class, PseudoClass::Hover)
                    || class.inner().into_iter().any(Selector::mentions_hover)
            })
        })
    }
}

impl CompoundSelector {
    fn names_host(&self) -> bool {
        self.pseudo_classes
            .iter()
            .any(|pseudo| matches!(pseudo, PseudoClass::Host(_)))
    }

    fn matches(
        &self,
        element: &Element,
        document: &Document,
        node: NodeId,
        state: &StyleState,
    ) -> bool {
        self.tag.as_deref().is_none_or(|tag| tag == element.name)
            && (element.class_bloom() & self.class_bloom) == self.class_bloom
            && self
                .id
                .as_deref()
                .is_none_or(|id| element.id_attr() == Some(id))
            && self
                .classes
                .iter()
                .all(|class| element.has_class_token_plain(class))
            && self
                .attributes
                .iter()
                .all(|attribute| attribute.matches(element))
            && self
                .pseudo_classes
                .iter()
                .all(|pseudo| pseudo.matches(element, document, node, state))
    }

    fn specificity(&self) -> Specificity {
        let pseudo_specificity =
            self.pseudo_classes
                .iter()
                .fold(Specificity(0, 0, 0), |specificity, pseudo| {
                    let pseudo_specificity = pseudo.specificity();
                    Specificity(
                        specificity.0 + pseudo_specificity.0,
                        specificity.1 + pseudo_specificity.1,
                        specificity.2 + pseudo_specificity.2,
                    )
                });
        let shadow_specificity = match &self.shadow_pseudo {
            Some(ShadowPseudo::Slotted(inner)) => {
                let s = inner.specificity();
                Specificity(s.0, s.1, s.2 + 1)
            }
            Some(ShadowPseudo::Part { pseudo_classes, .. }) => {
                pseudo_classes
                    .iter()
                    .fold(Specificity(0, 0, 1), |specificity, pseudo| {
                        let s = pseudo.specificity();
                        Specificity(
                            specificity.0 + s.0,
                            specificity.1 + s.1,
                            specificity.2 + s.2,
                        )
                    })
            }
            None => Specificity(0, 0, 0),
        };
        Specificity(
            u32::from(self.id.is_some()) + pseudo_specificity.0 + shadow_specificity.0,
            (self.classes.len() + self.attributes.len()) as u32
                + u32::from(self.part_hover)
                + pseudo_specificity.1
                + shadow_specificity.1,
            u32::from(self.tag.is_some())
                + u32::from(self.pseudo_element.is_some())
                + pseudo_specificity.2
                + shadow_specificity.2,
        )
    }
}

impl PseudoClass {
    // structural and tree-inspecting pseudo-classes are disallowed after ::part()
    fn allowed_after_part(&self) -> bool {
        match self {
            Self::Root
            | Self::Scope
            | Self::FirstChild
            | Self::LastChild
            | Self::OnlyChild
            | Self::NthChild(..)
            | Self::NthLastChild(..)
            | Self::FirstOfType
            | Self::LastOfType
            | Self::OnlyOfType
            | Self::NthOfType(_)
            | Self::NthLastOfType(_)
            | Self::Empty
            | Self::Has(_)
            | Self::Host(_) => false,
            Self::Not(selectors) | Self::Is(selectors) | Self::Where(selectors) => {
                selectors.iter().all(|selector| {
                    selector.parts.len() == 1
                        && selector.parts[0].compound.tag.is_none()
                        && selector.parts[0].compound.id.is_none()
                        && selector.parts[0].compound.classes.is_empty()
                        && selector.parts[0].compound.attributes.is_empty()
                        && selector.parts[0].compound.pseudo_element.is_none()
                        && selector.parts[0].compound.shadow_pseudo.is_none()
                        && selector.parts[0]
                            .compound
                            .pseudo_classes
                            .iter()
                            .all(Self::allowed_after_part)
                })
            }
            _ => true,
        }
    }
    // the selectors inside a functional pseudo-class
    fn inner(&self) -> Vec<&Selector> {
        match self {
            Self::NthChild(_, selectors)
            | Self::NthLastChild(_, selectors)
            | Self::Not(selectors)
            | Self::Is(selectors)
            | Self::Where(selectors)
            | Self::Host(selectors) => selectors.iter().collect(),
            Self::Has(selectors) => selectors
                .iter()
                .map(|relative| &relative.selector)
                .collect(),
            _ => Vec::new(),
        }
    }

    fn matches(
        &self,
        element: &Element,
        document: &Document,
        node: NodeId,
        state: &StyleState,
    ) -> bool {
        match self {
            Self::Root => state.root.map_or_else(
                || document.document_element() == Some(node),
                |root| root == node,
            ),
            Self::Scope => ACTIVE_SCOPE_ROOT.with(std::cell::Cell::get).map_or_else(
                || {
                    state.root.map_or_else(
                        || document.document_element() == Some(node),
                        |root| root == node,
                    )
                },
                |scope_root| scope_root == node,
            ),
            Self::Hover => state.is_hovered(document, node) || state.forces(node, "hover"),
            Self::Focus => state.focused == Some(node) || state.forces(node, "focus"),
            Self::FocusVisible => {
                (state.focus_visible && state.focused == Some(node))
                    || state.forces(node, "focus-visible")
            }
            Self::Checked => {
                element.name == "input"
                    && element.attr("type").is_some_and(|kind| {
                        kind.eq_ignore_ascii_case("checkbox") || kind.eq_ignore_ascii_case("radio")
                    })
                    && state.is_checked(element, node)
            }
            Self::PopoverOpen => state.popovers.contains(&node),
            // a checkbox script made indeterminate, or a progress bar without a value
            Self::Indeterminate => {
                (element.name == "input" && state.indeterminate.contains(&node))
                    || (element.name == "progress" && element.attr("value").is_none())
            }
            Self::Disabled => state.is_disabled(element, node),
            Self::Enabled => !state.is_disabled(element, node),
            Self::FirstChild => document.element_sibling(node, false).is_none(),
            Self::LastChild => document.element_sibling(node, true).is_none(),
            Self::OnlyChild => {
                document.element_sibling(node, false).is_none()
                    && document.element_sibling(node, true).is_none()
            }

            Self::FocusWithin => {
                state
                    .focused
                    .is_some_and(|focused| document.is_inclusive_ancestor(node, focused))
                    || state.forces(node, "focus-within")
            }
            Self::Active => {
                state
                    .active
                    .is_some_and(|active| document.is_inclusive_ancestor(node, active))
                    || state.forces(node, "active")
            }
            Self::NthChild(pattern, of) | Self::NthLastChild(pattern, of) => {
                let last = matches!(self, Self::NthLastChild(..));
                let counts = |candidate: NodeId| {
                    of.is_empty()
                        || of
                            .iter()
                            .any(|selector| selector.matches(document, candidate, None, state))
                };
                counts(node)
                    && sibling_position(document, node, last, counts)
                        .is_some_and(|position| pattern.matches(position))
            }
            Self::FirstOfType | Self::LastOfType | Self::OnlyOfType => {
                let same = |candidate: NodeId| {
                    document
                        .element(candidate)
                        .is_some_and(|other| other.name == element.name)
                };
                let first = sibling_position(document, node, false, same) == Some(1);
                let last = sibling_position(document, node, true, same) == Some(1);
                match self {
                    Self::FirstOfType => first,
                    Self::LastOfType => last,
                    _ => first && last,
                }
            }
            Self::NthOfType(pattern) | Self::NthLastOfType(pattern) => {
                let same = |candidate: NodeId| {
                    document
                        .element(candidate)
                        .is_some_and(|other| other.name == element.name)
                };
                sibling_position(document, node, matches!(self, Self::NthLastOfType(_)), same)
                    .is_some_and(|position| pattern.matches(position))
            }
            Self::Empty => document.children(node).iter().all(|&child| {
                matches!(document.kind(child), Some(crate::dom::NodeKind::Comment(_)))
            }),
            Self::PlaceholderShown => {
                matches!(element.name.as_str(), "input" | "textarea")
                    && element.attr("placeholder").is_some()
                    && state.control_values.get(&node).map_or_else(
                        || element.attr("value").unwrap_or_default().is_empty(),
                        String::is_empty,
                    )
            }
            Self::Link => {
                matches!(element.name.as_str(), "a" | "area") && element.attr("href").is_some()
            }
            Self::Visited => state.forces(node, "visited"),
            Self::ReadWrite | Self::ReadOnly => {
                let text_input = element.name == "input"
                    && !matches!(
                        element
                            .attr("type")
                            .unwrap_or("text")
                            .to_ascii_lowercase()
                            .as_str(),
                        "checkbox"
                            | "radio"
                            | "button"
                            | "submit"
                            | "reset"
                            | "image"
                            | "file"
                            | "hidden"
                            | "range"
                            | "color"
                    );
                let editable = ((text_input || element.name == "textarea")
                    && element.attr("readonly").is_none()
                    && !state.is_disabled(element, node))
                    || element.attr("contenteditable").is_some_and(|value| {
                        value.is_empty() || value.eq_ignore_ascii_case("true")
                    });
                editable == matches!(self, Self::ReadWrite)
            }
            Self::Required | Self::Optional => {
                let form_control = matches!(element.name.as_str(), "input" | "select" | "textarea");
                form_control
                    && (element.attr("required").is_some() == matches!(self, Self::Required))
            }
            Self::Valid | Self::Invalid => {
                let want_valid = matches!(self, Self::Valid);
                let forced = if want_valid { "valid" } else { "invalid" };
                state.forces(node, forced)
                    || element_validity_matches(element, document, node, state, want_valid)
            }
            Self::UserValid | Self::UserInvalid => {
                let want_valid = matches!(self, Self::UserValid);
                let forced = if want_valid {
                    "user-valid"
                } else {
                    "user-invalid"
                };
                state.forces(node, forced)
                    || (is_user_interacted(element, document, node, state)
                        && control_constraint_valid(element, document, node, state)
                            == Some(want_valid))
            }
            Self::Defined => true,
            Self::Modal => state.top_layer.contains(&node) && !state.popovers.contains(&node),
            Self::Is(selectors) | Self::Where(selectors) => selectors
                .iter()
                .any(|selector| selector.matches(document, node, None, state)),
            Self::Has(relatives) => relatives
                .iter()
                .any(|relative| relative.matches_from_anchor(document, node, state)),
            Self::Not(selectors) => !selectors
                .iter()
                .any(|selector| selector.matches(document, node, None, state)),
            Self::Host(selectors) => {
                document.shadow_root(node).is_some()
                    && (selectors.is_empty()
                        || selectors
                            .iter()
                            .any(|selector| selector.matches(document, node, None, state)))
            }
        }
    }

    fn specificity(&self) -> Specificity {
        let most = |selectors: &[Selector]| {
            selectors
                .iter()
                .map(Selector::specificity)
                .max()
                .unwrap_or(Specificity(0, 0, 0))
        };
        match self {
            Self::Not(selectors) | Self::Is(selectors) => most(selectors),
            Self::Where(_) => Specificity(0, 0, 0),
            Self::Has(relatives) => relatives
                .iter()
                .map(|relative| relative.selector.specificity())
                .max()
                .unwrap_or(Specificity(0, 0, 0)),
            Self::NthChild(_, of) | Self::NthLastChild(_, of) => {
                let of = most(of);
                Specificity(of.0, of.1 + 1, of.2)
            }
            _ => Specificity(0, 1, 0),
        }
    }
}

// the 1-based position of a node among its element siblings that count, from either end
fn sibling_position(
    document: &Document,
    node: NodeId,
    from_end: bool,
    counts: impl Fn(NodeId) -> bool,
) -> Option<i32> {
    let parent = document.parent(node)?;
    let children = document.children(parent);
    let mut pos = 0_i32;
    if from_end {
        for &child in children.iter().rev() {
            if document.is_element(child) && counts(child) {
                pos += 1;
                if child == node {
                    return Some(pos);
                }
            }
        }
    } else {
        for &child in children {
            if document.is_element(child) && counts(child) {
                pos += 1;
                if child == node {
                    return Some(pos);
                }
            }
        }
    }
    None
}

impl RelativeSelector {
    #[cfg_attr(debug_assertions, inline(never))]
    fn matches_from_anchor(&self, document: &Document, anchor: NodeId, state: &StyleState) -> bool {
        let parts = &self.selector.parts;
        if parts.is_empty() {
            return false;
        }
        // single-compound fast path avoids extra backtracking state
        if parts.len() == 1 {
            let compound = &parts[0].compound;
            let matches_one = |candidate: NodeId| {
                document
                    .element(candidate)
                    .is_some_and(|el| compound.matches(el, document, candidate, state))
            };
            return match self.combinator {
                Combinator::Descendant => document.descendants(anchor).any(matches_one),
                Combinator::Child => document.element_children(anchor).any(matches_one),
                Combinator::NextSibling => document
                    .element_sibling(anchor, true)
                    .is_some_and(matches_one),
                Combinator::SubsequentSibling => {
                    let mut sibling = document.element_sibling(anchor, true);
                    while let Some(candidate) = sibling {
                        if matches_one(candidate) {
                            return true;
                        }
                        sibling = document.element_sibling(candidate, true);
                    }
                    false
                }
            };
        }
        let descends_after = parts.iter().skip(1).any(|part| {
            matches!(
                part.combinator,
                Some(Combinator::Child | Combinator::Descendant)
            )
        });
        let last = parts.len() - 1;
        let stop_ancestor = match self.combinator {
            Combinator::Child | Combinator::Descendant => Some(anchor),
            Combinator::NextSibling | Combinator::SubsequentSibling => document.parent(anchor),
        };
        let check_candidate = |candidate: NodeId| {
            self.matches_relative_part(last, candidate, anchor, stop_ancestor, document, state)
        };
        match self.combinator {
            Combinator::Child if !descends_after => {
                document.element_children(anchor).any(check_candidate)
            }
            Combinator::Child | Combinator::Descendant => document
                .descendants(anchor)
                .filter(|&candidate| document.is_element(candidate))
                .any(check_candidate),
            Combinator::NextSibling if !descends_after => {
                // sibling-only chain starting from + only visits following siblings of anchor
                let mut sibling = document.element_sibling(anchor, true);
                while let Some(candidate) = sibling {
                    if check_candidate(candidate) {
                        return true;
                    }
                    sibling = document.element_sibling(candidate, true);
                }
                false
            }
            Combinator::NextSibling => document.element_sibling(anchor, true).is_some_and(|next| {
                document
                    .descendants(next)
                    .filter(|&candidate| document.is_element(candidate))
                    .any(check_candidate)
            }),
            Combinator::SubsequentSibling if !descends_after => {
                let mut sibling = document.element_sibling(anchor, true);
                while let Some(candidate) = sibling {
                    if check_candidate(candidate) {
                        return true;
                    }
                    sibling = document.element_sibling(candidate, true);
                }
                false
            }
            Combinator::SubsequentSibling => {
                let mut sibling = document.element_sibling(anchor, true);
                while let Some(sib) = sibling {
                    if document
                        .descendants(sib)
                        .filter(|&candidate| document.is_element(candidate))
                        .any(check_candidate)
                    {
                        return true;
                    }
                    sibling = document.element_sibling(sib, true);
                }
                false
            }
        }
    }

    fn matches_relative_part(
        &self,
        index: usize,
        node: NodeId,
        anchor: NodeId,
        stop_ancestor: Option<NodeId>,
        document: &Document,
        state: &StyleState,
    ) -> bool {
        let Some(element) = document.element(node) else {
            return false;
        };
        if !self.selector.parts[index]
            .compound
            .matches(element, document, node, state)
        {
            return false;
        }
        if index == 0 {
            return match self.combinator {
                Combinator::Child => document.parent(node) == Some(anchor),
                Combinator::Descendant => document.ancestors(node).any(|a| a == anchor),
                Combinator::NextSibling => document.element_sibling(node, false) == Some(anchor),
                Combinator::SubsequentSibling => {
                    let mut prev = document.element_sibling(node, false);
                    while let Some(sib) = prev {
                        if sib == anchor {
                            return true;
                        }
                        prev = document.element_sibling(sib, false);
                    }
                    false
                }
            };
        }
        match self.selector.parts[index].combinator {
            Some(Combinator::Child) => {
                let Some(parent) = document.parent_element(node) else {
                    return false;
                };
                if stop_ancestor == Some(parent) {
                    return false;
                }
                self.matches_relative_part(
                    index - 1,
                    parent,
                    anchor,
                    stop_ancestor,
                    document,
                    state,
                )
            }
            Some(Combinator::Descendant) => {
                let mut cur = node;
                while let Some(ancestor) = document.parent(cur) {
                    if stop_ancestor == Some(ancestor) {
                        break;
                    }
                    if document.is_element(ancestor)
                        && self.matches_relative_part(
                            index - 1,
                            ancestor,
                            anchor,
                            stop_ancestor,
                            document,
                            state,
                        )
                    {
                        return true;
                    }
                    cur = ancestor;
                }
                false
            }
            Some(Combinator::NextSibling) => {
                document.element_sibling(node, false).is_some_and(|prev| {
                    self.matches_relative_part(
                        index - 1,
                        prev,
                        anchor,
                        stop_ancestor,
                        document,
                        state,
                    )
                })
            }
            Some(Combinator::SubsequentSibling) => {
                let mut prev = document.element_sibling(node, false);
                while let Some(sib) = prev {
                    if self.matches_relative_part(
                        index - 1,
                        sib,
                        anchor,
                        stop_ancestor,
                        document,
                        state,
                    ) {
                        return true;
                    }
                    prev = document.element_sibling(sib, false);
                }
                false
            }
            None => false,
        }
    }
}

fn is_user_interacted(
    element: &Element,
    document: &Document,
    node: NodeId,
    state: &StyleState,
) -> bool {
    if state.user_interacted.contains(&node) {
        return true;
    }
    match element.name.as_str() {
        "input" => {
            let kind = element.attr("type").unwrap_or("text");
            if kind.eq_ignore_ascii_case("checkbox") || kind.eq_ignore_ascii_case("radio") {
                state.checked.contains(&node) || state.unchecked.contains(&node)
            } else {
                state.control_values.contains_key(&node)
            }
        }
        "textarea" => state.control_values.contains_key(&node),
        "select" => {
            state.control_values.contains_key(&node)
                || document.descendants(node).any(|desc| {
                    document.element(desc).is_some_and(|opt| {
                        opt.name == "option"
                            && state.is_checked(opt, desc) != opt.attr("selected").is_some()
                    })
                })
        }
        _ => false,
    }
}

fn element_validity_matches(
    element: &Element,
    document: &Document,
    node: NodeId,
    state: &StyleState,
    want_valid: bool,
) -> bool {
    if matches!(element.name.as_str(), "form" | "fieldset") {
        let mut any_invalid = false;
        for desc in document.descendants(node) {
            if let Some(child) = document.element(desc)
                && control_constraint_valid(child, document, desc, state) == Some(false)
            {
                any_invalid = true;
                break;
            }
        }
        return want_valid != any_invalid;
    }
    control_constraint_valid(element, document, node, state) == Some(want_valid)
}

#[cfg_attr(debug_assertions, inline(never))]
fn control_constraint_valid(
    element: &Element,
    document: &Document,
    node: NodeId,
    state: &StyleState,
) -> Option<bool> {
    if !matches!(element.name.as_str(), "input" | "select" | "textarea") {
        return None;
    }
    if state.is_disabled(element, node) {
        return None;
    }
    if document.ancestors(node).any(|above| {
        document
            .element(above)
            .is_some_and(|el| el.name == "datalist")
    }) {
        return None;
    }
    if element.name == "input" {
        let kind = element.attr("type").unwrap_or("text").to_ascii_lowercase();
        if matches!(
            kind.as_str(),
            "hidden" | "reset" | "button" | "submit" | "image"
        ) {
            return None;
        }
        if element.attr("readonly").is_some()
            && !matches!(
                kind.as_str(),
                "checkbox" | "radio" | "range" | "color" | "file"
            )
        {
            return None;
        }
        let value = state
            .control_values
            .get(&node)
            .map(String::as_str)
            .or_else(|| element.attr("value"))
            .unwrap_or("");
        let empty = match kind.as_str() {
            "checkbox" => !state.is_checked(element, node),
            "radio" => document
                .radio_group(node)
                .map(|group| {
                    group.iter().all(|&candidate| {
                        document
                            .element(candidate)
                            .is_none_or(|el| !state.is_checked(el, candidate))
                    })
                })
                .unwrap_or_else(|| !state.is_checked(element, node)),
            _ => value.is_empty(),
        };
        if element.attr("required").is_some() && empty {
            return Some(false);
        }
        if !empty {
            match kind.as_str() {
                "email" => {
                    if !css_valid_email(value, element.attr("multiple").is_some()) {
                        return Some(false);
                    }
                }
                "url" => {
                    if !css_valid_url(value) {
                        return Some(false);
                    }
                }
                "number" | "range" => {
                    let Ok(num) = value.trim().parse::<f64>() else {
                        return Some(false);
                    };
                    if !num.is_finite() {
                        return Some(false);
                    }
                    if let Some(min) = element
                        .attr("min")
                        .and_then(|s| s.trim().parse::<f64>().ok())
                        && num < min
                    {
                        return Some(false);
                    }
                    if let Some(max) = element
                        .attr("max")
                        .and_then(|s| s.trim().parse::<f64>().ok())
                        && num > max
                    {
                        return Some(false);
                    }
                }
                _ => {}
            }
            if !matches!(
                kind.as_str(),
                "checkbox" | "radio" | "range" | "color" | "file"
            ) {
                let len = value.encode_utf16().count();
                if let Some(min_len) = element
                    .attr("minlength")
                    .and_then(|s| s.trim().parse::<usize>().ok())
                    && len < min_len
                {
                    return Some(false);
                }
                if let Some(max_len) = element
                    .attr("maxlength")
                    .and_then(|s| s.trim().parse::<usize>().ok())
                    && len > max_len
                {
                    return Some(false);
                }
                if let Some(pattern) = element.attr("pattern")
                    && css_pattern_matches(pattern, value) == Some(false)
                {
                    return Some(false);
                }
            }
        }
        return Some(true);
    }
    if element.name == "textarea" {
        if element.attr("readonly").is_some() {
            return None;
        }
        let owned;
        let value = match state.control_values.get(&node) {
            Some(v) => v.as_str(),
            None => {
                owned = document.text_content(node);
                owned.as_str()
            }
        };
        if element.attr("required").is_some() && value.is_empty() {
            return Some(false);
        }
        if !value.is_empty() {
            let len = value.encode_utf16().count();
            if let Some(min_len) = element
                .attr("minlength")
                .and_then(|s| s.trim().parse::<usize>().ok())
                && len < min_len
            {
                return Some(false);
            }
            if let Some(max_len) = element
                .attr("maxlength")
                .and_then(|s| s.trim().parse::<usize>().ok())
                && len > max_len
            {
                return Some(false);
            }
        }
        return Some(true);
    }
    // select element
    if element.attr("required").is_some() {
        let multiple = element.attr("multiple").is_some();
        let size = element
            .attr("size")
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(1);
        let mut first_option = None;
        let mut has_valid_selection = false;
        for desc in document.descendants(node) {
            let Some(opt) = document.element(desc) else {
                continue;
            };
            if opt.name != "option" {
                continue;
            }
            let is_first = first_option.is_none();
            if is_first {
                first_option = Some(desc);
            }
            if state.is_checked(opt, desc) {
                let opt_val = opt
                    .attr("value")
                    .map(str::to_string)
                    .unwrap_or_else(|| document.text_content(desc));
                let is_placeholder = !multiple
                    && size <= 1
                    && is_first
                    && document.parent(desc) == Some(node)
                    && opt_val.is_empty();
                if !is_placeholder {
                    has_valid_selection = true;
                    break;
                }
            }
        }
        return Some(has_valid_selection);
    }
    Some(true)
}

fn css_valid_email(value: &str, multiple: bool) -> bool {
    let check_one = |part: &str| {
        let Some((local, domain)) = part.split_once('@') else {
            return false;
        };
        if local.is_empty()
            || domain.is_empty()
            || domain.contains('@')
            || local.chars().any(|c| {
                c.is_ascii_whitespace()
                    || !c.is_ascii()
                    || matches!(c, '"' | '(' | ')' | ',' | ':' | ';' | '<' | '>' | '[' | ']')
            })
            || domain.starts_with('.')
            || domain.ends_with('.')
            || domain.contains("..")
        {
            return false;
        }
        domain.split('.').all(|label| {
            !label.is_empty()
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
    };
    if multiple {
        let mut any = false;
        for part in value.split(',').map(str::trim) {
            any = true;
            if !check_one(part) {
                return false;
            }
        }
        any
    } else {
        check_one(value)
    }
}

fn css_valid_url(value: &str) -> bool {
    let Some((scheme, authority)) = value.split_once("://") else {
        return false;
    };
    !scheme.is_empty()
        && scheme.chars().enumerate().all(|(i, c)| {
            if i == 0 {
                c.is_ascii_alphabetic()
            } else {
                c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')
            }
        })
        && !authority.is_empty()
        && !authority.chars().any(char::is_whitespace)
}

fn css_pattern_matches(pattern: &str, value: &str) -> Option<bool> {
    if pattern.len() > 256 {
        return None;
    }
    #[derive(Clone)]
    enum Atom {
        Lit(char),
        Any,
        Class(Vec<(char, char)>, bool),
    }
    struct Tok {
        atom: Atom,
        min: usize,
        max: Option<usize>,
    }
    let chars: Vec<char> = pattern.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let atom = match chars[i] {
            '.' => {
                i += 1;
                Atom::Any
            }
            '\\' => {
                let esc = *chars.get(i + 1)?;
                i += 2;
                match esc {
                    'd' => Atom::Class(vec![('0', '9')], false),
                    'D' => Atom::Class(vec![('0', '9')], true),
                    'w' => Atom::Class(vec![('0', '9'), ('A', 'Z'), ('a', 'z'), ('_', '_')], false),
                    'W' => Atom::Class(vec![('0', '9'), ('A', 'Z'), ('a', 'z'), ('_', '_')], true),
                    's' => Atom::Class(
                        vec![('\t', '\t'), ('\n', '\n'), ('\r', '\r'), (' ', ' ')],
                        false,
                    ),
                    'S' => Atom::Class(
                        vec![('\t', '\t'), ('\n', '\n'), ('\r', '\r'), (' ', ' ')],
                        true,
                    ),
                    c => Atom::Lit(c),
                }
            }
            '[' => {
                i += 1;
                let neg = chars.get(i) == Some(&'^');
                if neg {
                    i += 1;
                }
                let mut ranges = Vec::new();
                while let Some(&c) = chars.get(i) {
                    if c == ']' {
                        i += 1;
                        break;
                    }
                    let start = if c == '\\' {
                        let e = *chars.get(i + 1)?;
                        i += 2;
                        e
                    } else {
                        i += 1;
                        c
                    };
                    if chars.get(i) == Some(&'-') && chars.get(i + 1).is_some_and(|&n| n != ']') {
                        i += 1;
                        let end = if chars[i] == '\\' {
                            let e = *chars.get(i + 1)?;
                            i += 2;
                            e
                        } else {
                            let e = chars[i];
                            i += 1;
                            e
                        };
                        ranges.push((start, end));
                    } else {
                        ranges.push((start, start));
                    }
                }
                if ranges.is_empty() {
                    return None;
                }
                Atom::Class(ranges, neg)
            }
            '(' | ')' | '|' | '^' | '$' => return None,
            c => {
                i += 1;
                Atom::Lit(c)
            }
        };
        let (min, max) = match chars.get(i) {
            Some('*') => {
                i += 1;
                (0, None)
            }
            Some('+') => {
                i += 1;
                (1, None)
            }
            Some('?') => {
                i += 1;
                (0, Some(1))
            }
            Some('{') => {
                let start = i + 1;
                let mut end = start;
                while end < chars.len() && chars[end] != '}' {
                    end += 1;
                }
                if end >= chars.len() {
                    return None;
                }
                let inner: String = chars[start..end].iter().collect();
                i = end + 1;
                if let Some((a, b)) = inner.split_once(',') {
                    let lo = a.trim().parse::<usize>().ok()?;
                    let hi = if b.trim().is_empty() {
                        None
                    } else {
                        Some(b.trim().parse::<usize>().ok()?)
                    };
                    (lo, hi)
                } else {
                    let n = inner.trim().parse::<usize>().ok()?;
                    (n, Some(n))
                }
            }
            _ => (1, Some(1)),
        };
        toks.push(Tok { atom, min, max });
    }
    let input: Vec<char> = value.chars().collect();
    fn atom_ok(atom: &Atom, c: char) -> bool {
        match atom {
            Atom::Lit(l) => *l == c,
            Atom::Any => c != '\n' && c != '\r',
            Atom::Class(ranges, neg) => {
                let hit = ranges.iter().any(|&(a, b)| c >= a && c <= b);
                hit != *neg
            }
        }
    }
    fn run(
        toks: &[Tok],
        input: &[char],
        ti: usize,
        ii: usize,
        memo: &mut HashMap<(usize, usize), bool>,
    ) -> bool {
        if let Some(&cached) = memo.get(&(ti, ii)) {
            return cached;
        }
        let ans = if ti == toks.len() {
            ii == input.len()
        } else {
            let tok = &toks[ti];
            let limit = tok
                .max
                .map_or(input.len() - ii, |m| m.min(input.len() - ii));
            let mut count = 0;
            while count < limit && atom_ok(&tok.atom, input[ii + count]) {
                count += 1;
            }
            let mut matched = false;
            if count >= tok.min {
                for take in (tok.min..=count).rev() {
                    if run(toks, input, ti + 1, ii + take, memo) {
                        matched = true;
                        break;
                    }
                }
            }
            matched
        };
        memo.insert((ti, ii), ans);
        ans
    }
    let mut memo = HashMap::default();
    Some(run(&toks, &input, 0, 0, &mut memo))
}

fn skip_selector_whitespace(source: &str, cursor: &mut usize) -> bool {
    let start = *cursor;
    while *cursor < source.len() && source.as_bytes()[*cursor].is_ascii_whitespace() {
        *cursor += 1;
    }
    *cursor > start
}

fn parse_compound_selector(source: &str, cursor: &mut usize) -> Result<CompoundSelector, String> {
    let mut selector = CompoundSelector {
        tag: None,
        id: None,
        classes: Vec::new(),
        class_bloom: 0,
        attributes: Vec::new(),
        pseudo_classes: Vec::new(),
        pseudo_element: None,
        shadow_pseudo: None,
        part_hover: false,
    };
    let start = *cursor;
    while *cursor < source.len() {
        match source.as_bytes()[*cursor] {
            b'#' => {
                if selector.shadow_pseudo.is_some() || selector.pseudo_element.is_some() {
                    return Err(format!(
                        "id selector cannot follow pseudo-element: {source}"
                    ));
                }
                *cursor += 1;
                selector.id = Some(parse_selector_name(source, cursor)?);
            }
            b'.' => {
                if selector.shadow_pseudo.is_some() || selector.pseudo_element.is_some() {
                    return Err(format!(
                        "class selector cannot follow pseudo-element: {source}"
                    ));
                }
                *cursor += 1;
                let class = parse_selector_name(source, cursor)?;
                selector.class_bloom |= crate::dom::class_bloom_mask(&class);
                selector.classes.push(class);
            }
            b':' => {
                *cursor += 1;
                let double = *cursor < source.len() && source.as_bytes()[*cursor] == b':';
                if double {
                    *cursor += 1;
                }
                let name = parse_selector_name(source, cursor)?.to_ascii_lowercase();
                if double && name == "slotted" {
                    if selector.shadow_pseudo.is_some() || selector.pseudo_element.is_some() {
                        return Err(format!("selector has two pseudo elements: {source}"));
                    }
                    if source.as_bytes().get(*cursor) != Some(&b'(') {
                        return Err(format!("::slotted requires an argument: {source}"));
                    }
                    let argument = parse_function_argument(source, cursor)?;
                    let trimmed = argument.trim();
                    let mut inner_cursor = 0;
                    let inner = parse_compound_selector(trimmed, &mut inner_cursor)?;
                    skip_selector_whitespace(trimmed, &mut inner_cursor);
                    if inner_cursor != trimmed.len()
                        || inner.pseudo_element.is_some()
                        || inner.shadow_pseudo.is_some()
                    {
                        return Err(format!("invalid ::slotted() selector: {source}"));
                    }
                    selector.shadow_pseudo = Some(ShadowPseudo::Slotted(Box::new(inner)));
                    continue;
                }
                if double && name == "part" {
                    if selector.shadow_pseudo.is_some() || selector.pseudo_element.is_some() {
                        return Err(format!("selector has two pseudo elements: {source}"));
                    }
                    if source.as_bytes().get(*cursor) != Some(&b'(') {
                        return Err(format!("::part requires an argument: {source}"));
                    }
                    let argument = parse_function_argument(source, cursor)?;
                    let trimmed = argument.trim();
                    let mut inner_cursor = 0;
                    let mut names = Vec::new();
                    while inner_cursor < trimmed.len() {
                        skip_selector_whitespace(trimmed, &mut inner_cursor);
                        if inner_cursor >= trimmed.len() {
                            break;
                        }
                        names.push(parse_selector_name(trimmed, &mut inner_cursor)?);
                        if inner_cursor < trimmed.len()
                            && !trimmed.as_bytes()[inner_cursor].is_ascii_whitespace()
                        {
                            return Err(format!("invalid ::part() argument: {source}"));
                        }
                    }
                    if names.is_empty() {
                        return Err(format!("empty ::part() selector: {source}"));
                    }
                    selector.shadow_pseudo = Some(ShadowPseudo::Part {
                        names,
                        pseudo_classes: Vec::new(),
                    });
                    continue;
                }
                let element = match name.as_str() {
                    "before" => Some(PseudoElement::Before),
                    "after" => Some(PseudoElement::After),
                    "placeholder" | "-webkit-input-placeholder" | "-moz-placeholder" => {
                        Some(PseudoElement::Placeholder)
                    }
                    "selection" | "-moz-selection" => Some(PseudoElement::Selection),
                    "marker" => Some(PseudoElement::Marker),
                    "-webkit-slider-runnable-track" => Some(PseudoElement::SliderTrack),
                    "-webkit-slider-thumb" => Some(PseudoElement::SliderThumb),
                    "-webkit-scrollbar" => Some(PseudoElement::Scrollbar),
                    "-webkit-scrollbar-track" => Some(PseudoElement::ScrollbarTrack),
                    "-webkit-scrollbar-thumb" => Some(PseudoElement::ScrollbarThumb),
                    "-webkit-scrollbar-corner" => Some(PseudoElement::ScrollbarCorner),
                    "backdrop" => Some(PseudoElement::Backdrop),
                    "first-line"
                    | "first-letter"
                    | "file-selector-button"
                    | "cue"
                    | "spelling-error"
                    | "grammar-error"
                    | "target-text"
                    | "highlight" => Some(PseudoElement::Unrendered),
                    vendor if double && vendor.starts_with('-') => Some(PseudoElement::Unrendered),
                    _ => None,
                };
                if let Some(element) = element {
                    if source.as_bytes().get(*cursor) == Some(&b'(') {
                        parse_function_argument(source, cursor)?;
                    }
                    if selector.pseudo_element.is_some() {
                        return Err(format!("selector has two pseudo elements: {source}"));
                    }
                    selector.pseudo_element = Some(element);
                    continue;
                }
                if double {
                    return Err(format!("unsupported pseudo element: ::{name}"));
                }
                // :hover after a part names the hovered part, not the hovered element
                if name == "hover"
                    && selector
                        .pseudo_element
                        .is_some_and(PseudoElement::is_control_part)
                {
                    selector.part_hover = true;
                    continue;
                }
                let functional = source.as_bytes().get(*cursor) == Some(&b'(');
                let pseudo = if name == "not" {
                    let argument = parse_function_argument(source, cursor)?;
                    PseudoClass::Not(Selector::parse_list(&argument)?)
                } else if functional && matches!(name.as_str(), "is" | "matches" | "-webkit-any") {
                    let argument = parse_function_argument(source, cursor)?;
                    PseudoClass::Is(Selector::parse_forgiving_list(&argument))
                } else if functional && name == "where" {
                    let argument = parse_function_argument(source, cursor)?;
                    PseudoClass::Where(Selector::parse_forgiving_list(&argument))
                } else if functional && name == "has" {
                    let argument = parse_function_argument(source, cursor)?;
                    PseudoClass::Has(parse_relative_list(&argument)?)
                } else if functional
                    && matches!(
                        name.as_str(),
                        "nth-child" | "nth-last-child" | "nth-of-type" | "nth-last-of-type"
                    )
                {
                    let argument = parse_function_argument(source, cursor)?;
                    let (pattern, of) = match split_nth_of_clause(&argument) {
                        Some((pat, sel_src)) if name.ends_with("child") => {
                            let list = Selector::parse_list(sel_src)?;
                            if list.iter().any(selector_contains_pseudo_element) {
                                return Err(format!(
                                    "pseudo-element disallowed inside :nth-child of: {source}"
                                ));
                            }
                            (pat, list)
                        }
                        _ => (argument.as_str(), Vec::new()),
                    };
                    let pattern = NthPattern::parse(pattern)?;
                    match name.as_str() {
                        "nth-child" => PseudoClass::NthChild(pattern, of),
                        "nth-last-child" => PseudoClass::NthLastChild(pattern, of),
                        "nth-of-type" => PseudoClass::NthOfType(pattern),
                        _ => PseudoClass::NthLastOfType(pattern),
                    }
                } else if name == "host" && source.as_bytes().get(*cursor) == Some(&b'(') {
                    let argument = parse_function_argument(source, cursor)?;
                    PseudoClass::Host(Selector::parse_list(&argument)?)
                } else if name == "host" {
                    PseudoClass::Host(Vec::new())
                } else {
                    match name.as_str() {
                        "root" => PseudoClass::Root,
                        "scope" => PseudoClass::Scope,
                        "hover" => PseudoClass::Hover,
                        // focus moved by the keyboard or by script shows a ring, so every
                        // focus is visible focus here
                        "focus" => PseudoClass::Focus,
                        "focus-visible" => PseudoClass::FocusVisible,
                        "focus-within" => PseudoClass::FocusWithin,
                        "active" => PseudoClass::Active,
                        "checked" => PseudoClass::Checked,
                        "indeterminate" => PseudoClass::Indeterminate,
                        "popover-open" => PseudoClass::PopoverOpen,
                        "disabled" => PseudoClass::Disabled,
                        "enabled" => PseudoClass::Enabled,
                        "first-child" => PseudoClass::FirstChild,
                        "last-child" => PseudoClass::LastChild,
                        "only-child" => PseudoClass::OnlyChild,
                        "first-of-type" => PseudoClass::FirstOfType,
                        "last-of-type" => PseudoClass::LastOfType,
                        "only-of-type" => PseudoClass::OnlyOfType,
                        "empty" => PseudoClass::Empty,
                        "placeholder-shown" => PseudoClass::PlaceholderShown,
                        "link" | "any-link" => PseudoClass::Link,
                        "visited" => PseudoClass::Visited,
                        "read-only" => PseudoClass::ReadOnly,
                        "read-write" => PseudoClass::ReadWrite,
                        "required" => PseudoClass::Required,
                        "optional" => PseudoClass::Optional,
                        "valid" => PseudoClass::Valid,
                        "invalid" => PseudoClass::Invalid,
                        "user-valid" => PseudoClass::UserValid,
                        "user-invalid" => PseudoClass::UserInvalid,
                        "defined" => PseudoClass::Defined,
                        "modal" => PseudoClass::Modal,
                        _ => return Err(format!("unsupported pseudo-class: :{name}")),
                    }
                };
                if selector.pseudo_element.is_some() {
                    return Err(format!(
                        "pseudo-class cannot follow pseudo-element: {source}"
                    ));
                }
                if let Some(shadow) = &mut selector.shadow_pseudo {
                    match shadow {
                        ShadowPseudo::Part { pseudo_classes, .. } => {
                            if !pseudo.allowed_after_part() {
                                return Err(format!(
                                    "structural pseudo-class disallowed after ::part(): {source}"
                                ));
                            }
                            pseudo_classes.push(pseudo);
                        }
                        ShadowPseudo::Slotted(_) => {
                            return Err(format!(
                                "pseudo-class cannot follow ::slotted(): {source}"
                            ));
                        }
                    }
                } else {
                    selector.pseudo_classes.push(pseudo);
                }
            }
            b'[' => {
                if selector.shadow_pseudo.is_some() || selector.pseudo_element.is_some() {
                    return Err(format!(
                        "attribute selector cannot follow pseudo-element: {source}"
                    ));
                }
                *cursor += 1;
                skip_selector_whitespace(source, cursor);
                let name = parse_selector_name(source, cursor)?;
                skip_selector_whitespace(source, cursor);
                let name = name.to_ascii_lowercase();
                let attribute = if *cursor < source.len() && source.as_bytes()[*cursor] == b']' {
                    *cursor += 1;
                    AttributeSelector::Exists(name)
                } else {
                    let rest = &source[*cursor..];
                    let (operator, width) = if rest.starts_with('=') {
                        (AttributeOperator::Equals, 1)
                    } else if rest.starts_with("~=") {
                        (AttributeOperator::Includes, 2)
                    } else if rest.starts_with("|=") {
                        (AttributeOperator::DashMatch, 2)
                    } else if rest.starts_with("^=") {
                        (AttributeOperator::Prefix, 2)
                    } else if rest.starts_with("$=") {
                        (AttributeOperator::Suffix, 2)
                    } else if rest.starts_with("*=") {
                        (AttributeOperator::Substring, 2)
                    } else {
                        return Err(format!("unsupported attribute selector: {source}"));
                    };
                    *cursor += width;
                    skip_selector_whitespace(source, cursor);
                    let value = parse_attribute_value(source, cursor)?;
                    skip_selector_whitespace(source, cursor);
                    let mut ignore_case = false;
                    if let Some(&flag) = source.as_bytes().get(*cursor)
                        && matches!(flag, b'i' | b'I' | b's' | b'S')
                    {
                        ignore_case = matches!(flag, b'i' | b'I');
                        *cursor += 1;
                        skip_selector_whitespace(source, cursor);
                    }
                    if *cursor >= source.len() || source.as_bytes()[*cursor] != b']' {
                        return Err(format!("unterminated attribute selector: {source}"));
                    }
                    *cursor += 1;
                    AttributeSelector::Match {
                        name,
                        operator,
                        value,
                        ignore_case,
                    }
                };
                selector.attributes.push(attribute);
            }
            b'*' => {
                if selector.shadow_pseudo.is_some() || selector.pseudo_element.is_some() {
                    return Err(format!(
                        "universal selector cannot follow pseudo-element: {source}"
                    ));
                }
                *cursor += 1;
            }
            byte if byte.is_ascii_whitespace() || matches!(byte, b'>' | b'+' | b'~') => break,
            _ => {
                if selector.tag.is_some()
                    || selector.shadow_pseudo.is_some()
                    || selector.pseudo_element.is_some()
                {
                    return Err(format!("invalid compound selector: {source}"));
                }
                selector.tag = Some(parse_selector_name(source, cursor)?.to_ascii_lowercase());
            }
        }
    }
    if *cursor == start {
        return Err(format!(
            "selector has no compound at byte {start}: {source}"
        ));
    }
    Ok(selector)
}

// an identifier as written: ids and classes keep their case, and backslash escapes and
// non-ASCII characters are part of the name
fn parse_selector_name(source: &str, cursor: &mut usize) -> Result<String, String> {
    let mut name = String::new();
    while let Some(character) = source[*cursor..].chars().next() {
        if character.is_ascii_alphanumeric()
            || matches!(character, '-' | '_')
            || !character.is_ascii()
        {
            name.push(character);
            *cursor += character.len_utf8();
        } else if character == '\\' {
            *cursor += 1;
            let hex = source[*cursor..]
                .chars()
                .take_while(char::is_ascii_hexdigit)
                .take(6)
                .collect::<String>();
            if hex.is_empty() {
                let Some(escaped) = source[*cursor..].chars().next() else {
                    break;
                };
                name.push(escaped);
                *cursor += escaped.len_utf8();
            } else {
                *cursor += hex.len();
                let code = u32::from_str_radix(&hex, 16).unwrap_or(0xfffd);
                name.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                if source[*cursor..].starts_with(' ') {
                    *cursor += 1;
                }
            }
        } else {
            break;
        }
    }
    if name.is_empty() {
        return Err(format!("selector component has no name: {source}"));
    }
    Ok(name)
}

// ignore nested parens, brackets, and quotes when splitting the top-level of clause
fn split_nth_of_clause(argument: &str) -> Option<(&str, &str)> {
    let bytes = argument.as_bytes();
    let mut depth_paren = 0_usize;
    let mut depth_bracket = 0_usize;
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'(' => depth_paren += 1,
            b')' => depth_paren = depth_paren.saturating_sub(1),
            b'[' => depth_bracket += 1,
            b']' => depth_bracket = depth_bracket.saturating_sub(1),
            b'o' | b'O'
                if depth_paren == 0
                    && depth_bracket == 0
                    && i > 0
                    && bytes[i - 1].is_ascii_whitespace()
                    && bytes.get(i + 1).is_some_and(|n| matches!(n, b'f' | b'F'))
                    && bytes.get(i + 2).is_some_and(|n| {
                        n.is_ascii_whitespace() || matches!(n, b'.' | b'#' | b'[' | b':' | b'*')
                    }) =>
            {
                return Some((argument[..i].trim(), argument[i + 2..].trim()));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn selector_contains_pseudo_element(selector: &Selector) -> bool {
    selector.parts.iter().any(|part| {
        part.compound.pseudo_element.is_some()
            || part.compound.shadow_pseudo.is_some()
            || part
                .compound
                .pseudo_classes
                .iter()
                .any(|c| c.inner().into_iter().any(selector_contains_pseudo_element))
    })
}

// the argument of :has(): relative selectors that may start with a combinator
fn parse_relative_list(source: &str) -> Result<Vec<RelativeSelector>, String> {
    split_selector_list(source)?
        .into_iter()
        .map(|part| {
            let part = part.trim();
            let (combinator, rest) = if let Some(rest) = part.strip_prefix('>') {
                (Combinator::Child, rest)
            } else if let Some(rest) = part.strip_prefix('+') {
                (Combinator::NextSibling, rest)
            } else if let Some(rest) = part.strip_prefix('~') {
                (Combinator::SubsequentSibling, rest)
            } else {
                (Combinator::Descendant, part)
            };
            let selector = Selector::parse(rest.trim())?;
            // selectors level 4 forbids nested :has() and pseudo-elements inside :has()
            if selector.mentions_has() || selector_contains_pseudo_element(&selector) {
                return Err(format!("invalid selector inside :has(): {source}"));
            }
            Ok(RelativeSelector {
                combinator,
                selector,
            })
        })
        .collect()
}

fn parse_attribute_value(source: &str, cursor: &mut usize) -> Result<String, String> {
    let Some(&first) = source.as_bytes().get(*cursor) else {
        return Err(format!("attribute selector has no value: {source}"));
    };
    let quote = matches!(first, b'\'' | b'"').then_some(first as char);
    if quote.is_some() {
        *cursor += 1;
    }
    let mut value = String::new();
    while let Some(character) = source[*cursor..].chars().next() {
        match (character, quote) {
            (found, Some(quote)) if found == quote => {
                *cursor += 1;
                return Ok(value);
            }
            (found, None) if found.is_ascii_whitespace() || found == ']' => break,
            ('\\', _) => {
                *cursor += 1;
                let hex = source[*cursor..]
                    .chars()
                    .take_while(char::is_ascii_hexdigit)
                    .take(6)
                    .collect::<String>();
                if !hex.is_empty() {
                    *cursor += hex.len();
                    let code = u32::from_str_radix(&hex, 16).unwrap_or(0xfffd);
                    value.push(
                        char::from_u32(code)
                            .filter(|_| code != 0)
                            .unwrap_or('\u{fffd}'),
                    );
                    if let Some(space) = source[*cursor..].chars().next()
                        && space.is_ascii_whitespace()
                    {
                        *cursor += space.len_utf8();
                    }
                } else if let Some(escaped) = source[*cursor..].chars().next() {
                    *cursor += escaped.len_utf8();
                    // an escaped newline inside a string continues it
                    if escaped != '\n' {
                        value.push(escaped);
                    }
                }
            }
            (other, _) => {
                value.push(other);
                *cursor += other.len_utf8();
            }
        }
    }
    match quote {
        Some(_) => Err(format!("unterminated attribute value: {source}")),
        None if value.is_empty() => Err(format!("attribute selector has no value: {source}")),
        None => Ok(value),
    }
}

// css fills a missing 0% or 100% keyframe with the element's own value for that property
fn normalize_keyframe_declarations(
    declarations: &[Declaration],
    writing_mode: WritingMode,
    rtl: bool,
) -> Vec<Declaration> {
    let mut normalized: Vec<Declaration> = Vec::with_capacity(declarations.len());
    let mut put = |property: String, value: String| {
        if let Some(existing) = normalized
            .iter_mut()
            .find(|entry| entry.property == property)
        {
            existing.value = value;
        } else {
            normalized.push(Declaration {
                property,
                value,
                important: false,
            });
        }
    };
    for declaration in declarations {
        for (longhand, value) in expand_declaration_for_motion(
            &declaration.property,
            &declaration.value,
            writing_mode,
            rtl,
        ) {
            put(longhand, value);
        }
    }
    normalized
}

fn with_synthesized_endpoints(
    keyframes: &Keyframes,
    base: &BTreeMap<String, String>,
    custom_properties: &BTreeMap<String, String>,
    writing_mode: WritingMode,
    rtl: bool,
) -> Keyframes {
    let mut stops: Vec<KeyframeStop> = keyframes
        .stops
        .iter()
        .map(|stop| KeyframeStop {
            progress: stop.progress,
            declarations: normalize_keyframe_declarations(&stop.declarations, writing_mode, rtl),
        })
        .collect();
    let animated: Vec<String> = {
        let mut properties: Vec<String> = stops
            .iter()
            .flat_map(|stop| stop.declarations.iter().map(|entry| entry.property.clone()))
            .collect();
        properties.sort();
        properties.dedup();
        properties
    };
    let endpoint = |progress: f32| KeyframeStop {
        progress,
        declarations: animated
            .iter()
            .filter_map(|property| {
                if property.starts_with("--") {
                    return custom_properties
                        .get(property)
                        .cloned()
                        .map(|value| Declaration {
                            property: property.clone(),
                            value,
                            important: false,
                        });
                }
                base.get(property)
                    .cloned()
                    .or_else(|| initial_animatable_value(property).map(str::to_string))
                    .map(|value| Declaration {
                        property: property.clone(),
                        value,
                        important: false,
                    })
            })
            .collect(),
    };
    if stops.first().is_none_or(|stop| stop.progress > 0.0) {
        stops.insert(0, endpoint(0.0));
    }
    if stops.last().is_none_or(|stop| stop.progress < 1.0) {
        stops.push(endpoint(1.0));
    }
    Keyframes {
        name: keyframes.name.clone(),
        stops,
    }
}

fn declaration_pairs(declarations: &[Declaration]) -> Vec<(String, String)> {
    declarations
        .iter()
        .map(|declaration| (declaration.property.clone(), declaration.value.clone()))
        .collect()
}

// colors, numbers, lengths and translate transforms blend, anything else steps at the midpoint
fn parse_keyframes(name: &str, body: &str) -> Option<Keyframes> {
    let name = name.trim().trim_matches(['"', '\'']).trim().to_string();
    if name.is_empty() {
        return None;
    }
    let mut stops = Vec::new();
    let mut cursor = 0;
    while let Some(relative_open) = body[cursor..].find('{') {
        let open = cursor + relative_open;
        let selector = body[cursor..open].trim().to_ascii_lowercase();
        let close = matching_brace(body, open).ok()?;
        let declarations =
            parse_declarations(&body[open + 1..close], Some(&mut Vec::new())).ok()?;
        cursor = close + 1;
        for stop in selector.split(',') {
            let stop = stop.trim();
            let progress = match stop {
                "from" => 0.0,
                "to" => 1.0,
                other => match other.strip_suffix('%') {
                    Some(percent) => percent.trim().parse::<f32>().ok()? / 100.0,
                    None => continue,
                },
            };
            stops.push(KeyframeStop {
                progress: progress.clamp(0.0, 1.0),
                declarations: declarations.clone(),
            });
        }
    }
    if stops.is_empty() {
        return None;
    }
    stops.sort_by(|left, right| {
        left.progress
            .partial_cmp(&right.progress)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Some(Keyframes { name, stops })
}

// transform accepts translate functions, and rotation, scale and skew remain gates
fn parse_translate(value: &str) -> Option<(Length, Length)> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("none") {
        return Some((Length::px(0.0), Length::px(0.0)));
    }
    let mut total = (Length::px(0.0), Length::px(0.0));
    let mut seen = false;
    for (name, arguments) in crate::transform::functions(value)? {
        let name = name.to_ascii_lowercase();
        let mut parts = arguments.into_iter();
        let first = parts.next().filter(|part| !part.is_empty())?;
        let second = parts.next();
        if parts.next().is_some() {
            return None;
        }
        let (x, y) = match name.as_str() {
            "translate" => (Some(first), second),
            "translatex" => (Some(first), None),
            "translatey" => (None, Some(first)),
            _ => return None,
        };
        if let Some(x) = x {
            total.0 = add_lengths(total.0, parse_length(x)?)?;
        }
        if let Some(y) = y {
            total.1 = add_lengths(total.1, parse_length(y)?)?;
        }
        seen = true;
    }
    seen.then_some(total)
}

fn add_lengths(left: Length, right: Length) -> Option<Length> {
    match (left.as_terms(), right.as_terms()) {
        (Some(left), Some(right)) => Some(Length::from_terms(left.plus(right))),
        _ => None,
    }
}

// transition: <property> <duration> [timing] [delay], repeated for each comma separated entry
#[derive(Clone, Copy, Debug)]
struct ParsedTransitionItem {
    properties: [Option<AnimatableProperty>; 2],
    duration: u64,
    delay: u64,
    timing: Timing,
    behavior: TransitionBehavior,
}

fn parse_transition_shorthand_items(
    value: &str,
    mode: WritingMode,
    rtl: bool,
) -> Vec<ParsedTransitionItem> {
    if value.trim().eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    let mut items = Vec::new();
    for entry in split_top_level(value) {
        let mut properties: Option<[Option<AnimatableProperty>; 2]> = None;
        let mut durations = Vec::new();
        let mut timing = Timing::EASE;
        let mut behavior = TransitionBehavior::Normal;
        for token in split_words(entry) {
            if token.starts_with("--") {
                if let Some(custom) = AnimatableProperty::custom(token) {
                    properties = Some([Some(custom), None]);
                } else if properties.is_none() {
                    properties = Some([None, None]);
                }
                continue;
            }
            let lowered = token.to_ascii_lowercase();
            if let Some(duration) = parse_duration(&lowered) {
                durations.push(duration);
            } else if let Some(parsed) = parse_timing(&lowered) {
                timing = parsed;
            } else if lowered == "allow-discrete" {
                behavior = TransitionBehavior::AllowDiscrete;
            } else if lowered == "normal" {
                behavior = TransitionBehavior::Normal;
            } else if lowered == "none" {
                properties = Some([None, None]);
            } else if let Some(resolved) = resolve_transition_targets(&lowered, mode, rtl) {
                properties = Some(resolved);
            } else if properties.is_none() {
                properties = Some([None, None]);
            }
        }
        // a missing property means all, as the shorthand's initial value does
        let properties = properties.unwrap_or([Some(AnimatableProperty::All), None]);
        items.push(ParsedTransitionItem {
            properties,
            duration: durations.first().copied().unwrap_or(0),
            delay: durations.get(1).copied().unwrap_or(0),
            timing,
            behavior,
        });
    }
    items
}

#[cfg(test)]
fn parse_transitions(value: &str) -> [Option<Transition>; MAX_TRANSITIONS] {
    let mut transitions = [None; MAX_TRANSITIONS];
    let mut next = 0;
    for item in parse_transition_shorthand_items(value, WritingMode::HorizontalTb, false) {
        if item.duration == 0 && item.delay == 0 {
            continue;
        }
        let allow_discrete = item.behavior == TransitionBehavior::AllowDiscrete;
        for property in item.properties.into_iter().flatten() {
            let property = if allow_discrete && property == AnimatableProperty::All {
                AnimatableProperty::AllDiscrete
            } else if !allow_discrete && property.is_discrete() {
                continue;
            } else {
                property
            };
            if next >= transitions.len() {
                break;
            }
            transitions[next] = Some(Transition {
                property,
                duration: item.duration,
                delay: item.delay,
                timing: item.timing,
            });
            next += 1;
        }
    }
    transitions
}

fn rules_use_scroll_timelines(rules: &[Rule]) -> bool {
    rules.iter().any(|rule| {
        rule.declarations.iter().any(|decl| {
            matches!(
                decl.property.as_str(),
                "animation-timeline"
                    | "scroll-timeline"
                    | "scroll-timeline-name"
                    | "view-timeline"
                    | "view-timeline-name"
                    | "timeline-scope"
            )
        })
    })
}

fn parse_animation(value: &str) -> Option<Animation> {
    let value = first_top_level_item(value).trim();
    if value.eq_ignore_ascii_case("none") {
        return None;
    }
    let mut name = None;
    let mut durations = Vec::new();
    let mut timing = Timing::EASE;
    let mut iterations = Some(1.0);
    let mut alternate = false;
    let mut reverse = false;
    let mut fill_backwards = false;
    let mut fill_forwards = false;
    for token in split_words(value) {
        let lowered = token.to_ascii_lowercase();
        if let Some(duration) = parse_duration(&lowered) {
            durations.push(duration);
            continue;
        }
        if let Some(parsed) = parse_timing(&lowered) {
            timing = parsed;
            continue;
        }
        match lowered.as_str() {
            "infinite" => iterations = None,
            "alternate" => {
                alternate = true;
                reverse = false;
            }
            "alternate-reverse" => {
                alternate = true;
                reverse = true;
            }
            "reverse" => {
                alternate = false;
                reverse = true;
            }
            "normal" => {
                alternate = false;
                reverse = false;
            }
            "forwards" => {
                fill_forwards = true;
                fill_backwards = false;
            }
            "backwards" => {
                fill_backwards = true;
                fill_forwards = false;
            }
            "both" => {
                fill_backwards = true;
                fill_forwards = true;
            }
            "none" | "running" | "paused" | "auto" => {}
            other => {
                if let Ok(count) = other.parse::<f32>() {
                    iterations = Some(count.max(0.0));
                } else if name.is_none() {
                    name = Some(token.to_string());
                }
            }
        }
    }
    Some(Animation {
        name: name?,
        duration: durations.first().copied().unwrap_or(0),
        delay: durations.get(1).copied().unwrap_or(0),
        timing,
        iterations,
        alternate,
        reverse,
        fill_backwards,
        fill_forwards,
    })
}

fn parse_duration(value: &str) -> Option<u64> {
    if let Some(milliseconds) = value.strip_suffix("ms") {
        return milliseconds
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(|value| value as u64);
    }
    if let Some(seconds) = value.strip_suffix('s') {
        return seconds
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(|value| (value * 1000.0) as u64);
    }
    None
}

// the next statement or block of a stylesheet or rule body, skipping strings, escapes and
// parenthesized text such as url(data:...;...) when looking for its end
enum CssItem<'a> {
    Statement(&'a str),
    Block { header: &'a str, body: &'a str },
}

fn next_css_item<'a>(source: &'a str, cursor: &mut usize) -> Option<Result<CssItem<'a>, String>> {
    let bytes = source.as_bytes();
    while *cursor < bytes.len() && (bytes[*cursor].is_ascii_whitespace() || bytes[*cursor] == b';')
    {
        *cursor += 1;
    }
    if *cursor >= bytes.len() {
        return None;
    }
    let start = *cursor;
    let mut depth = 0_usize;
    let mut quote = None;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(expected) = quote {
            if byte == b'\\' {
                index += 1;
            } else if byte == expected {
                quote = None;
            }
        } else {
            match byte {
                b'\\' => index += 1,
                b'"' | b'\'' => quote = Some(byte),
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth = depth.saturating_sub(1),
                b';' if depth == 0 => {
                    *cursor = index + 1;
                    return Some(Ok(CssItem::Statement(source[start..index].trim())));
                }
                b'{' if depth == 0 => {
                    return Some(match matching_brace(source, index) {
                        Ok(close) => {
                            *cursor = close + 1;
                            Ok(CssItem::Block {
                                header: source[start..index].trim(),
                                body: &source[index + 1..close],
                            })
                        }
                        Err(error) => {
                            *cursor = bytes.len();
                            Err(error)
                        }
                    });
                }
                _ => {}
            }
        }
        index += 1;
    }
    *cursor = bytes.len();
    Some(Ok(CssItem::Statement(source[start..].trim())))
}

fn matching_brace(source: &str, open: usize) -> Result<usize, String> {
    let bytes = source.as_bytes();
    let mut depth = 0_usize;
    let mut quote = None;
    let mut index = open;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(expected) = quote {
            if byte == b'\\' {
                index += 1;
            } else if byte == expected {
                quote = None;
            }
        } else {
            match byte {
                b'\\' => index += 1,
                b'"' | b'\'' => quote = Some(byte),
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(index);
                    }
                }
                _ => {}
            }
        }
        index += 1;
    }
    Err("stylesheet rule has no closing brace".to_string())
}

#[derive(Clone, Debug)]
struct ScopeBlock {
    // none when <scope-start> is omitted; some(empty) matches no roots
    start: Option<Vec<Selector>>,
    // none when no `to (...)` limit is given
    end: Option<Vec<Selector>>,
}

thread_local! {
    static ACTIVE_SCOPE_ROOT: std::cell::Cell<Option<NodeId>> = const { std::cell::Cell::new(None) };
}

struct ScopeRootGuard(Option<NodeId>);

impl ScopeRootGuard {
    fn enter(root: Option<NodeId>) -> Self {
        Self(ACTIVE_SCOPE_ROOT.with(|cell| cell.replace(root)))
    }
}

impl Drop for ScopeRootGuard {
    fn drop(&mut self) {
        ACTIVE_SCOPE_ROOT.with(|cell| cell.set(self.0));
    }
}

#[inline]
fn scope_proximity_bits(hops: usize) -> usize {
    let rank = 0xffff_usize.saturating_sub(hops.min(0xfffe));
    rank << (usize::BITS - 16)
}

fn rules_use_css_counters(rules: &[Rule]) -> bool {
    rules.iter().any(|rule| {
        rule.declarations.iter().any(|decl| {
            matches!(
                decl.property.as_str(),
                "counter-reset" | "counter-increment" | "counter-set"
            ) || (decl.property == "content"
                && (decl.value.to_ascii_lowercase().contains("counter(")
                    || decl.value.to_ascii_lowercase().contains("counters(")
                    || decl.value.to_ascii_lowercase().contains("attr(")))
        })
    })
}

fn rules_use_subgrid(rules: &[Rule]) -> bool {
    rules.iter().any(|rule| {
        rule.declarations.iter().any(|decl| {
            matches!(
                decl.property.as_str(),
                "grid-template-columns" | "grid-template-rows" | "grid-template" | "grid"
            ) && (decl
                .value
                .as_bytes()
                .windows(7)
                .any(|w| w.eq_ignore_ascii_case(b"subgrid"))
                || decl
                    .value
                    .as_bytes()
                    .windows(4)
                    .any(|w| w.eq_ignore_ascii_case(b"var("))
                || decl.value.trim().eq_ignore_ascii_case("inherit"))
        })
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn apply_all_reset(
    style: &mut Style,
    value: &str,
    parent_font_size: f32,
    parent_color: Color,
    parent_weight: FontWeight,
    parent_text_value: InheritedText,
) {
    match css_wide_keyword(value) {
        Some("initial") => {
            *style = Style::default_for(
                "",
                16.0,
                Color::BLACK,
                FontWeight::NORMAL,
                Default::default(),
            );
        }
        Some(_) => {
            *style = Style::default_for(
                "",
                parent_font_size,
                parent_color,
                parent_weight,
                parent_text_value,
            );
        }
        None => {}
    }
}

fn strip_content_alt_text(value: &str) -> &str {
    let bytes = value.as_bytes();
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b'/' if depth == 0 => return value[..i].trim(),
            _ => {}
        }
        i += 1;
    }
    value.trim()
}

fn strip_ci_fn<'a>(token: &'a str, name: &str) -> Option<&'a str> {
    let token = token.trim();
    if token.len() <= name.len() + 2 || !token.ends_with(')') {
        return None;
    }
    let head = token.get(..name.len())?;
    if !head.eq_ignore_ascii_case(name) || token.as_bytes().get(name.len()) != Some(&b'(') {
        return None;
    }
    Some(&token[name.len() + 1..token.len() - 1])
}

#[derive(Clone, Debug)]
enum RuleCondition {
    Media(Rc<MediaQueryList>),
    TypedMedia {
        screen: Rc<MediaQueryList>,
        print: Rc<MediaQueryList>,
    },
    Container(Rc<ContainerQuery>),
}

impl Rule {
    #[inline]
    fn applies(&self, document: &Document, node: NodeId, state: &StyleState) -> bool {
        if self.conditions.is_empty() {
            return true;
        }
        self.applies_conditions(document, node, state)
    }

    #[cold]
    fn applies_conditions(&self, document: &Document, node: NodeId, state: &StyleState) -> bool {
        self.conditions.iter().all(|condition| match condition {
            RuleCondition::Media(media) => media.matches(state),
            RuleCondition::TypedMedia { screen, print } => {
                if is_print_media() {
                    print.matches(state)
                } else {
                    screen.matches(state)
                }
            }
            RuleCondition::Container(query) => query.matches(document, node, state),
        })
    }
}

#[cold]
#[inline(never)]
fn match_scoped_predicate(
    scopes: &[Rc<ScopeBlock>],
    document: &Document,
    anchor: NodeId,
    state: &StyleState,
    mut matches: impl FnMut() -> bool,
) -> Option<usize> {
    // chain[0] is anchor, chain[hops] is the ancestor `hops` generations up
    let mut chain = Vec::with_capacity(8);
    let mut current = Some(anchor);
    while let Some(id) = current {
        if document.element(id).is_some() {
            chain.push(id);
        }
        current = document.parent(id);
    }
    if chain.is_empty() {
        return None;
    }
    match_nested_scopes_with(
        scopes,
        &chain,
        chain.len() - 1,
        document,
        state,
        &mut matches,
    )
}

fn match_scoped_rule(
    scopes: &[Rc<ScopeBlock>],
    selector: &Selector,
    document: &Document,
    node: NodeId,
    pseudo: Option<PseudoElement>,
    state: &StyleState,
) -> Option<usize> {
    match_scoped_predicate(scopes, document, node, state, || {
        selector.matches_checked(document, node, pseudo, state)
    })
}

fn match_nested_scopes_with(
    scopes: &[Rc<ScopeBlock>],
    chain: &[NodeId],
    max_hops: usize,
    document: &Document,
    state: &StyleState,
    matches: &mut impl FnMut() -> bool,
) -> Option<usize> {
    let (scope, rest) = scopes.split_first()?;
    let mut best: Option<usize> = None;
    for hops in 0..=max_hops {
        let candidate = chain[hops];
        let is_root = match &scope.start {
            Some(selectors) => selectors
                .iter()
                .any(|start| start.matches(document, candidate, None, state)),
            None => state.root.map_or_else(
                || document.document_element() == Some(candidate),
                |root| root == candidate,
            ),
        };
        if !is_root {
            continue;
        }
        let _guard = ScopeRootGuard::enter(Some(candidate));
        if let Some(limits) = &scope.end {
            // scoping limits exclude strict descendants matching the limit and their subtrees
            let excluded = chain[..hops].iter().any(|&desc| {
                limits
                    .iter()
                    .any(|limit| limit.matches(document, desc, None, state))
            });
            if excluded {
                continue;
            }
        }
        if rest.is_empty() {
            if matches() {
                return Some(hops);
            }
        } else if let Some(inner_hops) =
            match_nested_scopes_with(rest, chain, hops, document, state, matches)
        {
            best = Some(best.map_or(inner_hops, |current| current.min(inner_hops)));
            if inner_hops == 0 {
                return best;
            }
        }
    }
    best
}

// where parsed rules go, with the cascade layers in the order they first appeared
impl RuleSink<'_> {
    fn span(&self, slice: &str) -> Range<usize> {
        let start = slice.as_ptr() as usize - self.base;
        start..start + slice.len()
    }
}

struct RuleSink<'a> {
    rules: Vec<Rule>,
    keyframes: Vec<Keyframes>,
    layer_names: Vec<String>,
    // layer ids from lowest to highest precedence
    layer_order: Vec<usize>,
    anonymous_layers: usize,
    font_faces: Vec<FontFaceRule>,
    scope_chains: Vec<Box<[Rc<ScopeBlock>]>>,
    position_tries: Vec<PositionTryRule>,
    page_rules: Vec<PageRule>,
    counter_styles: Vec<CounterStyleRule>,
    registered_properties: BTreeMap<String, PropertyRegistration>,
    dropped: Option<&'a mut Vec<String>>,
    // where the text being parsed starts, so a slice of it gives its place
    base: usize,
}

// an @font-face rule: where a family's face for some weights and slant can be fetched
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FontFaceRule {
    pub(crate) family: String,
    // urls in order of preference, with formats this engine cannot read left out
    pub(crate) sources: Vec<String>,
    pub(crate) weights: Option<(u16, u16)>,
    pub(crate) italic: bool,
    pub(crate) ranges: Vec<(u32, u32)>,
}

fn parse_font_face(body: &str) -> Option<FontFaceRule> {
    let declarations = parse_declarations(body, Some(&mut Vec::new())).ok()?;
    let value = |name: &str| {
        declarations
            .iter()
            .rev()
            .find(|declaration| declaration.property == name)
            .map(|declaration| declaration.value.as_str())
    };
    let family = value("font-family")?
        .trim()
        .trim_matches(['"', '\''])
        .trim()
        .to_string();
    let sources = split_top_level(value("src")?)
        .into_iter()
        .filter_map(|source| {
            let source = source.trim();
            let url = source.strip_prefix("url(")?;
            let end = url.find(')')?;
            let format = source[4 + end + 1..].trim().to_ascii_lowercase();
            let readable = format.is_empty()
                || ["woff2", "woff", "truetype", "opentype", "collection"]
                    .iter()
                    .any(|kind| format.contains(kind));
            readable.then(|| url[..end].trim().trim_matches(['"', '\'']).to_string())
        })
        .collect::<Vec<_>>();
    if family.is_empty() || sources.is_empty() {
        return None;
    }
    // a missing, auto or unreadable font-weight leaves the range to the face itself
    let weights = value("font-weight").and_then(|weight| {
        let mut parts = weight
            .split_ascii_whitespace()
            .filter_map(|part| FontWeight::parse(part, FontWeight::NORMAL));
        match (parts.next(), parts.next()) {
            (Some(low), Some(high)) => Some((low.0.min(high.0), low.0.max(high.0))),
            (Some(single), None) => Some((single.0, single.0)),
            _ => None,
        }
    });
    let italic = value("font-style").is_some_and(|style| {
        let style = style.trim().to_ascii_lowercase();
        style.starts_with("italic") || style.starts_with("oblique")
    });
    let ranges = value("unicode-range").map_or_else(Vec::new, parse_unicode_ranges);
    Some(FontFaceRule {
        family,
        sources,
        weights,
        italic,
        ranges,
    })
}

// unicode-range: U+41, U+0-7F, U+4??
fn parse_unicode_ranges(value: &str) -> Vec<(u32, u32)> {
    value
        .split(',')
        .filter_map(|range| {
            let range = range.trim();
            let digits = range
                .strip_prefix("U+")
                .or_else(|| range.strip_prefix("u+"))?;
            let parse = |text: &str| u32::from_str_radix(text, 16).ok();
            if let Some((first, last)) = digits.split_once('-') {
                return Some((parse(first)?, parse(last)?));
            }
            if digits.contains('?') {
                return Some((
                    parse(&digits.replace('?', "0"))?,
                    parse(&digits.replace('?', "F"))?,
                ));
            }
            let point = parse(digits)?;
            Some((point, point))
        })
        .filter(|(first, last)| first <= last && *last <= 0x10FFFF)
        .collect()
}

// rewrites each url() in a stylesheet with what resolve makes of it, so rules keep pointing
// at what their own sheet meant once its text is merged with others
pub(crate) fn absolutize_urls(source: &str, resolve: &dyn Fn(&str) -> Option<String>) -> String {
    let mut output = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(start) = rest.find("url(") {
        let (before, after) = rest.split_at(start + 4);
        output.push_str(before);
        let Some(end) = after.find(')') else {
            rest = after;
            break;
        };
        let inner = after[..end].trim();
        let quote = inner
            .chars()
            .next()
            .filter(|character| matches!(character, '"' | '\''));
        let reference = inner.trim_matches(['"', '\'']);
        match resolve(reference)
            .filter(|_| !reference.starts_with("data:") && !reference.starts_with('#'))
        {
            Some(absolute) => {
                let quote = quote.map_or(String::new(), String::from);
                output.push_str(&format!("{quote}{absolute}{quote}"));
            }
            None => output.push_str(&after[..end]),
        }
        rest = &after[end..];
    }
    output.push_str(rest);
    output
}

impl RuleSink<'_> {
    fn drop_or_fail(&mut self, error: String) -> Result<(), String> {
        drop_or_fail(self.dropped.as_deref_mut(), error)
    }

    // a sublayer sits below its parent's own rules, after the sublayers before it
    fn layer(&mut self, name: &str) -> usize {
        if let Some(id) = self.layer_names.iter().position(|known| known == name) {
            return id;
        }
        let parent = name.rsplit_once('.').map(|(parent, _)| self.layer(parent));
        self.layer_names.push(name.to_string());
        let id = self.layer_names.len() - 1;
        match parent.and_then(|parent| self.layer_order.iter().position(|known| *known == parent)) {
            Some(position) => self.layer_order.insert(position, id),
            None => self.layer_order.push(id),
        }
        id
    }

    fn push_scope(&mut self, parent: u32, block: Rc<ScopeBlock>) -> u32 {
        let mut chain = if parent == 0 {
            Vec::with_capacity(1)
        } else {
            self.scope_chains[parent as usize - 1].to_vec()
        };
        chain.push(block);
        self.scope_chains.push(chain.into_boxed_slice());
        self.scope_chains.len() as u32
    }

    fn finish(mut self) -> ParsedSheet {
        let ranks = self
            .layer_order
            .iter()
            .enumerate()
            .map(|(rank, id)| (*id, rank as u32))
            .collect::<HashMap<_, _>>();
        for rule in &mut self.rules {
            rule.layer = if rule.layer == UNLAYERED {
                UNLAYERED
            } else {
                ranks
                    .get(&(rule.layer as usize))
                    .map_or(UNLAYERED - 1, |rank| rank + 1)
                    .min(UNLAYERED - 1)
            };
        }
        ParsedSheet {
            rules: self.rules,
            keyframes: self.keyframes,
            font_faces: self.font_faces,
            scope_chains: self.scope_chains,
            position_tries: self.position_tries,
            page_rules: self.page_rules,
            counter_styles: self.counter_styles,
            registered_properties: self.registered_properties,
        }
    }
}

#[derive(Clone, Default)]
struct RuleScope {
    conditions: Vec<RuleCondition>,
    scopes: u32,
    layer: Option<String>,
    // the selector of the style rule this text is nested in, and where it was written
    parent: Option<String>,
    parent_header: Range<usize>,
    starting_style: bool,
}

#[derive(Default)]
struct ParsedSheet {
    rules: Vec<Rule>,
    keyframes: Vec<Keyframes>,
    font_faces: Vec<FontFaceRule>,
    scope_chains: Vec<Box<[Rc<ScopeBlock>]>>,
    position_tries: Vec<PositionTryRule>,
    page_rules: Vec<PageRule>,
    counter_styles: Vec<CounterStyleRule>,
    registered_properties: BTreeMap<String, PropertyRegistration>,
}

fn parse_stylesheet(
    source: &str,
    dropped: Option<&mut Vec<String>>,
) -> Result<ParsedSheet, String> {
    let mut sink = RuleSink {
        rules: Vec::new(),
        keyframes: Vec::new(),
        layer_names: Vec::new(),
        layer_order: Vec::new(),
        anonymous_layers: 0,
        font_faces: Vec::new(),
        scope_chains: Vec::new(),
        position_tries: Vec::new(),
        page_rules: Vec::new(),
        counter_styles: Vec::new(),
        registered_properties: BTreeMap::new(),
        dropped,
        base: source.as_ptr() as usize,
    };
    parse_rules(source, &RuleScope::default(), &mut sink)?;
    Ok(sink.finish())
}

fn parse_rules(source: &str, scope: &RuleScope, sink: &mut RuleSink<'_>) -> Result<(), String> {
    let mut cursor = 0;
    while let Some(item) = next_css_item(source, &mut cursor) {
        match item {
            Err(error) => {
                sink.drop_or_fail(error)?;
                break;
            }
            Ok(CssItem::Statement(text)) => parse_statement(text, scope, sink)?,
            Ok(CssItem::Block { header, body }) => {
                if header.is_empty() {
                    sink.drop_or_fail("stylesheet rule has no selector".to_string())?;
                } else if header.starts_with('@') {
                    parse_at_rule(header, body, scope, sink)?;
                } else {
                    let selector = nest_selector(header, scope.parent.as_deref());
                    parse_rule_body(&selector, sink.span(header), body, scope, sink)?;
                }
            }
        }
    }
    Ok(())
}

fn parse_statement(text: &str, scope: &RuleScope, sink: &mut RuleSink<'_>) -> Result<(), String> {
    let (name, prelude) = at_rule_name(text);
    match name.as_deref() {
        // imports are fetched and spliced in before parsing; any left over cannot load
        Some("import" | "charset" | "namespace") => Ok(()),
        Some("layer") => {
            for layer in prelude
                .split(',')
                .map(str::trim)
                .filter(|layer| !layer.is_empty())
            {
                sink.layer(&scoped_layer(scope, layer));
            }
            Ok(())
        }
        _ => sink.drop_or_fail("stylesheet has text outside a rule".to_string()),
    }
}

fn at_rule_name(text: &str) -> (Option<String>, &str) {
    let Some(rest) = text.strip_prefix('@') else {
        return (None, text);
    };
    let end = rest
        .find(|character: char| character.is_whitespace() || matches!(character, '(' | '"' | '\''))
        .unwrap_or(rest.len());
    (Some(rest[..end].to_ascii_lowercase()), rest[end..].trim())
}

fn scoped_layer(scope: &RuleScope, name: &str) -> String {
    match &scope.layer {
        Some(parent) => format!("{parent}.{name}"),
        None => name.to_string(),
    }
}

fn parse_at_rule(
    header: &str,
    body: &str,
    scope: &RuleScope,
    sink: &mut RuleSink<'_>,
) -> Result<(), String> {
    let (name, prelude) = at_rule_name(header);
    let name = name.unwrap_or_default();
    let mut inner = scope.clone();
    match name.as_str() {
        "media" => {
            let screen = Rc::new(MediaQueryList::parse(prelude));
            let lower = prelude.to_ascii_lowercase();
            if lower.contains("print") || lower.contains("screen") {
                let rewritten = rewrite_media_query_for_print(prelude);
                let print = Rc::new(MediaQueryList::parse(&rewritten));
                inner
                    .conditions
                    .push(RuleCondition::TypedMedia { screen, print });
            } else {
                inner.conditions.push(RuleCondition::Media(screen));
            }
        }
        "container" => {
            inner
                .conditions
                .push(RuleCondition::Container(Rc::new(ContainerQuery::parse(
                    prelude,
                ))))
        }
        "scope" => {
            let resolved_prelude = match inner.parent.as_deref() {
                Some(parent) => {
                    replace_ampersand_outside_strings(prelude, &format!(":is({parent})")).0
                }
                None => prelude.to_string(),
            };
            let Some(mut block) = parse_scope_prelude(&resolved_prelude) else {
                return sink.drop_or_fail(format!("unsupported @scope prelude: {header}"));
            };
            if let Some(parent) = inner.parent.take()
                && block.start.is_none()
            {
                block.start = Selector::parse_list(&parent).ok();
            }
            inner.scopes = sink.push_scope(inner.scopes, Rc::new(block));
            return parse_scope_body(sink.span(header), body, &inner, sink);
        }
        "supports" => {
            if !crate::media::supports(prelude) {
                return Ok(());
            }
        }
        "layer" => {
            let layer = if prelude.is_empty() {
                sink.anonymous_layers += 1;
                format!(" anonymous {}", sink.anonymous_layers)
            } else {
                prelude.to_string()
            };
            let full = scoped_layer(scope, &layer);
            sink.layer(&full);
            inner.layer = Some(full);
        }
        "font-face" => {
            match parse_font_face(body) {
                Some(rule) => sink.font_faces.push(rule),
                None => sink.drop_or_fail(format!("unusable @font-face rule: {header}"))?,
            }
            return Ok(());
        }
        "keyframes" | "-webkit-keyframes" => {
            match parse_keyframes(prelude, body) {
                Some(frames) => sink.keyframes.push(frames),
                None => sink.drop_or_fail(format!("unsupported keyframes rule: {header}"))?,
            }
            return Ok(());
        }
        "position-try" => {
            match parse_position_try_rule(prelude, body) {
                Some(rule) => sink.position_tries.push(rule),
                None => sink.drop_or_fail(format!("unsupported @position-try rule: {header}"))?,
            }
            return Ok(());
        }
        "page" => {
            match parse_page_rule(prelude, body, &scope.conditions) {
                Some(rule) => sink.page_rules.push(rule),
                None => sink.drop_or_fail(format!("unsupported @page rule: {header}"))?,
            }
            return Ok(());
        }
        "counter-style" => {
            match parse_counter_style_rule(prelude, body) {
                Some(rule) => sink.counter_styles.push(rule),
                None => sink.drop_or_fail(format!("unsupported @counter-style rule: {header}"))?,
            }
            return Ok(());
        }
        "property" => {
            // invalid @property descriptors are silently ignored per css properties and values
            if let Some(reg) = parse_property_rule(prelude, body) {
                sink.registered_properties.insert(reg.name.clone(), reg);
            }
            return Ok(());
        }
        "starting-style" => {
            if !prelude.is_empty() {
                return sink.drop_or_fail(format!("unsupported @starting-style prelude: {header}"));
            }
            inner.starting_style = true;
        }
        _ => return sink.drop_or_fail(format!("unsupported at-rule: {header}")),
    }
    // inside a style rule, a conditional rule holds declarations for the same selector
    match inner.parent.clone() {
        Some(parent) => parse_rule_body(&parent, inner.parent_header.clone(), body, &inner, sink),
        None => parse_rules(body, &inner, sink),
    }
}

// rewrites media types in a query list so print evaluates through the existing screen matcher
fn rewrite_media_query_for_print(prelude: &str) -> String {
    split_top_level(prelude)
        .into_iter()
        .map(|branch| {
            let trimmed = branch.trim();
            if trimmed.starts_with('(') {
                return trimmed.to_string();
            }
            let mut parts = trimmed.splitn(2, char::is_whitespace);
            let first = parts.next().unwrap_or("");
            let rest = parts.next().unwrap_or("").trim();
            let first_lower = first.to_ascii_lowercase();
            let (prefix, media_type, tail) = if first_lower == "not" || first_lower == "only" {
                let mut inner = rest.splitn(2, char::is_whitespace);
                let second = inner.next().unwrap_or("");
                let tail = inner.next().unwrap_or("").trim();
                (Some(first), second, tail)
            } else {
                (None, first, rest)
            };
            let mapped = match media_type.to_ascii_lowercase().as_str() {
                "print" => "screen",
                "screen" => "speech",
                _ => media_type,
            };
            let mut out = String::new();
            if let Some(p) = prefix {
                out.push_str(p);
                out.push(' ');
            }
            out.push_str(mapped);
            if !tail.is_empty() {
                out.push(' ');
                out.push_str(tail);
            }
            out
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn parse_page_selector(raw: &str) -> Option<PageSelector> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(PageSelector::default());
    }
    let mut selector = PageSelector::default();
    let (name_part, pseudo_part) = match trimmed.find(':') {
        Some(idx) => (&trimmed[..idx], &trimmed[idx..]),
        None => (trimmed, ""),
    };
    let name_part = name_part.trim();
    if !name_part.is_empty() {
        if !is_valid_custom_ident(name_part) || name_part.eq_ignore_ascii_case("auto") {
            return None;
        }
        selector.name = Some(name_part.to_string());
    }
    if !pseudo_part.is_empty() {
        for piece in pseudo_part.split(':').skip(1) {
            match piece.trim().to_ascii_lowercase().as_str() {
                "first" => selector.first = true,
                "left" => selector.left = true,
                "right" => selector.right = true,
                "blank" => selector.blank = true,
                _ => return None,
            }
        }
    }
    Some(selector)
}

fn parse_page_size(value: &str) -> Option<PageSize> {
    const MM: f32 = 96.0 / 25.4;
    let named_size = |word: &str| -> Option<(f32, f32)> {
        Some(match word {
            "a5" => (148.0 * MM, 210.0 * MM),
            "a4" => (210.0 * MM, 297.0 * MM),
            "a3" => (297.0 * MM, 420.0 * MM),
            "b5" => (176.0 * MM, 250.0 * MM),
            "b4" => (250.0 * MM, 353.0 * MM),
            "jis-b5" => (182.0 * MM, 257.0 * MM),
            "jis-b4" => (257.0 * MM, 364.0 * MM),
            "letter" => (8.5 * 96.0, 11.0 * 96.0),
            "legal" => (8.5 * 96.0, 14.0 * 96.0),
            "ledger" => (11.0 * 96.0, 17.0 * 96.0),
            _ => return None,
        })
    };
    let words: Vec<String> = value
        .split_ascii_whitespace()
        .map(|w| w.to_ascii_lowercase())
        .collect();
    match words.as_slice() {
        [one] if one == "auto" => Some(PageSize::Auto),
        [one] if one == "portrait" => Some(PageSize::Portrait),
        [one] if one == "landscape" => Some(PageSize::Landscape),
        [one] => {
            if let Some((w, h)) = named_size(one) {
                return Some(PageSize::Explicit(w, h));
            }
            let len = parse_length(one)?.resolve(0.0, 16.0).filter(|v| *v > 0.0)?;
            Some(PageSize::Explicit(len, len))
        }
        [first, second] => {
            let orient = |word: &str| match word {
                "portrait" => Some(false),
                "landscape" => Some(true),
                _ => None,
            };
            if let Some((w, h)) = named_size(first)
                && let Some(is_landscape) = orient(second)
            {
                let (rw, rh) = if is_landscape {
                    (w.max(h), w.min(h))
                } else {
                    (w.min(h), w.max(h))
                };
                return Some(PageSize::Explicit(rw, rh));
            }
            if let Some(is_landscape) = orient(first)
                && let Some((w, h)) = named_size(second)
            {
                let (rw, rh) = if is_landscape {
                    (w.max(h), w.min(h))
                } else {
                    (w.min(h), w.max(h))
                };
                return Some(PageSize::Explicit(rw, rh));
            }
            let w = parse_length(first)?
                .resolve(0.0, 16.0)
                .filter(|v| *v > 0.0)?;
            let h = parse_length(second)?
                .resolve(0.0, 16.0)
                .filter(|v| *v > 0.0)?;
            Some(PageSize::Explicit(w, h))
        }
        _ => None,
    }
}

// strips nested margin-box at-rule blocks from an @page body before declaration parsing
fn strip_nested_blocks(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let bytes = body.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut at_start: Option<usize> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if depth == 0 && at_start.is_none() {
                out.push(b as char);
            }
            if b == b'\\' && i + 1 < bytes.len() {
                if depth == 0 && at_start.is_none() {
                    out.push(bytes[i + 1] as char);
                }
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
            if depth == 0 && at_start.is_none() {
                out.push(b as char);
            }
            i += 1;
            continue;
        }
        if depth == 0 && at_start.is_none() && b == b'@' {
            at_start = Some(i);
            i += 1;
            continue;
        }
        if b == b'{' {
            depth += 1;
            i += 1;
            continue;
        }
        if b == b'}' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                at_start = None;
                out.push(';');
            }
            i += 1;
            continue;
        }
        if depth == 0 && at_start.is_none() {
            out.push(b as char);
        } else if depth == 0 && b == b';' {
            at_start = None;
        }
        i += 1;
    }
    out
}

fn parse_page_rule(prelude: &str, body: &str, conditions: &[RuleCondition]) -> Option<PageRule> {
    let selectors = if prelude.trim().is_empty() {
        vec![PageSelector::default()]
    } else {
        prelude
            .split(',')
            .map(parse_page_selector)
            .collect::<Option<Vec<_>>>()?
    };
    let flat_body = strip_nested_blocks(body);
    let declarations = parse_declarations(&flat_body, Some(&mut Vec::new())).ok()?;
    let mut rule = PageRule {
        selectors,
        conditions: conditions.to_vec(),
        size: None,
        margin_top: None,
        margin_right: None,
        margin_bottom: None,
        margin_left: None,
        background: None,
    };
    for decl in declarations {
        match decl.property.as_str() {
            "size" => {
                if let Some(size) = parse_page_size(&decl.value) {
                    rule.size = Some(size);
                }
            }
            "margin" => {
                let edges = parse_edges(&decl.value);
                rule.margin_top = Some(edges.top);
                rule.margin_right = Some(edges.right);
                rule.margin_bottom = Some(edges.bottom);
                rule.margin_left = Some(edges.left);
            }
            "margin-top" => {
                if let Some(len) = parse_length(&decl.value) {
                    rule.margin_top = Some(len);
                }
            }
            "margin-right" => {
                if let Some(len) = parse_length(&decl.value) {
                    rule.margin_right = Some(len);
                }
            }
            "margin-bottom" => {
                if let Some(len) = parse_length(&decl.value) {
                    rule.margin_bottom = Some(len);
                }
            }
            "margin-left" => {
                if let Some(len) = parse_length(&decl.value) {
                    rule.margin_left = Some(len);
                }
            }
            "background" | "background-color" => {
                if let Some(color) = parse_color(&decl.value) {
                    rule.background = Some(color);
                }
            }
            _ => {}
        }
    }
    Some(rule)
}

fn parse_counter_symbol(token: &str) -> Option<String> {
    let token = token.trim();
    if let Some(s) = parse_css_string(token) {
        return Some(s);
    }
    is_valid_custom_ident(token).then(|| token.to_string())
}

fn parse_counter_style_rule(prelude: &str, body: &str) -> Option<CounterStyleRule> {
    let name = prelude.trim();
    if !is_valid_custom_ident(name) || name.eq_ignore_ascii_case("none") {
        return None;
    }
    let declarations = parse_declarations(body, Some(&mut Vec::new())).ok()?;
    let mut system = CounterSystem::Symbolic;
    let mut symbols: Vec<String> = Vec::new();
    let mut has_symbols = false;
    let mut additive_symbols: Vec<(i32, String)> = Vec::new();
    let mut has_additive = false;
    let mut negative: Option<(String, String)> = None;
    let mut prefix: Option<String> = None;
    let mut suffix: Option<String> = None;
    let mut range: Option<Vec<(Option<i32>, Option<i32>)>> = None;
    let mut pad: Option<(usize, String)> = None;
    let mut fallback: Option<String> = None;
    for decl in declarations {
        let val = decl.value.trim();
        match decl.property.as_str() {
            "system" => {
                let tokens = split_css_tokens(val);
                let parsed = match tokens.as_slice() {
                    [kind] => match kind.to_ascii_lowercase().as_str() {
                        "cyclic" => Some(CounterSystem::Cyclic),
                        "numeric" => Some(CounterSystem::Numeric),
                        "alphabetic" => Some(CounterSystem::Alphabetic),
                        "symbolic" => Some(CounterSystem::Symbolic),
                        "additive" => Some(CounterSystem::Additive),
                        "fixed" => Some(CounterSystem::Fixed(1)),
                        _ => None,
                    },
                    [kind, arg] if kind.eq_ignore_ascii_case("fixed") => {
                        arg.parse::<i32>().ok().map(CounterSystem::Fixed)
                    }
                    [kind, base] if kind.eq_ignore_ascii_case("extends") => {
                        if is_valid_custom_ident(base) && !base.eq_ignore_ascii_case("none") {
                            Some(CounterSystem::Extends((*base).to_string()))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(sys) = parsed {
                    system = sys;
                }
            }
            "symbols" => {
                let tokens = split_css_tokens(val);
                let parsed: Option<Vec<String>> =
                    tokens.into_iter().map(parse_counter_symbol).collect();
                if let Some(list) = parsed
                    && !list.is_empty()
                {
                    symbols = list;
                    has_symbols = true;
                }
            }
            "additive-symbols" => {
                let mut pairs = Vec::new();
                let mut valid = true;
                let mut prev_weight: Option<i32> = None;
                for segment in split_top_level(val) {
                    let tokens = split_css_tokens(segment.trim());
                    let pair = match tokens.as_slice() {
                        [a, b] => {
                            if let Ok(w) = a.parse::<i32>()
                                && w >= 0
                                && let Some(s) = parse_counter_symbol(b)
                            {
                                Some((w, s))
                            } else if let Ok(w) = b.parse::<i32>()
                                && w >= 0
                                && let Some(s) = parse_counter_symbol(a)
                            {
                                Some((w, s))
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    let Some((w, s)) = pair else {
                        valid = false;
                        break;
                    };
                    if let Some(prev) = prev_weight
                        && w >= prev
                    {
                        valid = false;
                        break;
                    }
                    prev_weight = Some(w);
                    pairs.push((w, s));
                }
                if valid && !pairs.is_empty() {
                    additive_symbols = pairs;
                    has_additive = true;
                }
            }
            "negative" => {
                let tokens = split_css_tokens(val);
                match tokens.as_slice() {
                    [pre] => {
                        if let Some(pre) = parse_counter_symbol(pre) {
                            negative = Some((pre, String::new()));
                        }
                    }
                    [pre, suf] => {
                        if let (Some(pre), Some(suf)) =
                            (parse_counter_symbol(pre), parse_counter_symbol(suf))
                        {
                            negative = Some((pre, suf));
                        }
                    }
                    _ => {}
                }
            }
            "prefix" => {
                let tokens = split_css_tokens(val);
                if let [one] = tokens.as_slice()
                    && let Some(sym) = parse_counter_symbol(one)
                {
                    prefix = Some(sym);
                }
            }
            "suffix" => {
                let tokens = split_css_tokens(val);
                if let [one] = tokens.as_slice()
                    && let Some(sym) = parse_counter_symbol(one)
                {
                    suffix = Some(sym);
                }
            }
            "range" => {
                if val.eq_ignore_ascii_case("auto") {
                    range = None;
                } else {
                    let mut ranges = Vec::new();
                    let mut valid = true;
                    for seg in val.split(',') {
                        let words: Vec<&str> = seg.split_ascii_whitespace().collect();
                        let [lo_s, hi_s] = words.as_slice() else {
                            valid = false;
                            break;
                        };
                        let parse_bound = |s: &str| -> Option<Option<i32>> {
                            if s.eq_ignore_ascii_case("infinite") {
                                Some(None)
                            } else {
                                s.parse::<i32>().ok().map(Some)
                            }
                        };
                        let (Some(lo), Some(hi)) = (parse_bound(lo_s), parse_bound(hi_s)) else {
                            valid = false;
                            break;
                        };
                        if let (Some(l), Some(h)) = (lo, hi)
                            && l > h
                        {
                            valid = false;
                            break;
                        }
                        ranges.push((lo, hi));
                    }
                    if valid && !ranges.is_empty() {
                        range = Some(ranges);
                    }
                }
            }
            "pad" => {
                let tokens = split_css_tokens(val);
                if let [a, b] = tokens.as_slice() {
                    if let Ok(w) = a.parse::<i32>()
                        && w >= 0
                        && let Some(s) = parse_counter_symbol(b)
                    {
                        pad = Some((w as usize, s));
                    } else if let Ok(w) = b.parse::<i32>()
                        && w >= 0
                        && let Some(s) = parse_counter_symbol(a)
                    {
                        pad = Some((w as usize, s));
                    }
                }
            }
            "fallback" => {
                if is_valid_custom_ident(val) && !val.eq_ignore_ascii_case("none") {
                    fallback = Some(val.to_string());
                }
            }
            "speak-as" => {}
            _ => {}
        }
    }
    match &system {
        CounterSystem::Extends(_) if has_symbols || has_additive => return None,
        CounterSystem::Cyclic | CounterSystem::Fixed(_) | CounterSystem::Symbolic
            if symbols.is_empty() =>
        {
            return None;
        }
        CounterSystem::Numeric | CounterSystem::Alphabetic if symbols.len() < 2 => return None,
        CounterSystem::Additive if additive_symbols.is_empty() => return None,
        _ => {}
    }
    Some(CounterStyleRule {
        name: name.to_string(),
        system,
        symbols,
        additive_symbols,
        negative,
        prefix,
        suffix,
        range,
        pad,
        fallback,
    })
}

fn parse_column_count(value: &str) -> Option<Option<u32>> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("auto") {
        return Some(None);
    }
    let count = trimmed.parse::<i32>().ok()?;
    (count >= 1).then_some(Some(count as u32))
}

fn parse_column_width(value: &str) -> Option<Length> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("auto") {
        return Some(Length::Auto);
    }
    let len = parse_length(trimmed)?;
    if let Length::Px(px) = len
        && px < 0.0
    {
        return None;
    }
    Some(len)
}

fn parse_columns_shorthand(value: &str) -> Option<(Length, Option<u32>)> {
    let words = split_words(value);
    if words.is_empty() || words.len() > 2 {
        return None;
    }
    let mut width: Option<Length> = None;
    let mut count: Option<Option<u32>> = None;
    let mut auto_count = 0usize;
    for word in words {
        if word.eq_ignore_ascii_case("auto") {
            auto_count += 1;
            continue;
        }
        if count.is_none()
            && let Some(c) = parse_column_count(word)
        {
            count = Some(c);
            continue;
        }
        if width.is_none()
            && let Some(w) = parse_column_width(word)
        {
            width = Some(w);
            continue;
        }
        return None;
    }
    let assigned = usize::from(width.is_some()) + usize::from(count.is_some()) + auto_count;
    if assigned == 0 || assigned > 2 {
        return None;
    }
    Some((width.unwrap_or(Length::Auto), count.flatten()))
}

fn parse_line_width(word: &str) -> Option<Length> {
    match word.trim().to_ascii_lowercase().as_str() {
        "thin" => Some(Length::px(1.0)),
        "medium" => Some(Length::px(3.0)),
        "thick" => Some(Length::px(5.0)),
        _ => {
            let len = parse_length(word)?;
            if matches!(len, Length::Auto) {
                return None;
            }
            Some(len)
        }
    }
}

fn parse_column_rule_shorthand(value: &str) -> Option<(Length, BorderStyle, Option<Color>)> {
    let words = split_words(value);
    if words.is_empty() || words.len() > 3 {
        return None;
    }
    let mut width: Option<Length> = None;
    let mut style: Option<BorderStyle> = None;
    let mut color: Option<Option<Color>> = None;
    for word in words {
        if style.is_none()
            && let Some(parsed) = BorderStyle::parse(word)
        {
            style = Some(parsed);
            continue;
        }
        if width.is_none()
            && let Some(parsed) = parse_line_width(word)
        {
            width = Some(parsed);
            continue;
        }
        if color.is_none() {
            if word.eq_ignore_ascii_case("currentcolor") {
                color = Some(None);
                continue;
            }
            if let Some(parsed) = parse_color(word) {
                color = Some(Some(parsed));
                continue;
            }
        }
        return None;
    }
    Some((
        width.unwrap_or(Length::px(3.0)),
        style.unwrap_or(BorderStyle::None),
        color.flatten(),
    ))
}

fn parse_counter_ops(value: &str, default_val: i32) -> Option<Vec<CounterOp>> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    let tokens = split_css_tokens(trimmed);
    if tokens.is_empty() {
        return None;
    }
    let mut ops = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let name = tokens[i];
        if !is_valid_custom_ident(name) || name.eq_ignore_ascii_case("none") {
            return None;
        }
        i += 1;
        let val = if i < tokens.len()
            && let Ok(parsed) = tokens[i].parse::<i32>()
        {
            i += 1;
            parsed
        } else {
            default_val
        };
        ops.push(CounterOp {
            name: name.to_string(),
            value: val,
        });
    }
    Some(ops)
}

fn is_dashed_ident(token: &str) -> bool {
    let Some(rest) = token.strip_prefix("--") else {
        return false;
    };
    !rest.is_empty()
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_') || !c.is_ascii())
}

fn parse_dashed_ident_list(value: &str, allow_whitespace: bool) -> Option<Vec<String>> {
    let mut names = Vec::new();
    for segment in value.split(',') {
        let segment = segment.trim();
        if segment.is_empty() {
            return None;
        }
        if allow_whitespace {
            for word in segment.split_ascii_whitespace() {
                if !is_dashed_ident(word) {
                    return None;
                }
                if !names.iter().any(|existing| existing == word) {
                    names.push(word.to_string());
                }
            }
        } else {
            if !is_dashed_ident(segment) {
                return None;
            }
            if !names.iter().any(|existing| existing == segment) {
                names.push(segment.to_string());
            }
        }
    }
    (!names.is_empty()).then_some(names)
}

fn parse_anchor_names(value: &str) -> Option<Vec<String>> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    parse_dashed_ident_list(trimmed, false)
}

fn parse_anchor_scope(value: &str) -> Option<AnchorScope> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(AnchorScope::None);
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return Some(AnchorScope::All);
    }
    parse_dashed_ident_list(trimmed, true).map(AnchorScope::Names)
}

fn parse_position_anchor(value: &str) -> Option<PositionAnchor> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("auto") {
        return Some(PositionAnchor::Auto);
    }
    if trimmed.eq_ignore_ascii_case("normal") {
        return Some(PositionAnchor::Normal);
    }
    is_dashed_ident(trimmed).then(|| PositionAnchor::Named(trimmed.to_string()))
}

impl PositionAreaToken {
    fn parse(token: &str) -> Option<Self> {
        Some(match token.to_ascii_lowercase().as_str() {
            "top" => Self::Top,
            "bottom" => Self::Bottom,
            "left" => Self::Left,
            "right" => Self::Right,
            "center" => Self::Center,
            "span-all" => Self::SpanAll,
            "span-top" => Self::SpanTop,
            "span-bottom" => Self::SpanBottom,
            "span-left" => Self::SpanLeft,
            "span-right" => Self::SpanRight,
            "y-start" => Self::YStart,
            "y-end" => Self::YEnd,
            "span-y-start" => Self::SpanYStart,
            "span-y-end" => Self::SpanYEnd,
            "x-start" => Self::XStart,
            "x-end" => Self::XEnd,
            "span-x-start" => Self::SpanXStart,
            "span-x-end" => Self::SpanXEnd,
            "block-start" => Self::BlockStart,
            "block-end" => Self::BlockEnd,
            "span-block-start" => Self::SpanBlockStart,
            "span-block-end" => Self::SpanBlockEnd,
            "inline-start" => Self::InlineStart,
            "inline-end" => Self::InlineEnd,
            "span-inline-start" => Self::SpanInlineStart,
            "span-inline-end" => Self::SpanInlineEnd,
            "self-block-start" => Self::SelfBlockStart,
            "self-block-end" => Self::SelfBlockEnd,
            "span-self-block-start" => Self::SpanSelfBlockStart,
            "span-self-block-end" => Self::SpanSelfBlockEnd,
            "self-inline-start" => Self::SelfInlineStart,
            "self-inline-end" => Self::SelfInlineEnd,
            "span-self-inline-start" => Self::SpanSelfInlineStart,
            "span-self-inline-end" => Self::SpanSelfInlineEnd,
            "start" => Self::Start,
            "end" => Self::End,
            "span-start" => Self::SpanStart,
            "span-end" => Self::SpanEnd,
            "self-start" => Self::SelfStart,
            "self-end" => Self::SelfEnd,
            "span-self-start" => Self::SpanSelfStart,
            "span-self-end" => Self::SpanSelfEnd,
            _ => return None,
        })
    }

    // 0 = physical horizontal, 1 = physical vertical, 2 = logical block, 3 = logical inline, 4 = self block, 5 = self inline, 6 = shared/ambiguous
    fn axis_group(self) -> u8 {
        match self {
            Self::Left
            | Self::Right
            | Self::SpanLeft
            | Self::SpanRight
            | Self::XStart
            | Self::XEnd
            | Self::SpanXStart
            | Self::SpanXEnd => 0,
            Self::Top
            | Self::Bottom
            | Self::SpanTop
            | Self::SpanBottom
            | Self::YStart
            | Self::YEnd
            | Self::SpanYStart
            | Self::SpanYEnd => 1,
            Self::BlockStart | Self::BlockEnd | Self::SpanBlockStart | Self::SpanBlockEnd => 2,
            Self::InlineStart | Self::InlineEnd | Self::SpanInlineStart | Self::SpanInlineEnd => 3,
            Self::SelfBlockStart
            | Self::SelfBlockEnd
            | Self::SpanSelfBlockStart
            | Self::SpanSelfBlockEnd => 4,
            Self::SelfInlineStart
            | Self::SelfInlineEnd
            | Self::SpanSelfInlineStart
            | Self::SpanSelfInlineEnd => 5,
            Self::Center
            | Self::SpanAll
            | Self::Start
            | Self::End
            | Self::SpanStart
            | Self::SpanEnd
            | Self::SelfStart
            | Self::SelfEnd
            | Self::SpanSelfStart
            | Self::SpanSelfEnd => 6,
        }
    }

    fn is_ambiguous(self) -> bool {
        self.axis_group() == 6
    }

    // maps start/end/span/center into track line range (0..=3) given whether axis start is physical low edge
    fn to_span(self, start_is_low: bool) -> (u8, u8) {
        let low = |start: bool| if start { (0, 1) } else { (2, 3) };
        let span_low = |start: bool| if start { (0, 2) } else { (1, 3) };
        match self {
            Self::Top | Self::Left => (0, 1),
            Self::Bottom | Self::Right => (2, 3),
            Self::SpanTop | Self::SpanLeft => (0, 2),
            Self::SpanBottom | Self::SpanRight => (1, 3),
            Self::Center => (1, 2),
            Self::SpanAll => (0, 3),
            Self::XStart
            | Self::YStart
            | Self::BlockStart
            | Self::InlineStart
            | Self::SelfBlockStart
            | Self::SelfInlineStart
            | Self::Start
            | Self::SelfStart => low(start_is_low),
            Self::XEnd
            | Self::YEnd
            | Self::BlockEnd
            | Self::InlineEnd
            | Self::SelfBlockEnd
            | Self::SelfInlineEnd
            | Self::End
            | Self::SelfEnd => low(!start_is_low),
            Self::SpanXStart
            | Self::SpanYStart
            | Self::SpanBlockStart
            | Self::SpanInlineStart
            | Self::SpanSelfBlockStart
            | Self::SpanSelfInlineStart
            | Self::SpanStart
            | Self::SpanSelfStart => span_low(start_is_low),
            Self::SpanXEnd
            | Self::SpanYEnd
            | Self::SpanBlockEnd
            | Self::SpanInlineEnd
            | Self::SpanSelfBlockEnd
            | Self::SpanSelfInlineEnd
            | Self::SpanEnd
            | Self::SpanSelfEnd => span_low(!start_is_low),
        }
    }
}

impl PositionArea {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let words: Vec<&str> = value.split_ascii_whitespace().collect();
        match words.as_slice() {
            [one] => {
                let first = PositionAreaToken::parse(one)?;
                Some(Self {
                    first,
                    second: None,
                })
            }
            [one, two] => {
                let a = PositionAreaToken::parse(one)?;
                let b = PositionAreaToken::parse(two)?;
                let (ga, gb) = (a.axis_group(), b.axis_group());
                // reject incompatible axis combinations such as `top bottom` or `top block-start`
                let valid = matches!(
                    (ga, gb),
                    (0, 1) | (1, 0) | (2, 3) | (3, 2) | (4, 5) | (5, 4) | (6, _) | (_, 6)
                );
                valid.then_some(Self {
                    first: a,
                    second: Some(b),
                })
            }
            _ => None,
        }
    }

    pub(crate) fn resolve(
        self,
        cb_wm: WritingMode,
        cb_rtl: bool,
        self_wm: WritingMode,
        self_rtl: bool,
    ) -> ResolvedPositionArea {
        let (x_start_low, y_start_low) = physical_axis_starts(cb_wm, cb_rtl);
        let (cb_block_is_x, cb_block_low, cb_inline_low) = logical_axis_info(cb_wm, cb_rtl);
        let (self_block_is_x, self_block_low, self_inline_low) =
            logical_axis_info(self_wm, self_rtl);

        let resolve_token =
            |token: PositionAreaToken, fallback_is_block: bool| -> (bool, (u8, u8)) {
                match token.axis_group() {
                    0 => (true, token.to_span(x_start_low)),
                    1 => (false, token.to_span(y_start_low)),
                    2 => (cb_block_is_x, token.to_span(cb_block_low)),
                    3 => (!cb_block_is_x, token.to_span(cb_inline_low)),
                    4 => (self_block_is_x, token.to_span(self_block_low)),
                    5 => (!self_block_is_x, token.to_span(self_inline_low)),
                    _ => {
                        let is_self = matches!(
                            token,
                            PositionAreaToken::SelfStart
                                | PositionAreaToken::SelfEnd
                                | PositionAreaToken::SpanSelfStart
                                | PositionAreaToken::SpanSelfEnd
                        );
                        let (block_is_x, block_low, inline_low) = if is_self {
                            (self_block_is_x, self_block_low, self_inline_low)
                        } else {
                            (cb_block_is_x, cb_block_low, cb_inline_low)
                        };
                        if fallback_is_block {
                            (block_is_x, token.to_span(block_low))
                        } else {
                            (!block_is_x, token.to_span(inline_low))
                        }
                    }
                }
            };

        let mut x = (0, 3);
        let mut y = (0, 3);
        match self.second {
            None => {
                if self.first.is_ambiguous() {
                    let (bx, bspan) = resolve_token(self.first, true);
                    let (_, ispan) = resolve_token(self.first, false);
                    if bx {
                        x = bspan;
                        y = ispan;
                    } else {
                        y = bspan;
                        x = ispan;
                    }
                } else {
                    let (is_x, span) = resolve_token(self.first, true);
                    if is_x {
                        x = span;
                    } else {
                        y = span;
                    }
                }
            }
            Some(second) => {
                if self.first.is_ambiguous() && second.is_ambiguous() {
                    let (bx, bspan) = resolve_token(self.first, true);
                    let (_, ispan) = resolve_token(second, false);
                    if bx {
                        x = bspan;
                        y = ispan;
                    } else {
                        y = bspan;
                        x = ispan;
                    }
                } else if self.first.is_ambiguous() {
                    let (second_x, second_span) = resolve_token(second, false);
                    let first_block = if second_x {
                        !cb_block_is_x
                    } else {
                        cb_block_is_x
                    };
                    let (_, first_span) = resolve_token(self.first, first_block);
                    if second_x {
                        x = second_span;
                        y = first_span;
                    } else {
                        y = second_span;
                        x = first_span;
                    }
                } else if second.is_ambiguous() {
                    let (first_x, first_span) = resolve_token(self.first, true);
                    let second_block = if first_x {
                        !cb_block_is_x
                    } else {
                        cb_block_is_x
                    };
                    let (_, second_span) = resolve_token(second, second_block);
                    if first_x {
                        x = first_span;
                        y = second_span;
                    } else {
                        y = first_span;
                        x = second_span;
                    }
                } else {
                    let (first_x, first_span) = resolve_token(self.first, true);
                    let (_, second_span) = resolve_token(second, false);
                    if first_x {
                        x = first_span;
                        y = second_span;
                    } else {
                        y = first_span;
                        x = second_span;
                    }
                }
            }
        }
        ResolvedPositionArea { x, y }
    }
}

fn physical_axis_starts(wm: WritingMode, rtl: bool) -> (bool, bool) {
    match wm {
        WritingMode::HorizontalTb => (!rtl, true),
        WritingMode::VerticalRl => (false, !rtl),
        WritingMode::VerticalLr => (true, !rtl),
    }
}

// returns (block_is_x, block_start_is_low, inline_start_is_low)
fn logical_axis_info(wm: WritingMode, rtl: bool) -> (bool, bool, bool) {
    match wm {
        WritingMode::HorizontalTb => (false, true, !rtl),
        WritingMode::VerticalRl => (true, false, !rtl),
        WritingMode::VerticalLr => (true, true, !rtl),
    }
}

impl TryTactic {
    fn parse(token: &str) -> Option<Self> {
        match token.to_ascii_lowercase().as_str() {
            "flip-block" => Some(Self::Block),
            "flip-inline" => Some(Self::Inline),
            "flip-start" => Some(Self::Start),
            _ => None,
        }
    }
}

fn parse_position_try_fallbacks(value: &str) -> Option<Vec<PositionTryFallback>> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    let mut fallbacks = Vec::new();
    for item in trimmed.split(',') {
        let item = item.trim();
        if item.is_empty() {
            return None;
        }
        let words: Vec<&str> = item.split_ascii_whitespace().collect();
        if words.is_empty() {
            return None;
        }
        let mut name: Option<String> = None;
        let mut tactics: Vec<TryTactic> = Vec::new();
        let mut all_option = true;
        for &word in &words {
            if is_dashed_ident(word) {
                if name.is_some() {
                    all_option = false;
                    break;
                }
                name = Some(word.to_string());
            } else if let Some(tactic) = TryTactic::parse(word) {
                if tactics.contains(&tactic) {
                    all_option = false;
                    break;
                }
                tactics.push(tactic);
            } else {
                all_option = false;
                break;
            }
        }
        if all_option && (name.is_some() || !tactics.is_empty()) {
            fallbacks.push(PositionTryFallback::Option { name, tactics });
        } else {
            let area = PositionArea::parse(item)?;
            fallbacks.push(PositionTryFallback::Area(area));
        }
    }
    (!fallbacks.is_empty()).then_some(fallbacks)
}

impl PositionTryOrder {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        Some(match value.trim().to_ascii_lowercase().as_str() {
            "normal" => Self::Normal,
            "most-width" => Self::MostWidth,
            "most-height" => Self::MostHeight,
            "most-block-size" => Self::MostBlockSize,
            "most-inline-size" => Self::MostInlineSize,
            _ => return None,
        })
    }
}

fn parse_position_try_shorthand(
    value: &str,
) -> Option<(PositionTryOrder, Vec<PositionTryFallback>)> {
    let trimmed = value.trim();
    let mut words = trimmed.split_ascii_whitespace();
    let first = words.next()?;
    if let Some(order) = PositionTryOrder::parse(first) {
        let rest = trimmed[first.len()..].trim();
        if rest.is_empty() {
            return None;
        }
        let fallbacks = parse_position_try_fallbacks(rest)?;
        return Some((order, fallbacks));
    }
    let fallbacks = parse_position_try_fallbacks(trimmed)?;
    Some((PositionTryOrder::Normal, fallbacks))
}

impl PositionVisibility {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let words: Vec<&str> = value.split_ascii_whitespace().collect();
        if words.is_empty() {
            return None;
        }
        if words.len() == 1 && words[0].eq_ignore_ascii_case("always") {
            return Some(Self::ALWAYS);
        }
        let mut vis = Self::ALWAYS;
        for word in words {
            match word.to_ascii_lowercase().as_str() {
                "anchors-valid" if !vis.anchors_valid => vis.anchors_valid = true,
                "anchors-visible" if !vis.anchors_visible => vis.anchors_visible = true,
                "no-overflow" if !vis.no_overflow => vis.no_overflow = true,
                _ => return None,
            }
        }
        Some(vis)
    }
}

fn is_position_try_property(property: &str) -> bool {
    matches!(
        property,
        "top"
            | "right"
            | "bottom"
            | "left"
            | "inset"
            | "inset-block"
            | "inset-block-start"
            | "inset-block-end"
            | "inset-inline"
            | "inset-inline-start"
            | "inset-inline-end"
            | "margin"
            | "margin-top"
            | "margin-right"
            | "margin-bottom"
            | "margin-left"
            | "margin-block"
            | "margin-block-start"
            | "margin-block-end"
            | "margin-inline"
            | "margin-inline-start"
            | "margin-inline-end"
            | "width"
            | "height"
            | "min-width"
            | "max-width"
            | "min-height"
            | "max-height"
            | "inline-size"
            | "block-size"
            | "min-inline-size"
            | "max-inline-size"
            | "min-block-size"
            | "max-block-size"
            | "align-self"
            | "justify-self"
            | "place-self"
            | "position-anchor"
            | "position-area"
    )
}

fn parse_position_try_rule(prelude: &str, body: &str) -> Option<PositionTryRule> {
    let name = prelude.trim();
    if !is_dashed_ident(name) {
        return None;
    }
    let declarations = parse_declarations(body, Some(&mut Vec::new())).ok()?;
    let filtered = declarations
        .into_iter()
        // @position-try ignores !important and non-positioning properties per spec
        .filter(|decl| !decl.important && is_position_try_property(&decl.property))
        .collect();
    Some(PositionTryRule {
        name: name.to_string(),
        declarations: filtered,
    })
}

fn contains_anchor_fn(value: &str) -> bool {
    value.contains('(') && {
        let lower = value.to_ascii_lowercase();
        lower.contains("anchor(") || lower.contains("anchor-size(")
    }
}

fn parse_anchor_side(token: &str) -> Option<AnchorSide> {
    let lower = token.to_ascii_lowercase();
    if let Some(pct) = lower.strip_suffix('%') {
        let num = pct.parse::<f32>().ok()?;
        return num.is_finite().then_some(AnchorSide::Percent(num / 100.0));
    }
    Some(match lower.as_str() {
        "top" => AnchorSide::Top,
        "right" => AnchorSide::Right,
        "bottom" => AnchorSide::Bottom,
        "left" => AnchorSide::Left,
        "inside" => AnchorSide::Inside,
        "outside" => AnchorSide::Outside,
        "start" => AnchorSide::Start,
        "end" => AnchorSide::End,
        "self-start" => AnchorSide::SelfStart,
        "self-end" => AnchorSide::SelfEnd,
        "center" => AnchorSide::Percent(0.5),
        _ => return None,
    })
}

fn parse_anchor_size_axis(token: &str) -> Option<AnchorSizeAxis> {
    Some(match token.to_ascii_lowercase().as_str() {
        "width" => AnchorSizeAxis::Width,
        "height" => AnchorSizeAxis::Height,
        "block" => AnchorSizeAxis::Block,
        "inline" => AnchorSizeAxis::Inline,
        "self-block" => AnchorSizeAxis::SelfBlock,
        "self-inline" => AnchorSizeAxis::SelfInline,
        _ => return None,
    })
}

fn split_anchor_args(inner: &str) -> Option<(&str, Option<&str>)> {
    let mut depth = 0_usize;
    let mut comma = None;
    for (index, ch) in inner.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                if comma.is_some() {
                    return None;
                }
                comma = Some(index);
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    match comma {
        Some(pos) => {
            let fallback = inner[pos + 1..].trim();
            if fallback.is_empty() {
                return None;
            }
            Some((inner[..pos].trim(), Some(fallback)))
        }
        None => Some((inner.trim(), None)),
    }
}

fn find_matching_paren(s: &str, open_index: usize) -> Option<usize> {
    let mut depth = 0_usize;
    for (offset, ch) in s[open_index..].char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(open_index + offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_anchor_fn_args(main: &str) -> Option<(Option<&str>, AnchorSide)> {
    let words: Vec<&str> = main.split_ascii_whitespace().collect();
    match words.as_slice() {
        [one] => Some((None, parse_anchor_side(one)?)),
        [a, b] => {
            if is_dashed_ident(a) {
                Some((Some(*a), parse_anchor_side(b)?))
            } else if is_dashed_ident(b) {
                Some((Some(*b), parse_anchor_side(a)?))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_anchor_size_fn_args(main: &str) -> Option<(Option<&str>, Option<AnchorSizeAxis>)> {
    let words: Vec<&str> = main.split_ascii_whitespace().collect();
    match words.as_slice() {
        [] => Some((None, None)),
        [one] => {
            if is_dashed_ident(one) {
                Some((Some(*one), None))
            } else {
                Some((None, Some(parse_anchor_size_axis(one)?)))
            }
        }
        [a, b] => {
            if is_dashed_ident(a) {
                Some((Some(*a), Some(parse_anchor_size_axis(b)?)))
            } else if is_dashed_ident(b) {
                Some((Some(*b), Some(parse_anchor_size_axis(a)?)))
            } else {
                None
            }
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum AnchorFnQuery<'a> {
    Side(Option<&'a str>, AnchorSide),
    Size(Option<&'a str>, Option<AnchorSizeAxis>),
}

pub(crate) fn substitute_anchor_functions(
    expr: &str,
    allow_anchor: bool,
    resolve: &mut dyn FnMut(AnchorFnQuery<'_>) -> Option<f32>,
) -> Option<String> {
    let bytes = expr.as_bytes();
    let mut out = String::with_capacity(expr.len());
    let mut i = 0;
    while i < bytes.len() {
        let prev_is_ident =
            i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'-' | b'_'));
        if !prev_is_ident {
            let rest = &expr[i..];
            if rest.len() >= 12 && rest[..12].eq_ignore_ascii_case("anchor-size(") {
                let open = i + 11;
                let close = find_matching_paren(expr, open)?;
                let inner = &expr[open + 1..close];
                let (main, fallback) = split_anchor_args(inner)?;
                let (name, axis) = parse_anchor_size_fn_args(main)?;
                if let Some(px) = resolve(AnchorFnQuery::Size(name, axis)) {
                    use std::fmt::Write;
                    let _ = write!(out, "{px}px");
                } else {
                    let fb = fallback?;
                    let resolved_fb = substitute_anchor_functions(fb, allow_anchor, resolve)?;
                    out.push_str(&resolved_fb);
                }
                i = close + 1;
                continue;
            }
            if rest.len() >= 7 && rest[..7].eq_ignore_ascii_case("anchor(") {
                if !allow_anchor {
                    return None;
                }
                let open = i + 6;
                let close = find_matching_paren(expr, open)?;
                let inner = &expr[open + 1..close];
                let (main, fallback) = split_anchor_args(inner)?;
                let (name, side) = parse_anchor_fn_args(main)?;
                if let Some(px) = resolve(AnchorFnQuery::Side(name, side)) {
                    use std::fmt::Write;
                    let _ = write!(out, "{px}px");
                } else {
                    let fb = fallback?;
                    let resolved_fb = substitute_anchor_functions(fb, allow_anchor, resolve)?;
                    out.push_str(&resolved_fb);
                }
                i = close + 1;
                continue;
            }
        }
        let ch = expr[i..].chars().next()?;
        out.push(ch);
        i += ch.len_utf8();
    }
    Some(out)
}

fn is_valid_anchor_expr(value: &str, allow_anchor: bool) -> bool {
    if !contains_anchor_fn(value) {
        return false;
    }
    let Some(substituted) = substitute_anchor_functions(value, allow_anchor, &mut |_| Some(0.0))
    else {
        return false;
    };
    parse_length(&substituted).is_some()
}

fn set_anchor_inset(style: &mut Style, side: usize, value: &str) {
    mutate_anchor_style(style, |data| {
        data.inset_exprs[side] = Some(value.trim().to_string());
    });
}

fn clear_anchor_inset(style: &mut Style, side: usize) {
    if style
        .anchor
        .is_some_and(|handle| handle.data().inset_exprs[side].is_some())
    {
        mutate_anchor_style(style, |data| {
            data.inset_exprs[side] = None;
        });
    }
}

fn set_anchor_size(style: &mut Style, slot: usize, value: &str) {
    mutate_anchor_style(style, |data| {
        data.size_exprs[slot] = Some(value.trim().to_string());
    });
}

fn clear_anchor_size(style: &mut Style, slot: usize) {
    if style
        .anchor
        .is_some_and(|handle| handle.data().size_exprs[slot].is_some())
    {
        mutate_anchor_style(style, |data| {
            data.size_exprs[slot] = None;
        });
    }
}

fn apply_inset_shorthand_with_anchor(style: &mut Style, value: &str) {
    let words = split_words(value);
    if words.is_empty() || words.len() > 4 {
        return;
    }
    let mut parsed: Vec<(Length, Option<&str>)> = Vec::with_capacity(words.len());
    for word in words {
        if let Some(len) = parse_length(word) {
            parsed.push((len, None));
        } else if is_valid_anchor_expr(word, true) {
            parsed.push((Length::Auto, Some(word)));
        } else {
            return;
        }
    }
    let expanded = match parsed.as_slice() {
        [a] => [*a, *a, *a, *a],
        [a, b] => [*a, *b, *a, *b],
        [a, b, c] => [*a, *b, *c, *b],
        [a, b, c, d] => [*a, *b, *c, *d],
        _ => return,
    };
    style.inset = Edges {
        top: expanded[0].0,
        right: expanded[1].0,
        bottom: expanded[2].0,
        left: expanded[3].0,
    };
    mutate_anchor_style(style, |data| {
        for (slot, (_, expr)) in expanded.iter().enumerate() {
            data.inset_exprs[slot] = expr.map(|text| text.trim().to_string());
        }
    });
}

fn format_anchor_side(side: AnchorSide) -> String {
    match side {
        AnchorSide::Top => "top".to_string(),
        AnchorSide::Right => "right".to_string(),
        AnchorSide::Bottom => "bottom".to_string(),
        AnchorSide::Left => "left".to_string(),
        AnchorSide::Inside => "inside".to_string(),
        AnchorSide::Outside => "outside".to_string(),
        AnchorSide::Start => "start".to_string(),
        AnchorSide::End => "end".to_string(),
        AnchorSide::SelfStart => "self-start".to_string(),
        AnchorSide::SelfEnd => "self-end".to_string(),
        AnchorSide::Percent(p) => format!("{}%", p * 100.0),
    }
}

fn format_anchor_size_axis(axis: AnchorSizeAxis) -> &'static str {
    match axis {
        AnchorSizeAxis::Width => "width",
        AnchorSizeAxis::Height => "height",
        AnchorSizeAxis::Block => "block",
        AnchorSizeAxis::Inline => "inline",
        AnchorSizeAxis::SelfBlock => "self-block",
        AnchorSizeAxis::SelfInline => "self-inline",
    }
}

fn rewrite_anchor_expr(
    expr: &str,
    map_side: &dyn Fn(AnchorSide) -> AnchorSide,
    map_size: &dyn Fn(Option<AnchorSizeAxis>) -> Option<AnchorSizeAxis>,
) -> String {
    let bytes = expr.as_bytes();
    let mut out = String::with_capacity(expr.len());
    let mut i = 0;
    while i < bytes.len() {
        let prev_is_ident =
            i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'-' | b'_'));
        if !prev_is_ident {
            let rest = &expr[i..];
            if rest.len() >= 12
                && rest[..12].eq_ignore_ascii_case("anchor-size(")
                && let Some(close) = find_matching_paren(expr, i + 11)
                && let Some((main, fb)) = split_anchor_args(&expr[i + 12..close])
                && let Some((name, axis)) = parse_anchor_size_fn_args(main)
            {
                let mapped_axis = map_size(axis);
                out.push_str("anchor-size(");
                if let Some(name) = name {
                    out.push_str(name);
                    if mapped_axis.is_some() {
                        out.push(' ');
                    }
                }
                if let Some(axis) = mapped_axis {
                    out.push_str(format_anchor_size_axis(axis));
                }
                if let Some(fb) = fb {
                    out.push_str(", ");
                    out.push_str(&rewrite_anchor_expr(fb, map_side, map_size));
                }
                out.push(')');
                i = close + 1;
                continue;
            }
            if rest.len() >= 7
                && rest[..7].eq_ignore_ascii_case("anchor(")
                && let Some(close) = find_matching_paren(expr, i + 6)
                && let Some((main, fb)) = split_anchor_args(&expr[i + 7..close])
                && let Some((name, side)) = parse_anchor_fn_args(main)
            {
                let mapped_side = map_side(side);
                out.push_str("anchor(");
                if let Some(name) = name {
                    out.push_str(name);
                    out.push(' ');
                }
                out.push_str(&format_anchor_side(mapped_side));
                if let Some(fb) = fb {
                    out.push_str(", ");
                    out.push_str(&rewrite_anchor_expr(fb, map_side, map_size));
                }
                out.push(')');
                i = close + 1;
                continue;
            }
        }
        let Some(ch) = expr[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn flip_align(align: Option<AlignItems>) -> Option<AlignItems> {
    align.map(|value| match value {
        AlignItems::FlexStart => AlignItems::FlexEnd,
        AlignItems::FlexEnd => AlignItems::FlexStart,
        other => other,
    })
}

fn flip_span(span: (u8, u8)) -> (u8, u8) {
    (3 - span.1, 3 - span.0)
}

pub(crate) fn apply_try_tactic(
    style: &mut Style,
    data: &mut AnchorStyleData,
    tactic: TryTactic,
    cb_wm: WritingMode,
    cb_rtl: bool,
) {
    let (block_is_x, block_low, inline_low) = logical_axis_info(cb_wm, cb_rtl);
    // materialize resolved position-area before flipping so tactics compose cleanly
    if data.resolved_area_override.is_none()
        && let Some(area) = data.position_area
    {
        data.resolved_area_override =
            Some(area.resolve(cb_wm, cb_rtl, style.writing_mode, style.rtl));
    }

    let flip_axis = |style: &mut Style, data: &mut AnchorStyleData, horizontal: bool| {
        if horizontal {
            std::mem::swap(&mut style.inset.left, &mut style.inset.right);
            std::mem::swap(&mut style.margin.left, &mut style.margin.right);
            data.inset_exprs.swap(1, 3);
            let map_side = |side: AnchorSide| match side {
                AnchorSide::Left => AnchorSide::Right,
                AnchorSide::Right => AnchorSide::Left,
                AnchorSide::Start => AnchorSide::End,
                AnchorSide::End => AnchorSide::Start,
                AnchorSide::SelfStart => AnchorSide::SelfEnd,
                AnchorSide::SelfEnd => AnchorSide::SelfStart,
                AnchorSide::Percent(p) => AnchorSide::Percent(1.0 - p),
                other => other,
            };
            for slot in [1, 3] {
                if let Some(expr) = data.inset_exprs[slot].take() {
                    data.inset_exprs[slot] = Some(rewrite_anchor_expr(&expr, &map_side, &|a| a));
                }
            }
            if let Some(area) = &mut data.resolved_area_override {
                area.x = flip_span(area.x);
            }
            style.justify_self = flip_align(style.justify_self);
        } else {
            std::mem::swap(&mut style.inset.top, &mut style.inset.bottom);
            std::mem::swap(&mut style.margin.top, &mut style.margin.bottom);
            data.inset_exprs.swap(0, 2);
            let map_side = |side: AnchorSide| match side {
                AnchorSide::Top => AnchorSide::Bottom,
                AnchorSide::Bottom => AnchorSide::Top,
                AnchorSide::Start => AnchorSide::End,
                AnchorSide::End => AnchorSide::Start,
                AnchorSide::SelfStart => AnchorSide::SelfEnd,
                AnchorSide::SelfEnd => AnchorSide::SelfStart,
                AnchorSide::Percent(p) => AnchorSide::Percent(1.0 - p),
                other => other,
            };
            for slot in [0, 2] {
                if let Some(expr) = data.inset_exprs[slot].take() {
                    data.inset_exprs[slot] = Some(rewrite_anchor_expr(&expr, &map_side, &|a| a));
                }
            }
            if let Some(area) = &mut data.resolved_area_override {
                area.y = flip_span(area.y);
            }
            style.align_self = flip_align(style.align_self);
        }
    };

    match tactic {
        TryTactic::Block => flip_axis(style, data, block_is_x),
        TryTactic::Inline => flip_axis(style, data, !block_is_x),
        TryTactic::Start => {
            // map (block-start, block-end, inline-start, inline-end) to side indices [top=0, right=1, bottom=2, left=3]
            let (bs, be, is_, ie) = match (block_is_x, block_low, inline_low) {
                (false, true, true) => (0usize, 2usize, 3usize, 1usize),
                (false, true, false) => (0, 2, 1, 3),
                (true, false, true) => (1, 3, 0, 2),
                (true, false, false) => (1, 3, 2, 0),
                (true, true, true) => (3, 1, 0, 2),
                (true, true, false) => (3, 1, 2, 0),
                _ => (0, 2, 3, 1),
            };
            let side_to_anchor = |idx: usize| match idx {
                0 => AnchorSide::Top,
                1 => AnchorSide::Right,
                2 => AnchorSide::Bottom,
                _ => AnchorSide::Left,
            };
            let (bs_a, be_a, is_a, ie_a) = (
                side_to_anchor(bs),
                side_to_anchor(be),
                side_to_anchor(is_),
                side_to_anchor(ie),
            );
            let mut insets = [
                style.inset.top,
                style.inset.right,
                style.inset.bottom,
                style.inset.left,
            ];
            insets.swap(bs, is_);
            insets.swap(be, ie);
            style.inset = Edges {
                top: insets[0],
                right: insets[1],
                bottom: insets[2],
                left: insets[3],
            };
            let mut margins = [
                style.margin.top,
                style.margin.right,
                style.margin.bottom,
                style.margin.left,
            ];
            margins.swap(bs, is_);
            margins.swap(be, ie);
            style.margin = Edges {
                top: margins[0],
                right: margins[1],
                bottom: margins[2],
                left: margins[3],
            };
            data.inset_exprs.swap(bs, is_);
            data.inset_exprs.swap(be, ie);
            let map_side = |side: AnchorSide| {
                if side == bs_a {
                    is_a
                } else if side == is_a {
                    bs_a
                } else if side == be_a {
                    ie_a
                } else if side == ie_a {
                    be_a
                } else {
                    side
                }
            };
            let map_size = |axis: Option<AnchorSizeAxis>| {
                axis.map(|a| match a {
                    AnchorSizeAxis::Width => AnchorSizeAxis::Height,
                    AnchorSizeAxis::Height => AnchorSizeAxis::Width,
                    AnchorSizeAxis::Block => AnchorSizeAxis::Inline,
                    AnchorSizeAxis::Inline => AnchorSizeAxis::Block,
                    AnchorSizeAxis::SelfBlock => AnchorSizeAxis::SelfInline,
                    AnchorSizeAxis::SelfInline => AnchorSizeAxis::SelfBlock,
                })
            };
            for slot in 0..4 {
                if let Some(expr) = data.inset_exprs[slot].take() {
                    data.inset_exprs[slot] = Some(rewrite_anchor_expr(&expr, &map_side, &map_size));
                }
            }
            std::mem::swap(&mut style.width, &mut style.height);
            std::mem::swap(&mut style.min_width, &mut style.min_height);
            std::mem::swap(&mut style.max_width, &mut style.max_height);
            style.content_size.swap(0, 1);
            data.size_exprs.swap(0, 1);
            data.size_exprs.swap(2, 4);
            data.size_exprs.swap(3, 5);
            for slot in 0..6 {
                if let Some(expr) = data.size_exprs[slot].take() {
                    data.size_exprs[slot] = Some(rewrite_anchor_expr(&expr, &map_side, &map_size));
                }
            }
            std::mem::swap(&mut style.align_self, &mut style.justify_self);
            std::mem::swap(
                &mut data.align_self_anchor_center,
                &mut data.justify_self_anchor_center,
            );
            if let Some(area) = &mut data.resolved_area_override {
                let b_span = if block_is_x { area.x } else { area.y };
                let i_span = if block_is_x { area.y } else { area.x };
                let logical_b = if block_low { b_span } else { flip_span(b_span) };
                let logical_i = if inline_low {
                    i_span
                } else {
                    flip_span(i_span)
                };
                let new_b = if block_low {
                    logical_i
                } else {
                    flip_span(logical_i)
                };
                let new_i = if inline_low {
                    logical_b
                } else {
                    flip_span(logical_b)
                };
                if block_is_x {
                    area.x = new_b;
                    area.y = new_i;
                } else {
                    area.y = new_b;
                    area.x = new_i;
                }
            }
        }
    }
}

// parses `[(<scope-start>)]? [to (<scope-end>)]?` per css cascade 6
fn parse_scope_prelude(prelude: &str) -> Option<ScopeBlock> {
    let mut rest = prelude.trim();
    let start = if rest.starts_with('(') {
        let (inside, after) = take_paren_group(rest)?;
        rest = after.trim_start();
        Some(parse_scope_selector_list(inside))
    } else {
        None
    };
    let end = if rest.len() >= 2
        && rest[..2].eq_ignore_ascii_case("to")
        && rest
            .as_bytes()
            .get(2)
            .is_some_and(|byte| byte.is_ascii_whitespace() || *byte == b'(')
    {
        rest = rest[2..].trim_start();
        let (inside, after) = take_paren_group(rest)?;
        rest = after.trim_start();
        Some(parse_scope_selector_list(inside))
    } else {
        None
    };
    rest.is_empty().then_some(ScopeBlock { start, end })
}

fn take_paren_group(input: &str) -> Option<(&str, &str)> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'(') {
        return None;
    }
    let mut depth = 0_usize;
    let mut quote = None;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(q) = quote {
            if byte == b'\\' {
                index += 2;
                continue;
            }
            if byte == q {
                quote = None;
            }
        } else {
            match byte {
                b'"' | b'\'' => quote = Some(byte),
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some((&input[1..index], &input[index + 1..]));
                    }
                }
                _ => {}
            }
        }
        index += 1;
    }
    None
}

// a forgiving selector list for @scope start/end, turning leading combinators into `:scope ...`
fn parse_scope_selector_list(source: &str) -> Vec<Selector> {
    split_selector_list(source)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|part| {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                return None;
            }
            let normalized = if trimmed.starts_with(['>', '+', '~']) {
                format!(":scope {trimmed}")
            } else {
                trimmed.to_string()
            };
            Selector::parse(&normalized).ok()
        })
        .collect()
}

// replaces nesting & tokens outside quoted strings and attribute brackets
fn replace_ampersand_outside_strings(input: &str, replacement: &str) -> (String, bool) {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut quote: Option<u8> = None;
    let mut bracket_depth = 0_usize;
    let mut replaced = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(q) = quote {
            if byte == b'\\' && index + 1 < bytes.len() {
                out.push_str(&input[index..index + 2]);
                index += 2;
                continue;
            }
            if byte == q {
                quote = None;
            }
            let ch = input[index..].chars().next().unwrap();
            out.push(ch);
            index += ch.len_utf8();
            continue;
        }
        match byte {
            b'"' | b'\'' => {
                quote = Some(byte);
                out.push(byte as char);
                index += 1;
            }
            b'[' => {
                bracket_depth += 1;
                out.push('[');
                index += 1;
            }
            b']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                out.push(']');
                index += 1;
            }
            b'&' if bracket_depth == 0 => {
                out.push_str(replacement);
                replaced = true;
                index += 1;
            }
            _ => {
                let ch = input[index..].chars().next().unwrap();
                out.push(ch);
                index += ch.len_utf8();
            }
        }
    }
    (out, replaced)
}

fn normalize_scoped_selector(header: &str) -> String {
    let Ok(parts) = split_selector_list(header) else {
        return header.to_string();
    };
    parts
        .into_iter()
        .map(|part| {
            let trimmed = part.trim();
            let (with_scope, had_amp) =
                replace_ampersand_outside_strings(trimmed, ":where(:scope)");
            if with_scope.starts_with(['>', '+', '~']) {
                format!(":where(:scope) {with_scope}")
            } else if had_amp {
                with_scope
            } else {
                trimmed.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

// body of a top-level @scope block: may hold both direct declarations (for :where(:scope)) and rules
fn parse_scope_body(
    header_span: Range<usize>,
    body: &str,
    scope: &RuleScope,
    sink: &mut RuleSink<'_>,
) -> Result<(), String> {
    let mut direct_declarations = Vec::new();
    let mut nested = Vec::new();
    let mut cursor = 0;
    while let Some(item) = next_css_item(body, &mut cursor) {
        match item {
            Err(error) => {
                sink.drop_or_fail(error)?;
                break;
            }
            Ok(CssItem::Statement(text)) => {
                if text.starts_with('@') {
                    parse_statement(text, scope, sink)?;
                } else {
                    match parse_declaration(text) {
                        Ok(declaration) => direct_declarations.push(declaration),
                        Err(error) => sink.drop_or_fail(error)?,
                    }
                }
            }
            Ok(CssItem::Block { header, body }) => nested.push((header, body)),
        }
    }
    if !direct_declarations.is_empty() {
        let layer = match &scope.layer {
            Some(name) => sink.layer(name) as u32,
            None => UNLAYERED,
        };
        let order = sink.rules.len();
        sink.rules.push(Rule {
            selectors: Selector::parse_list(":where(:scope)").unwrap_or_default(),
            declarations: direct_declarations,
            header: header_span,
            block: sink.span(body),
            order,
            conditions: scope.conditions.clone(),
            scopes: scope.scopes,
            layer,
            starting_style: scope.starting_style,
        });
    }
    for (header, nested_body) in nested {
        if header.is_empty() {
            sink.drop_or_fail("stylesheet rule has no selector".to_string())?;
        } else if header.starts_with('@') {
            parse_at_rule(header, nested_body, scope, sink)?;
        } else {
            let selector = normalize_scoped_selector(header);
            parse_rule_body(&selector, sink.span(header), nested_body, scope, sink)?;
        }
    }
    Ok(())
}

// a nested selector refers to its parent through &, or is a descendant of it
fn nest_selector(header: &str, parent: Option<&str>) -> String {
    let Some(parent) = parent else {
        return header.to_string();
    };
    let Ok(parts) = split_selector_list(header) else {
        return header.to_string();
    };
    let wrapped = format!(":is({parent})");
    parts
        .into_iter()
        .map(|part| {
            let (replaced, had_amp) = replace_ampersand_outside_strings(part, &wrapped);
            if had_amp {
                replaced
            } else {
                format!("{wrapped} {part}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn parse_rule_body(
    selector: &str,
    header: Range<usize>,
    body: &str,
    scope: &RuleScope,
    sink: &mut RuleSink<'_>,
) -> Result<(), String> {
    let selectors = match Selector::parse_list(selector) {
        Ok(selectors) => selectors,
        Err(error) => return sink.drop_or_fail(format!("{selector}: {error}")),
    };
    let mut declarations = Vec::new();
    let mut nested = Vec::new();
    let mut cursor = 0;
    while let Some(item) = next_css_item(body, &mut cursor) {
        match item {
            Err(error) => {
                sink.drop_or_fail(format!("{selector}: {error}"))?;
                break;
            }
            Ok(CssItem::Statement(text)) => match parse_declaration(text) {
                Ok(declaration) => declarations.push(declaration),
                Err(error) => sink.drop_or_fail(error)?,
            },
            Ok(CssItem::Block { header, body }) => nested.push((header, body)),
        }
    }
    if !declarations.is_empty() {
        let layer = match &scope.layer {
            Some(name) => sink.layer(name) as u32,
            None => UNLAYERED,
        };
        let order = sink.rules.len();
        sink.rules.push(Rule {
            selectors,
            declarations,
            header: header.clone(),
            block: sink.span(body),
            order,
            conditions: scope.conditions.clone(),
            scopes: scope.scopes,
            layer,
            starting_style: scope.starting_style,
        });
    }
    if !nested.is_empty() {
        let child_scope = RuleScope {
            parent: Some(selector.to_string()),
            parent_header: header,
            ..scope.clone()
        };
        for (header, nested_body) in nested {
            if header.starts_with('@') {
                parse_at_rule(header, nested_body, &child_scope, sink)?;
            } else {
                parse_rule_body(
                    &nest_selector(header, Some(selector)),
                    sink.span(header),
                    nested_body,
                    &child_scope,
                    sink,
                )?;
            }
        }
    }
    Ok(())
}

fn drop_or_fail(dropped: Option<&mut Vec<String>>, error: String) -> Result<(), String> {
    match dropped {
        Some(dropped) => {
            dropped.push(error);
            Ok(())
        }
        None => Err(error),
    }
}

fn parse_container_type(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "size" => Some(true),
        "inline-size" => Some(false),
        _ => None,
    }
}

fn parse_container_name(value: &str) -> Option<u32> {
    value
        .split_ascii_whitespace()
        .next()
        .filter(|name| !name.eq_ignore_ascii_case("none"))
        .map(crate::grid::intern_name)
}

// font: style and weight words, then a size with an optional line height, then the families
fn css_wide_keyword(value: &str) -> Option<&'static str> {
    let value = value.trim();
    ["inherit", "initial", "unset", "revert", "revert-layer"]
        .into_iter()
        .find(|keyword| value.eq_ignore_ascii_case(keyword))
}

// copies an inherited property from the style holding its parent or initial value; other
// properties need the parent's full style, which the cascade does not see, so they keep theirs
// false when the property does not inherit by default
fn reset_inherited_property(style: &mut Style, from: &Style, property: &str) -> bool {
    match property {
        "font" => {
            style.font_family = from.font_family;
            style.font_size = from.font_size;
            style.font_weight = from.font_weight;
            style.italic = from.italic;
            style.font_variations = from.font_variations;
            style.optical_sizing = from.optical_sizing;
            style.font_features = from.font_features;
            style.line_height = from.line_height;
            style.line_height_absolute = from.line_height_absolute;
        }
        "font-family" => style.font_family = from.font_family,
        "font-size" => style.font_size = from.font_size,
        "font-weight" => style.font_weight = from.font_weight,
        "font-style" => style.italic = from.italic,
        "font-variation-settings" => style.font_variations = from.font_variations,
        "font-optical-sizing" => style.optical_sizing = from.optical_sizing,
        "font-variant" => {
            style.font_features.ligatures = from.font_features.ligatures;
            style.font_features.numeric = from.font_features.numeric;
        }
        "font-variant-ligatures" => style.font_features.ligatures = from.font_features.ligatures,
        "font-variant-numeric" => style.font_features.numeric = from.font_features.numeric,
        "font-kerning" => style.font_features.no_kerning = from.font_features.no_kerning,
        "font-feature-settings" => style.font_features.settings = from.font_features.settings,
        "line-height" => {
            style.line_height = from.line_height;
            style.line_height_absolute = from.line_height_absolute;
        }
        "color" => style.color = from.color,
        "letter-spacing" => style.letter_spacing = from.letter_spacing,
        "text-align" => style.text_align = from.text_align,
        "text-transform" => style.text_transform = from.text_transform,
        "text-decoration" | "-webkit-text-decoration" | "text-decoration-line" => {
            style.text_decoration = TextDecoration {
                shadows: style.text_decoration.shadows,
                stroke: style.text_decoration.stroke,
                ..from.text_decoration
            };
        }
        "text-shadow" => style.text_decoration.shadows = from.text_decoration.shadows,
        "visibility" => style.visibility = from.visibility,
        "cursor" => style.cursor = from.cursor,
        "app-region" | "-webkit-app-region" => style.drag_region = from.drag_region,
        "pointer-events" => style.pointer_events = from.pointer_events,
        "user-select" | "-webkit-user-select" => style.selectable = from.selectable,
        "forced-color-adjust" => style.keep_colors = from.keep_colors,
        "list-style" => {
            style.list_style_type = from.list_style_type;
            style.list_inside = from.list_inside;
        }
        "list-style-type" => style.list_style_type = from.list_style_type,
        "list-style-position" => style.list_inside = from.list_inside,
        "border-collapse" => style.border_collapse = from.border_collapse,
        "border-spacing" => style.border_spacing = from.border_spacing,
        "caption-side" => style.caption_bottom = from.caption_bottom,
        "accent-color" => style.accent_color = from.accent_color,
        "scrollbar-color" => style.scrollbar_color = from.scrollbar_color,
        "-webkit-text-fill-color" => style.text_fill = from.text_fill,
        "background-clip" | "-webkit-background-clip" => {
            style.background_clip_text = from.background_clip_text
        }
        "white-space" => {
            style.space_collapse = from.space_collapse;
            style.wrap = from.wrap;
            style.text_wrap_style = from.text_wrap_style;
        }
        "white-space-collapse" => style.space_collapse = from.space_collapse,
        "text-wrap" => {
            style.wrap = from.wrap;
            style.text_wrap_style = from.text_wrap_style;
        }
        "text-wrap-mode" => style.wrap = from.wrap,
        "text-wrap-style" => style.text_wrap_style = from.text_wrap_style,
        "hyphens" | "-webkit-hyphens" | "-moz-hyphens" => style.hyphens = from.hyphens,
        "word-break" => style.word_break = from.word_break,
        "overflow-wrap" | "word-wrap" => style.overflow_wrap = from.overflow_wrap,
        "direction" => style.rtl = from.rtl,
        "writing-mode" => style.writing_mode = from.writing_mode,
        "text-orientation" => style.text_orientation = from.text_orientation,
        _ if crate::svg::PROPERTIES.contains(&property) => {
            crate::svg::reset_property(&mut style.svg, &from.svg, property)
        }
        _ => return false,
    }
    true
}

fn reset_property(style: &mut Style, from: &Style, property: &str) {
    if let Some(corner) = logical_corner_index(property, style.writing_mode, style.rtl) {
        style.border_radius[corner] = from.border_radius[corner];
        return;
    }
    if let Some(physical) = map_logical_single(property, style.writing_mode, style.rtl) {
        reset_property(style, from, physical);
        return;
    }
    if let Some([first, second]) = map_logical_pair(property, style.writing_mode, style.rtl) {
        reset_property(style, from, first);
        reset_property(style, from, second);
        return;
    }
    let sides = |style: &mut Style, copy: fn(&mut BorderSide, &BorderSide)| {
        for (side, from) in style.border.iter_mut().zip(&from.border) {
            copy(side, from);
        }
    };
    match property {
        "display" => style.display = from.display,
        "float" => style.float = from.float,
        "clear" => style.clear = from.clear,
        "position" => style.position = from.position,
        "z-index" => style.z_index = from.z_index,
        "inset" => style.inset = from.inset,
        "top" => style.inset.top = from.inset.top,
        "right" => style.inset.right = from.inset.right,
        "bottom" => style.inset.bottom = from.inset.bottom,
        "left" => style.inset.left = from.inset.left,
        "overflow" => {
            style.overflow = from.overflow;
            style.overflow_x = from.overflow_x;
            style.overflow_y = from.overflow_y;
        }
        "overflow-x" => style.overflow_x = from.overflow_x,
        "overflow-y" => style.overflow_y = from.overflow_y,
        "content-visibility" => style.content_visibility = from.content_visibility,
        "contain-intrinsic-size" => style.contain_intrinsic = from.contain_intrinsic,
        "contain-intrinsic-width" => {
            let mut axes = style.contain_intrinsic_axes();
            axes[0] = from.contain_intrinsic_axes()[0];
            style.contain_intrinsic = ContainIntrinsicSize::intern(axes);
        }
        "contain-intrinsic-height" => {
            let mut axes = style.contain_intrinsic_axes();
            axes[1] = from.contain_intrinsic_axes()[1];
            style.contain_intrinsic = ContainIntrinsicSize::intern(axes);
        }
        "width" => {
            style.width = from.width;
            style.content_size[0] = from.content_size[0];
        }
        "height" => {
            style.height = from.height;
            style.content_size[1] = from.content_size[1];
        }
        "min-width" => style.min_width = from.min_width,
        "max-width" => style.max_width = from.max_width,
        "min-height" => style.min_height = from.min_height,
        "max-height" => style.max_height = from.max_height,
        "box-sizing" => style.box_sizing = from.box_sizing,
        "margin" => style.margin = from.margin,
        "margin-top" => style.margin.top = from.margin.top,
        "margin-right" => style.margin.right = from.margin.right,
        "margin-bottom" => style.margin.bottom = from.margin.bottom,
        "margin-left" => style.margin.left = from.margin.left,
        "padding" => style.padding = from.padding,
        "padding-top" => style.padding.top = from.padding.top,
        "padding-right" => style.padding.right = from.padding.right,
        "padding-bottom" => style.padding.bottom = from.padding.bottom,
        "padding-left" => style.padding.left = from.padding.left,
        "background" => {
            style.background = from.background;
            style.backgrounds = from.backgrounds;
            style.background_clip_text = from.background_clip_text;
        }
        "background-color" => style.background = from.background,
        "background-image" => style.backgrounds = from.backgrounds,
        "border" => style.border = from.border,
        "border-color" => sides(style, |side, from| side.color = from.color),
        "border-width" => sides(style, |side, from| side.width = from.width),
        "border-style" => sides(style, |side, from| side.style = from.style),
        "border-top" => style.border[0] = from.border[0],
        "border-right" => style.border[1] = from.border[1],
        "border-bottom" => style.border[2] = from.border[2],
        "border-left" => style.border[3] = from.border[3],
        "border-top-width" => style.border[0].width = from.border[0].width,
        "border-right-width" => style.border[1].width = from.border[1].width,
        "border-bottom-width" => style.border[2].width = from.border[2].width,
        "border-left-width" => style.border[3].width = from.border[3].width,
        "border-top-style" => style.border[0].style = from.border[0].style,
        "border-right-style" => style.border[1].style = from.border[1].style,
        "border-bottom-style" => style.border[2].style = from.border[2].style,
        "border-left-style" => style.border[3].style = from.border[3].style,
        "border-top-color" => style.border[0].color = from.border[0].color,
        "border-right-color" => style.border[1].color = from.border[1].color,
        "border-bottom-color" => style.border[2].color = from.border[2].color,
        "border-left-color" => style.border[3].color = from.border[3].color,
        "border-radius" => style.border_radius = from.border_radius,
        "border-top-left-radius" => style.border_radius[0] = from.border_radius[0],
        "border-top-right-radius" => style.border_radius[1] = from.border_radius[1],
        "border-bottom-right-radius" => style.border_radius[2] = from.border_radius[2],
        "border-bottom-left-radius" => style.border_radius[3] = from.border_radius[3],
        "outline" => style.outline = from.outline,
        "box-shadow" => style.shadows = from.shadows,
        "filter" => {
            style.filter = from.filter;
            style.svg.set_filter_url(from.svg.filter_url());
        }
        "clip-path" => {
            style.clip_path = from.clip_path;
            style.svg.set_clip_path_url(from.svg.clip_path_url());
        }
        "mask" => {
            style.masks = from.masks;
            style.svg.set_mask_url(from.svg.mask_url());
        }
        "backdrop-filter" => style.backdrop_filter = from.backdrop_filter,
        "opacity" => style.opacity = from.opacity,
        "mix-blend-mode" => style.mix_blend_mode = from.mix_blend_mode,
        "overlay" => style.overlay = from.overlay,
        "isolation" => style.isolate = from.isolate,
        "anchor-name" => mutate_anchor_style(style, |data| {
            data.anchor_names = from
                .anchor
                .map(|h| h.data().anchor_names.clone())
                .unwrap_or_default();
        }),
        "anchor-scope" => mutate_anchor_style(style, |data| {
            data.anchor_scope = from
                .anchor
                .map(|h| h.data().anchor_scope.clone())
                .unwrap_or_default();
        }),
        "position-anchor" => mutate_anchor_style(style, |data| {
            data.position_anchor = from
                .anchor
                .map(|h| h.data().position_anchor.clone())
                .unwrap_or_default();
        }),
        "position-area" => mutate_anchor_style(style, |data| {
            data.position_area = from.anchor.and_then(|h| h.data().position_area);
            data.resolved_area_override = None;
        }),
        "position-try-fallbacks" => mutate_anchor_style(style, |data| {
            data.try_fallbacks = from
                .anchor
                .map(|h| h.data().try_fallbacks.clone())
                .unwrap_or_default();
        }),
        "position-try-order" => mutate_anchor_style(style, |data| {
            data.try_order = from.anchor.map(|h| h.data().try_order).unwrap_or_default();
        }),
        "position-try" => mutate_anchor_style(style, |data| {
            data.try_order = from.anchor.map(|h| h.data().try_order).unwrap_or_default();
            data.try_fallbacks = from
                .anchor
                .map(|h| h.data().try_fallbacks.clone())
                .unwrap_or_default();
        }),
        "position-visibility" => mutate_anchor_style(style, |data| {
            data.visibility = from.anchor.map(|h| h.data().visibility).unwrap_or_default();
        }),
        "gap" => {
            style.gap = from.gap;
            style.row_gap = from.row_gap;
        }
        "column-gap" => style.gap = from.gap,
        "row-gap" => style.row_gap = from.row_gap,
        "column-count" => mutate_multicol_style(style, |data| {
            data.count = from.multicol_data().and_then(|d| d.count);
        }),
        "column-width" => mutate_multicol_style(style, |data| {
            data.width = from.multicol_data().map_or(Length::Auto, |d| d.width);
        }),
        "columns" => mutate_multicol_style(style, |data| {
            let src = from.multicol_data().unwrap_or_default();
            data.width = src.width;
            data.count = src.count;
        }),
        "column-rule" => mutate_multicol_style(style, |data| {
            let src = from.multicol_data().unwrap_or_default();
            data.rule_width = src.rule_width;
            data.rule_style = src.rule_style;
            data.rule_color = src.rule_color;
        }),
        "column-rule-width" => mutate_multicol_style(style, |data| {
            data.rule_width = from
                .multicol_data()
                .map_or(Length::px(3.0), |d| d.rule_width);
        }),
        "column-rule-style" => mutate_multicol_style(style, |data| {
            data.rule_style = from
                .multicol_data()
                .map_or(BorderStyle::None, |d| d.rule_style);
        }),
        "column-rule-color" => mutate_multicol_style(style, |data| {
            data.rule_color = from.multicol_data().and_then(|d| d.rule_color);
        }),
        "column-span" => mutate_multicol_style(style, |data| {
            data.span = from.multicol_data().map_or(ColumnSpan::None, |d| d.span);
        }),
        "column-fill" => mutate_multicol_style(style, |data| {
            data.fill = from.multicol_data().map_or(ColumnFill::Balance, |d| d.fill);
        }),
        "break-before" | "page-break-before" => style.break_before = from.break_before,
        "break-after" | "page-break-after" => style.break_after = from.break_after,
        "break-inside" | "page-break-inside" => style.break_inside = from.break_inside,
        "page" => style.page_name = from.page_name,
        "counter-reset" => mutate_counter_ops(style, |data| {
            data.reset = from
                .counter_ops
                .map(|h| h.data().reset.clone())
                .unwrap_or_default();
        }),
        "counter-set" => mutate_counter_ops(style, |data| {
            data.set = from
                .counter_ops
                .map(|h| h.data().set.clone())
                .unwrap_or_default();
        }),
        "counter-increment" => mutate_counter_ops(style, |data| {
            data.increment = from
                .counter_ops
                .map(|h| h.data().increment.clone())
                .unwrap_or_default();
        }),
        "scroll-timeline" => mutate_scroll_timeline(style, |data| {
            let src = from.scroll_timeline.map(ScrollTimelineStyle::data);
            data.scroll_timeline_name = src.as_ref().and_then(|d| d.scroll_timeline_name.clone());
            data.scroll_timeline_axis = src
                .as_ref()
                .map_or(TimelineAxis::Block, |d| d.scroll_timeline_axis);
        }),
        "scroll-timeline-name" => mutate_scroll_timeline(style, |data| {
            data.scroll_timeline_name = from
                .scroll_timeline
                .and_then(|h| h.data().scroll_timeline_name.clone());
        }),
        "scroll-timeline-axis" => mutate_scroll_timeline(style, |data| {
            data.scroll_timeline_axis = from
                .scroll_timeline
                .map_or(TimelineAxis::Block, |h| h.data().scroll_timeline_axis);
        }),
        "view-timeline" => mutate_scroll_timeline(style, |data| {
            let src = from.scroll_timeline.map(ScrollTimelineStyle::data);
            data.view_timeline_name = src.as_ref().and_then(|d| d.view_timeline_name.clone());
            data.view_timeline_axis = src
                .as_ref()
                .map_or(TimelineAxis::Block, |d| d.view_timeline_axis);
        }),
        "view-timeline-name" => mutate_scroll_timeline(style, |data| {
            data.view_timeline_name = from
                .scroll_timeline
                .and_then(|h| h.data().view_timeline_name.clone());
        }),
        "view-timeline-axis" => mutate_scroll_timeline(style, |data| {
            data.view_timeline_axis = from
                .scroll_timeline
                .map_or(TimelineAxis::Block, |h| h.data().view_timeline_axis);
        }),
        "view-timeline-inset" => mutate_scroll_timeline(style, |data| {
            data.view_timeline_inset = from
                .scroll_timeline
                .map_or([ViewInset::Auto, ViewInset::Auto], |h| {
                    h.data().view_timeline_inset
                });
        }),
        "timeline-scope" => mutate_scroll_timeline(style, |data| {
            data.timeline_scope = from
                .scroll_timeline
                .and_then(|h| h.data().timeline_scope.clone());
        }),
        "animation-timeline" => mutate_scroll_timeline(style, |data| {
            data.animation_timeline = from
                .scroll_timeline
                .and_then(|h| h.data().animation_timeline.clone());
        }),
        "animation-range" | "animation-range-start" | "animation-range-end" => {
            mutate_scroll_timeline(style, |data| {
                let src = from.scroll_timeline.and_then(|h| h.data().animation_range);
                match property {
                    "animation-range" => data.animation_range = src,
                    "animation-range-start" => {
                        let mut range = data.animation_range.unwrap_or_default();
                        range.start = src.map_or_default(|r| r.start);
                        data.animation_range =
                            (range != AnimationRange::default()).then_some(range);
                    }
                    _ => {
                        let mut range = data.animation_range.unwrap_or_default();
                        range.end = src.map_or_default(|r| r.end);
                        data.animation_range =
                            (range != AnimationRange::default()).then_some(range);
                    }
                }
            });
        }
        "flex-direction" => style.flex_direction = from.flex_direction,
        "flex-wrap" => style.flex_wrap = from.flex_wrap,
        "justify-content" => style.justify_content = from.justify_content,
        "align-items" => style.align_items = from.align_items,
        "transform" => style.transform = from.transform,
        "transform-origin" => style.transform_origin = from.transform_origin,
        "transform-style" => style.transform_style_3d = from.transform_style_3d,
        "perspective" => style.perspective = from.perspective,
        "perspective-origin" => style.perspective_origin = from.perspective_origin,
        "backface-visibility" => style.backface_hidden = from.backface_hidden,
        "text-overflow" => style.text_overflow_ellipsis = from.text_overflow_ellipsis,
        "unicode-bidi" => style.unicode_bidi = from.unicode_bidi,
        "vertical-align" => style.vertical_align = from.vertical_align,
        _ => {}
    }
}

// a font shorthand as a canvas takes it: the size in pixels, the families and the face asked
// for, or none when the value names no size and family
pub(crate) fn canvas_font(
    value: &str,
) -> Option<(f32, crate::font::FontStack, crate::font::FontStyle)> {
    let mut style = Style::default_for(
        "",
        16.0,
        Color::BLACK,
        FontWeight::NORMAL,
        Default::default(),
    );
    if !apply_font_shorthand(&mut style, value) {
        return None;
    }
    let size = style
        .font_size
        .resolve(16.0, 16.0)
        .filter(|size| *size >= 0.0)?;
    Some((
        size,
        style.font_family,
        crate::layout::font_style(&style, size),
    ))
}

// whether the value was a font shorthand, with at least a size and a family
fn parse_font_variant_shorthand(value: &str) -> Option<(u8, u8)> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("normal") {
        return Some((0, 0));
    }
    if trimmed.eq_ignore_ascii_case("none") {
        return Some((crate::font::parse_variant_ligatures("none")?, 0));
    }
    let mut lig_words = Vec::new();
    let mut num_words = Vec::new();
    for word in trimmed.split_ascii_whitespace() {
        if crate::font::parse_variant_ligatures(word).is_some()
            && !word.eq_ignore_ascii_case("normal")
            && !word.eq_ignore_ascii_case("none")
        {
            lig_words.push(word);
        } else if crate::font::parse_variant_numeric(word).is_some()
            && !word.eq_ignore_ascii_case("normal")
        {
            num_words.push(word);
        } else {
            return None;
        }
    }
    let ligatures = if lig_words.is_empty() {
        0
    } else {
        crate::font::parse_variant_ligatures(&lig_words.join(" "))?
    };
    let numeric = if num_words.is_empty() {
        0
    } else {
        crate::font::parse_variant_numeric(&num_words.join(" "))?
    };
    Some((ligatures, numeric))
}

fn apply_font_shorthand(style: &mut Style, value: &str) -> bool {
    let words = split_words(value);
    let Some(size_index) = words.iter().position(|word| {
        parse_length(word.split('/').next().unwrap_or(word)).is_some()
            && !word.chars().all(|character| character.is_ascii_digit())
    }) else {
        return false;
    };
    let families = words[size_index + 1..].join(" ");
    if families.trim().is_empty() {
        return false;
    }
    // the shorthand resets what it leaves out
    style.italic = false;
    style.font_weight = FontWeight::NORMAL;
    style.font_variations = crate::font::FontVariations::default();
    style.optical_sizing = true;
    style.font_features = crate::font::FontFeatures::default();
    style.line_height = Length::Auto;
    style.line_height_absolute = false;
    for word in &words[..size_index] {
        match word.to_ascii_lowercase().as_str() {
            "italic" | "oblique" => style.italic = true,
            "normal" | "small-caps" => {}
            other => {
                if let Some(weight) = FontWeight::parse(other, style.font_weight) {
                    style.font_weight = weight;
                }
            }
        }
    }
    let mut size = words[size_index].splitn(2, '/');
    if let Some(font_size) = size.next().and_then(parse_length) {
        style.font_size = font_size;
    }
    if let Some((height, absolute)) = size.next().and_then(parse_line_height) {
        style.line_height = height;
        style.line_height_absolute = absolute;
    }
    style.font_family = crate::font::intern_font_stack(&families);
    true
}

// the properties this engine applies, for @supports
const SUPPORTED_PROPERTIES: &[&str] = &[
    "-webkit-app-region",
    "accent-color",
    "app-region",
    "scrollbar-color",
    "scrollbar-width",
    "scrollbar-gutter",
    "fill",
    "fill-opacity",
    "fill-rule",
    "stroke",
    "stroke-dasharray",
    "stroke-dashoffset",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-opacity",
    "stroke-width",
    "clip-rule",
    "mask-type",
    "stop-color",
    "stop-opacity",
    "text-decoration",
    "text-decoration-line",
    "text-decoration-style",
    "text-decoration-color",
    "text-decoration-thickness",
    "text-shadow",
    "-webkit-text-stroke",
    "-webkit-text-stroke-width",
    "-webkit-text-stroke-color",
    "-webkit-text-fill-color",
    "background-clip",
    "-webkit-background-clip",
    "-webkit-mask",
    "-webkit-mask-image",
    "-webkit-mask-position",
    "-webkit-mask-repeat",
    "-webkit-mask-size",
    "text-overflow",
    "font",
    "font-style",
    "font-variation-settings",
    "font-optical-sizing",
    "font-variant",
    "font-variant-ligatures",
    "font-variant-numeric",
    "font-kerning",
    "font-feature-settings",
    "marker",
    "marker-start",
    "marker-mid",
    "marker-end",
    "text-anchor",
    "dominant-baseline",
    "direction",
    "unicode-bidi",
    "word-wrap",
    "overflow-wrap",
    "word-break",
    "text-wrap",
    "text-wrap-mode",
    "text-wrap-style",
    "hyphens",
    "-webkit-hyphens",
    "white-space-collapse",
    "white-space",
    "align-content",
    "appearance",
    "align-items",
    "align-self",
    "animation",
    "animation-delay",
    "animation-direction",
    "animation-duration",
    "animation-fill-mode",
    "animation-iteration-count",
    "animation-name",
    "animation-play-state",
    "animation-timing-function",
    "aspect-ratio",
    "backdrop-filter",
    "backface-visibility",
    "background",
    "background-color",
    "background-image",
    "background-position",
    "background-repeat",
    "background-size",
    "border",
    "border-bottom",
    "border-bottom-color",
    "border-bottom-left-radius",
    "border-bottom-right-radius",
    "border-bottom-style",
    "border-bottom-width",
    "border-collapse",
    "border-color",
    "border-left",
    "border-left-color",
    "border-left-style",
    "border-left-width",
    "border-radius",
    "border-right",
    "border-right-color",
    "border-right-style",
    "border-right-width",
    "border-spacing",
    "border-style",
    "border-top",
    "border-top-color",
    "border-top-left-radius",
    "border-top-right-radius",
    "border-top-style",
    "border-top-width",
    "border-width",
    "bottom",
    "box-shadow",
    "box-sizing",
    "break-after",
    "break-before",
    "break-inside",
    "caption-side",
    "clear",
    "clip-path",
    "color",
    "column-count",
    "column-fill",
    "column-gap",
    "column-rule",
    "column-rule-color",
    "column-rule-style",
    "column-rule-width",
    "column-span",
    "column-width",
    "columns",
    "container",
    "container-name",
    "container-type",
    "content",
    "counter-increment",
    "counter-reset",
    "counter-set",
    "cursor",
    "display",
    "filter",
    "isolation",
    "mix-blend-mode",
    "flex",
    "flex-basis",
    "flex-direction",
    "flex-flow",
    "flex-grow",
    "flex-shrink",
    "flex-wrap",
    // forced colors are never applied, so there is nothing to opt out of
    "forced-color-adjust",
    "float",
    "font-family",
    "font-size",
    "font-weight",
    "gap",
    "grid",
    "grid-area",
    "grid-auto-columns",
    "grid-auto-flow",
    "grid-auto-rows",
    "grid-column",
    "grid-column-end",
    "grid-column-start",
    "grid-row",
    "grid-row-end",
    "grid-row-start",
    "grid-template",
    "grid-template-areas",
    "grid-template-columns",
    "grid-template-rows",
    "height",
    "inset",
    "justify-content",
    "justify-items",
    "justify-self",
    "left",
    "letter-spacing",
    "line-height",
    "list-style",
    "list-style-position",
    "list-style-type",
    "margin",
    "margin-bottom",
    "margin-left",
    "margin-right",
    "margin-top",
    "mask",
    "mask-image",
    "mask-position",
    "mask-repeat",
    "mask-size",
    "max-height",
    "max-width",
    "min-height",
    "min-width",
    "object-fit",
    "object-position",
    "opacity",
    "order",
    "outline",
    "outline-color",
    "outline-offset",
    "outline-style",
    "outline-width",
    "overflow",
    "overflow-x",
    "overflow-y",
    "overlay",
    "padding",
    "padding-bottom",
    "padding-left",
    "padding-right",
    "padding-top",
    "page",
    "page-break-after",
    "page-break-before",
    "page-break-inside",
    "perspective",
    "perspective-origin",
    "place-items",
    "place-self",
    "pointer-events",
    "position",
    "anchor-name",
    "anchor-scope",
    "position-anchor",
    "position-area",
    "position-try",
    "position-try-fallbacks",
    "position-try-order",
    "position-visibility",
    "scroll-timeline",
    "scroll-timeline-name",
    "scroll-timeline-axis",
    "view-timeline",
    "view-timeline-name",
    "view-timeline-axis",
    "view-timeline-inset",
    "timeline-scope",
    "animation-timeline",
    "animation-range",
    "animation-range-start",
    "animation-range-end",
    "color-interpolation-filters",
    "flood-color",
    "flood-opacity",
    "right",
    "rotate",
    "row-gap",
    "scale",
    "table-layout",
    "text-align",
    "text-transform",
    "top",
    // the engine turns no touch into a pan or a zoom of its own
    "touch-action",
    "transform",
    "transform-origin",
    "transform-style",
    "transition",
    "transition-behavior",
    "transition-delay",
    "transition-duration",
    "transition-property",
    "transition-timing-function",
    "translate",
    "user-select",
    "vector-effect",
    "vertical-align",
    "visibility",
    "content-visibility",
    "contain-intrinsic-size",
    "contain-intrinsic-width",
    "contain-intrinsic-height",
    "contain-intrinsic-inline-size",
    "contain-intrinsic-block-size",
    "writing-mode",
    "text-orientation",
    "inline-size",
    "block-size",
    "min-inline-size",
    "max-inline-size",
    "min-block-size",
    "max-block-size",
    "margin-inline",
    "margin-inline-start",
    "margin-inline-end",
    "margin-block",
    "margin-block-start",
    "margin-block-end",
    "padding-inline",
    "padding-inline-start",
    "padding-inline-end",
    "padding-block",
    "padding-block-start",
    "padding-block-end",
    "inset-inline",
    "inset-inline-start",
    "inset-inline-end",
    "inset-block",
    "inset-block-start",
    "inset-block-end",
    "border-inline",
    "border-inline-width",
    "border-inline-style",
    "border-inline-color",
    "border-inline-start",
    "border-inline-start-width",
    "border-inline-start-style",
    "border-inline-start-color",
    "border-inline-end",
    "border-inline-end-width",
    "border-inline-end-style",
    "border-inline-end-color",
    "border-block",
    "border-block-width",
    "border-block-style",
    "border-block-color",
    "border-block-start",
    "border-block-start-width",
    "border-block-start-style",
    "border-block-start-color",
    "border-block-end",
    "border-block-end-width",
    "border-block-end-style",
    "border-block-end-color",
    "border-start-start-radius",
    "border-start-end-radius",
    "border-end-start-radius",
    "border-end-end-radius",
    "overflow-inline",
    "overflow-block",
    "width",
    "z-index",
];

pub(crate) fn is_supported_property(property: &str) -> bool {
    SUPPORTED_PROPERTIES.contains(&property.to_ascii_lowercase().as_str())
}

const CSS_WIDE_KEYWORDS: [&str; 5] = ["inherit", "initial", "unset", "revert", "revert-layer"];

// a length, a percentage where allowed, or a math function of them; a unitless number is a
// length only when it is zero
fn length_token(token: &str, percent: bool) -> bool {
    if token == "0" {
        return true;
    }
    if token.parse::<f64>().is_ok() || (!percent && token.ends_with('%')) {
        return false;
    }
    matches!(parse_length(token), Some(len) if len != Length::Auto)
}

fn number_token(token: &str) -> Option<f64> {
    let token = token.strip_prefix('+').unwrap_or(token);
    (!token.is_empty() && !token.contains(|c: char| c.is_ascii_alphabetic() && c != 'e'))
        .then(|| token.parse().ok())
        .flatten()
}

fn time_token(token: &str) -> bool {
    let token = token.to_ascii_lowercase();
    let digits = token.strip_suffix("ms").or_else(|| token.strip_suffix('s'));
    digits.and_then(number_token).is_some() || (token.starts_with("calc(") && token.ends_with(')'))
}

// whether a value fits the numeric grammar of a box, spacing, number or timing property;
// none for properties whose values are checked elsewhere or not at all
fn numeric_grammar_accepts(property: &str, value: &str) -> Option<bool> {
    let lower = value.trim().to_ascii_lowercase();
    if CSS_WIDE_KEYWORDS.contains(&lower.as_str())
        || lower.contains("var(")
        || lower.contains("env(")
    {
        return Some(true);
    }
    // whitespace inside a function such as calc() does not separate values
    let mut tokens: Vec<&str> = Vec::new();
    let (mut depth, mut start) = (0_i32, None);
    for (index, character) in lower.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => depth -= 1,
            found if found.is_ascii_whitespace() && depth == 0 => {
                if let Some(begin) = start.take() {
                    tokens.push(&lower[begin..index]);
                }
                continue;
            }
            _ => {}
        }
        start.get_or_insert(index);
    }
    if let Some(begin) = start {
        tokens.push(&lower[begin..]);
    }
    let sides = |most: usize, keywords: &[&str], percent: bool| {
        (1..=most).contains(&tokens.len())
            && tokens
                .iter()
                .all(|token| keywords.contains(token) || length_token(token, percent))
    };
    let anchor_sides = |most: usize, keywords: &[&str], percent: bool, allow_anchor: bool| {
        (1..=most).contains(&tokens.len())
            && tokens.iter().all(|token| {
                keywords.contains(token)
                    || length_token(token, percent)
                    || is_valid_anchor_expr(token, allow_anchor)
            })
    };
    let sizes = [
        "auto",
        "min-content",
        "max-content",
        "fit-content",
        "stretch",
        "-webkit-fill-available",
    ];
    let border = ["thin", "medium", "thick"];
    let single_number = || match &tokens[..] {
        [token] => number_token(token),
        _ => None,
    };
    Some(match property {
        "width" | "height" | "inline-size" | "block-size" => anchor_sides(1, &sizes, true, false),
        "min-width" | "min-height" | "min-inline-size" | "min-block-size" => {
            anchor_sides(1, &sizes, true, false)
        }
        "max-width" | "max-height" | "max-inline-size" | "max-block-size" => anchor_sides(
            1,
            &[
                "none",
                "min-content",
                "max-content",
                "fit-content",
                "stretch",
            ],
            true,
            false,
        ),
        "margin-top"
        | "margin-right"
        | "margin-bottom"
        | "margin-left"
        | "margin-inline-start"
        | "margin-inline-end"
        | "margin-block-start"
        | "margin-block-end" => sides(1, &["auto"], true),
        "top" | "right" | "bottom" | "left" | "inset-block-start" | "inset-block-end"
        | "inset-inline-start" | "inset-inline-end" => anchor_sides(1, &["auto"], true, true),
        "margin-inline" | "margin-block" => sides(2, &["auto"], true),
        "inset-inline" | "inset-block" => anchor_sides(2, &["auto"], true, true),
        "margin" => sides(4, &["auto"], true),
        "inset" => anchor_sides(4, &["auto"], true, true),
        "padding-top"
        | "padding-right"
        | "padding-bottom"
        | "padding-left"
        | "padding-inline-start"
        | "padding-inline-end"
        | "padding-block-start"
        | "padding-block-end" => sides(1, &[], true),
        "padding-inline" | "padding-block" => sides(2, &[], true),
        "padding" => sides(4, &[], true),
        "gap" => sides(2, &["normal"], true),
        "row-gap" | "column-gap" => sides(1, &["normal"], true),
        "flex-basis" => sides(
            1,
            &[
                "auto",
                "content",
                "min-content",
                "max-content",
                "fit-content",
            ],
            true,
        ),
        "text-indent" => sides(1, &[], true),
        "letter-spacing" | "word-spacing" => sides(1, &["normal"], true),
        "font-size" => sides(
            1,
            &[
                "xx-small",
                "x-small",
                "small",
                "medium",
                "large",
                "x-large",
                "xx-large",
                "xxx-large",
                "larger",
                "smaller",
                "math",
            ],
            true,
        ),
        "border-width" => sides(4, &border, false),
        "border-inline-width" | "border-block-width" => sides(2, &border, false),
        "border-top-width"
        | "border-right-width"
        | "border-bottom-width"
        | "border-left-width"
        | "border-inline-start-width"
        | "border-inline-end-width"
        | "border-block-start-width"
        | "border-block-end-width"
        | "outline-width" => sides(1, &border, false),
        "opacity" | "fill-opacity" | "stroke-opacity" => match &tokens[..] {
            [token] => {
                number_token(token).is_some()
                    || token.strip_suffix('%').and_then(number_token).is_some()
            }
            _ => false,
        },
        "z-index" => lower == "auto" || single_number().is_some_and(|number| number.fract() == 0.0),
        "order" => single_number().is_some_and(|number| number.fract() == 0.0),
        "flex-grow" | "flex-shrink" => single_number().is_some_and(|number| number >= 0.0),
        "line-height" => {
            lower == "normal"
                || single_number().is_some_and(|number| number >= 0.0)
                || sides(1, &[], true)
        }
        "transition-duration" | "transition-delay" | "animation-delay" => {
            lower.split(',').all(|item| time_token(item.trim()))
        }
        "animation-duration" => lower
            .split(',')
            .all(|item| item.trim() == "auto" || time_token(item.trim())),
        _ => return None,
    })
}

pub(crate) fn supports_declaration(property: &str, value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    if property.starts_with("--") {
        return true;
    }
    let property = property.to_ascii_lowercase();
    if !SUPPORTED_PROPERTIES.contains(&property.as_str()) {
        return false;
    }
    if let Some(accepted) = numeric_grammar_accepts(&property, value) {
        return accepted;
    }
    match property.as_str() {
        "display" => {
            let keyword = value.trim().to_ascii_lowercase();
            keyword == "block" || {
                let mut style = Style::default_for(
                    "div",
                    16.0,
                    Color::BLACK,
                    FontWeight::NORMAL,
                    InheritedText::default(),
                );
                apply_declaration(&mut style, "display", &keyword);
                style.display != Display::Block
            }
        }
        "position" => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "static" | "relative" | "absolute" | "fixed" | "sticky"
        ),
        "font-variant" => parse_font_variant_shorthand(value).is_some(),
        "font-variant-ligatures" => crate::font::parse_variant_ligatures(value).is_some(),
        "font-variant-numeric" => crate::font::parse_variant_numeric(value).is_some(),
        "font-kerning" => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "auto" | "normal" | "none"
        ),
        "font-feature-settings" => crate::font::parse_feature_settings(value).is_some(),
        "text-shadow" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_text_shadows(value).is_some()
        }
        "clip-path" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || lower == "none"
                || crate::svg::parse_url_ref(value).is_some()
                || crate::clip_path::ClipPath::parse(value).is_some()
        }
        "filter" | "backdrop-filter" => parse_filter_list(value).is_some(),
        "content-visibility" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || ContentVisibility::parse(value).is_some()
        }
        "contain-intrinsic-size" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_contain_intrinsic_size(value).is_some()
        }
        "contain-intrinsic-width"
        | "contain-intrinsic-height"
        | "contain-intrinsic-inline-size"
        | "contain-intrinsic-block-size" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_contain_intrinsic_one(value).is_some()
        }
        "grid-template-columns" | "grid-template-rows" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || Tracks::parse(value).is_some()
        }
        "grid-auto-columns" | "grid-auto-rows" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || Tracks::parse_auto(value).is_some()
        }
        "transform-style" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || matches!(lower.as_str(), "flat" | "preserve-3d")
        }
        "backface-visibility" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || matches!(lower.as_str(), "visible" | "hidden")
        }
        "perspective" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || lower == "none"
                || parse_perspective_px(&lower).is_some()
        }
        "writing-mode" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || WritingMode::parse(&lower).is_some()
        }
        "text-orientation" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || TextOrientation::parse(&lower).is_some()
        }
        "unicode-bidi" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || UnicodeBidi::parse(&lower).is_some()
        }
        "text-wrap" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_text_wrap_shorthand(&lower).is_some()
        }
        "text-wrap-mode" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || matches!(lower.as_str(), "wrap" | "nowrap")
        }
        "text-wrap-style" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || TextWrapStyle::parse(&lower).is_some()
        }
        "hyphens" | "-webkit-hyphens" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || Hyphens::parse(&lower).is_some()
        }
        "overflow-wrap" | "word-wrap" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || matches!(lower.as_str(), "normal" | "break-word" | "anywhere")
        }
        "mix-blend-mode" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || BlendMode::parse(&lower).is_some()
        }
        "isolation" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || matches!(lower.as_str(), "auto" | "isolate")
        }
        "overlay" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || matches!(lower.as_str(), "none" | "auto")
        }
        "transition-behavior" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || (!lower.is_empty()
                    && split_top_level(&lower)
                        .into_iter()
                        .all(|part| matches!(part.trim(), "normal" | "allow-discrete")))
        }
        "anchor-name" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_anchor_names(value).is_some()
        }
        "anchor-scope" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_anchor_scope(value).is_some()
        }
        "position-anchor" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_position_anchor(value).is_some()
        }
        "position-area" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || lower == "none"
                || PositionArea::parse(value).is_some()
        }
        "position-try-fallbacks" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_position_try_fallbacks(value).is_some()
        }
        "position-try-order" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || PositionTryOrder::parse(value).is_some()
        }
        "position-try" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_position_try_shorthand(value).is_some()
        }
        "position-visibility" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || PositionVisibility::parse(value).is_some()
        }
        "column-count" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_column_count(value).is_some()
        }
        "column-width" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_column_width(value).is_some()
        }
        "columns" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_columns_shorthand(value).is_some()
        }
        "column-rule" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_column_rule_shorthand(value).is_some()
        }
        "column-rule-width" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_line_width(value).is_some()
        }
        "column-rule-style" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || BorderStyle::parse(&lower).is_some()
        }
        "column-rule-color" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || lower == "currentcolor"
                || parse_color(value).is_some()
        }
        "column-span" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || matches!(lower.as_str(), "none" | "all")
        }
        "column-fill" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || matches!(lower.as_str(), "balance" | "auto")
        }
        "break-before" | "break-after" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || BreakEdge::parse(&lower).is_some()
        }
        "break-inside" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || BreakInside::parse(&lower).is_some()
        }
        "page-break-before" | "page-break-after" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || BreakEdge::parse_legacy_page_break(&lower).is_some()
        }
        "page-break-inside" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || BreakInside::parse_legacy_page_break(&lower).is_some()
        }
        "page" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || lower == "auto"
                || is_valid_custom_ident(value.trim())
        }
        "counter-reset" | "counter-set" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_counter_ops(value, 0).is_some()
        }
        "counter-increment" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_counter_ops(value, 1).is_some()
        }
        "scroll-timeline" | "view-timeline" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_named_timeline_shorthand(value).is_some()
        }
        "scroll-timeline-name" | "view-timeline-name" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || lower == "none"
                || parse_dashed_ident(first_top_level_item(value)).is_some()
        }
        "scroll-timeline-axis" | "view-timeline-axis" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || TimelineAxis::parse(first_top_level_item(value)).is_some()
        }
        "view-timeline-inset" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || ViewInset::parse_pair(first_top_level_item(value)).is_some()
        }
        "timeline-scope" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_timeline_scope(value).is_some()
        }
        "animation-timeline" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_animation_timeline(value).is_some()
        }
        "animation-range" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_animation_range(value).is_some()
        }
        "animation-range-start" | "animation-range-end" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || parse_range_point(value).is_some()
        }
        "color-interpolation-filters" => {
            let lower = value.trim().to_ascii_lowercase();
            CSS_WIDE_KEYWORDS.contains(&lower.as_str())
                || lower.contains("var(")
                || matches!(lower.as_str(), "auto" | "srgb" | "linearrgb")
        }
        _ => true,
    }
}

// an @import: what to fetch, and the conditional rules its text goes inside
pub(crate) struct StyleImport {
    pub(crate) url: String,
    pub(crate) open: String,
    pub(crate) close: String,
}

// the @import rules a stylesheet starts with, the @layer statements among them, and the
// rest of its text; imports after the first other rule are ignored, as CSS requires
pub(crate) fn leading_imports(source: &str) -> (Vec<StyleImport>, String, String) {
    let (source, _) = strip_comments(source);
    let mut imports = Vec::new();
    let mut statements = String::new();
    let mut cursor = 0;
    loop {
        let before = cursor;
        let Some(Ok(CssItem::Statement(text))) = next_css_item(&source, &mut cursor) else {
            cursor = before;
            break;
        };
        let (name, prelude) = at_rule_name(text);
        match name.as_deref() {
            Some("charset") => {}
            Some("layer") => {
                statements.push_str(text);
                statements.push_str(";\n");
            }
            Some("import") => {
                if let Some(import) = parse_import(prelude) {
                    imports.push(import);
                }
            }
            _ => {
                cursor = before;
                break;
            }
        }
    }
    let rest = source[cursor..].to_string();
    (imports, statements, rest)
}

fn parse_import(prelude: &str) -> Option<StyleImport> {
    let prelude = prelude.trim();
    let (url, mut rest) = if let Some(after) = prelude.strip_prefix("url(") {
        let end = after.find(')')?;
        (
            after[..end].trim().trim_matches(['"', '\'']).to_string(),
            &after[end + 1..],
        )
    } else {
        let quote = prelude
            .chars()
            .next()
            .filter(|character| matches!(character, '"' | '\''))?;
        let end = prelude[1..].find(quote)? + 1;
        (prelude[1..end].to_string(), &prelude[end + 1..])
    };
    let mut open = String::new();
    let mut close = String::new();
    rest = rest.trim();
    if let Some(after) = rest.strip_prefix("layer") {
        let name = if let Some(arguments) = after.strip_prefix('(') {
            let end = arguments.find(')')?;
            rest = arguments[end + 1..].trim();
            arguments[..end].trim().to_string()
        } else {
            rest = after.trim();
            String::new()
        };
        open.push_str(&format!("@layer {name} {{\n"));
        close.insert_str(0, "\n}");
    }
    if let Some(after) = rest.strip_prefix("supports(") {
        let mut depth = 1_usize;
        let end = after.char_indices().find_map(|(index, character)| {
            match character {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(index);
                    }
                }
                _ => {}
            }
            None
        })?;
        open.push_str(&format!("@supports ({}) {{\n", &after[..end]));
        close.insert_str(0, "\n}");
        rest = after[end + 1..].trim();
    }
    if !rest.is_empty() {
        open.push_str(&format!("@media {rest} {{\n"));
        close.insert_str(0, "\n}");
    }
    (!url.is_empty()).then_some(StyleImport { url, open, close })
}

// a media query list from script, such as matchMedia's; one that does not parse matches
// nothing
pub(crate) fn media_query_matches(query: &str, state: &StyleState) -> bool {
    MediaQueryList::parse(query).matches(state)
}

fn parse_declaration(text: &str) -> Result<Declaration, String> {
    let Some(colon) = text.find(':') else {
        return Err(format!("declaration has no colon: {text}"));
    };
    let property_name = text[..colon].trim();
    let property = if property_name.starts_with("--") {
        property_name.to_string()
    } else {
        property_name.to_ascii_lowercase()
    };
    let mut value = text[colon + 1..].trim();
    let mut important = false;
    if let Some(bang) = value.rfind('!')
        && value[bang + 1..].trim().eq_ignore_ascii_case("important")
    {
        important = true;
        value = value[..bang].trim_end();
    }
    // a custom property may be empty, as lightningcss's light-dark() fallback relies on
    if property.is_empty() || (value.is_empty() && !property.starts_with("--")) {
        return Err(format!("invalid declaration: {text}"));
    }
    if property == "text-shadow" {
        let lower = value.to_ascii_lowercase();
        if !CSS_WIDE_KEYWORDS.contains(&lower.as_str())
            && !lower.contains("var(")
            && !lower.contains("env(")
            && parse_text_shadows(value).is_none()
        {
            return Err(format!("invalid text-shadow declaration: {text}"));
        }
    } else if property == "clip-path" {
        let lower = value.to_ascii_lowercase();
        if !CSS_WIDE_KEYWORDS.contains(&lower.as_str())
            && lower != "none"
            && !lower.contains("var(")
            && !lower.contains("env(")
            && crate::svg::parse_url_ref(value).is_none()
            && crate::clip_path::ClipPath::parse(value).is_none()
        {
            return Err(format!("invalid clip-path declaration: {text}"));
        }
    }
    Ok(Declaration {
        property,
        value: value.to_string(),
        important,
    })
}

fn parse_declarations(
    source: &str,
    mut dropped: Option<&mut Vec<String>>,
) -> Result<Vec<Declaration>, String> {
    let mut declarations = Vec::new();
    let mut cursor = 0;
    while let Some(item) = next_css_item(source, &mut cursor) {
        match item {
            Ok(CssItem::Statement(text)) => match parse_declaration(text) {
                Ok(declaration) => declarations.push(declaration),
                Err(error) => drop_or_fail(dropped.as_deref_mut(), error)?,
            },
            Ok(CssItem::Block { header, .. }) => drop_or_fail(
                dropped.as_deref_mut(),
                format!("a declaration list cannot hold the rule {header}"),
            )?,
            Err(error) => drop_or_fail(dropped.as_deref_mut(), error)?,
        }
    }
    Ok(declarations)
}

// the rendering defaults of the HTML standard for the properties this engine applies
pub(crate) const USER_AGENT_CSS: &str = r#"
body { margin: 8px }
p, blockquote, figure, dl, ul, ol, menu, pre, listing, xmp, plaintext { margin-top: 1em; margin-bottom: 1em }
blockquote, figure { margin-left: 40px; margin-right: 40px }
h1 { margin-top: 0.67em; margin-bottom: 0.67em; font-size: 2em; font-weight: bold }
h2 { margin-top: 0.83em; margin-bottom: 0.83em; font-size: 1.5em; font-weight: bold }
h3 { margin-top: 1em; margin-bottom: 1em; font-size: 1.17em; font-weight: bold }
h4 { margin-top: 1.33em; margin-bottom: 1.33em; font-weight: bold }
h5 { margin-top: 1.67em; margin-bottom: 1.67em; font-size: 0.83em; font-weight: bold }
h6 { margin-top: 2.33em; margin-bottom: 2.33em; font-size: 0.67em; font-weight: bold }
b, strong { font-weight: bolder }
th, optgroup { font-weight: bold }
em, i, cite, var, dfn, address { font-style: italic }
small, sub, sup { font-size: smaller }
sub { vertical-align: sub }
sup { vertical-align: super }
code, kbd, pre, samp, tt, listing, xmp, plaintext { font-family: monospace }
pre, listing, xmp, plaintext { white-space: pre }
[dir="rtl" i] { direction: rtl; unicode-bidi: isolate }
[dir="ltr" i] { direction: ltr; unicode-bidi: isolate }
[dir="auto" i], bdi { unicode-bidi: isolate }
bdo, bdo[dir] { unicode-bidi: isolate-override }
textarea[dir="auto" i], pre[dir="auto" i] { unicode-bidi: plaintext }
textarea { white-space: pre-wrap }
nobr { white-space: nowrap }
td[nowrap], th[nowrap] { white-space: nowrap }
mark { background-color: yellow; color: black }
a:any-link { color: #0000ee; cursor: pointer; text-decoration: underline }
u, ins { text-decoration: underline }
s, strike, del { text-decoration: line-through }
center, th, caption { text-align: center }
ul, ol, menu { padding-left: 40px }
ul, menu { list-style-type: disc }
ol { list-style-type: decimal }
ul ul, ol ul, menu ul, ul ol, ol ol, menu ol, ul menu, ol menu, menu menu { margin-top: 0; margin-bottom: 0 }
ul ul, ol ul, menu ul, ul menu, ol menu, menu menu { list-style-type: circle }
:is(ul, ol, menu) :is(ul, ol, menu) ul, :is(ul, ol, menu) :is(ul, ol, menu) menu { list-style-type: square }
dd { margin-left: 40px }
table { border-spacing: 2px; border-collapse: separate }
td, th { padding: 1px }
hr { margin: 0.5em auto; border-style: inset; border-width: 1px; color: gray; overflow: hidden }
fieldset { margin-left: 2px; margin-right: 2px; padding: 0.35em 0.75em 0.625em; border: 2px groove #c0c0c0 }
legend { padding-left: 2px; padding-right: 2px }
iframe { border: 2px inset }
video { object-fit: contain }
audio:not([controls]) { display: none }
dialog:not([open]), input[type="hidden" i], datalist, template { display: none }
dialog { position: absolute; left: 0; right: 0; width: fit-content; height: fit-content; margin: auto; border: solid; padding: 1em; background-color: white; color: black }
dialog:modal { position: fixed; overflow: auto; top: 0; bottom: 0; max-width: calc(100% - 6px - 2em); max-height: calc(100% - 6px - 2em); user-select: text; visibility: visible; overlay: auto }
dialog:modal::backdrop { display: block; position: fixed; inset: 0; background-color: rgba(0, 0, 0, 0.1) }
input, button, select, textarea { font-style: normal; font-weight: 400; font-size: 13.3333px; line-height: normal; font-family: Arial; color: black; letter-spacing: normal; word-spacing: normal; text-transform: none; text-indent: 0; text-shadow: none; text-align: start; margin: 0 }
input, textarea, select, button, meter, progress { display: inline-block; cursor: default }
input:not([type]), input[type="text" i], input[type="search" i], input[type="email" i], input[type="url" i], input[type="tel" i], input[type="password" i], input[type="number" i], input[type="date" i], input[type="datetime-local" i], input[type="month" i], input[type="week" i], input[type="time" i], textarea {
  padding: 1px 2px; border: 1px solid #767676; border-radius: 2px; background-color: white; cursor: text
}
textarea { padding: 2px; overflow: auto }
button, input[type="button" i], input[type="submit" i], input[type="reset" i], input[type="file" i]::file-selector-button, select {
  padding: 1px 6px; border: 1px solid #767676; border-radius: 3px; background-color: #efefef; text-align: center
}
select { padding: 1px 20px 1px 4px; text-align: start; background-color: white }
button, select, meter, progress, input[type="button" i], input[type="submit" i], input[type="reset" i], input[type="color" i], input[type="search" i] { box-sizing: border-box }
[popover]:not(:popover-open):not(dialog[open]) { display: none }
[popover]:popover-open { overlay: auto }
[popover] { position: fixed; inset: 0; width: fit-content; height: fit-content; margin: auto; border: solid; padding: 0.25em; overflow: auto; color: CanvasText; background-color: Canvas }
input[type="checkbox" i], input[type="radio" i] { box-sizing: border-box; width: 13px; height: 13px; margin: 3px 3px 3px 4px; padding: 0; border: 1px solid #767676; border-radius: 2px; background-color: white }
input[type="radio" i] { border-radius: 50%; margin: 3px 3px 0 5px }
input[type="range" i] { width: 129px; height: 16px; margin: 2px; padding: 0; border: none; background-color: transparent }
input[type="range" i]::-webkit-slider-runnable-track, input[type="range" i]::-webkit-slider-thumb { display: block; box-sizing: border-box }
input[type="color" i] { width: 50px; height: 27px; padding: 1px 2px; border: 1px solid #767676; border-radius: 2px; background-color: #efefef }
input[type="file" i] { padding: 0; border: none }
progress { width: 10em; height: 1em; border-radius: 0.5em; background-color: #efefef; border: 1px solid #c0c0c0; overflow: hidden }
meter { width: 5em; height: 1em; border-radius: 0.5em; background-color: #efefef; border: 1px solid #c0c0c0; overflow: hidden }
option, optgroup { display: block }
input::placeholder, textarea::placeholder { color: #757575 }
input:disabled, button:disabled, select:disabled, textarea:disabled { color: #6d6d6d; cursor: default }
button:disabled, select:disabled, input[type="button" i]:disabled, input[type="submit" i]:disabled, input[type="reset" i]:disabled { background-color: #f4f4f4; border-color: #c4c4c4 }
select:disabled { opacity: 0.7 }
"#;

thread_local! {
    // parsed once per engine thread and dropped cleanly when the thread exits
    static USER_AGENT_SHEET: Stylesheet = {
        let mut sheet = Stylesheet::parse(USER_AGENT_CSS).expect("the user agent stylesheet parses");
        for rule in &mut sheet.rules {
            rule.layer = USER_AGENT_LAYER;
        }
        sheet
    };
}

fn with_user_agent_sheet<R>(f: impl FnOnce(&Stylesheet) -> R) -> R {
    USER_AGENT_SHEET.with(f)
}

// what the cascade is collecting declarations for
#[derive(Clone, Copy)]
struct CascadeTarget<'b> {
    element: &'b Element,
    document: &'b Document,
    node: NodeId,
    pseudo: Option<PseudoElement>,
    state: &'b StyleState,
    // only rules that name the shadow host, as a shadow tree's own sheet styles its host
    host_only: bool,
}

thread_local! {
    // the element's color while its declarations apply, for currentColor
    static CURRENT_COLOR: std::cell::Cell<Color> = const { std::cell::Cell::new(Color::BLACK) };
}

pub(crate) fn parse_color(value: &str) -> Option<Color> {
    crate::colors::parse(value, CURRENT_COLOR.with(std::cell::Cell::get))
}

fn ascii_lower<'a>(value: &'a str) -> Cow<'a, str> {
    let trimmed = value.trim();
    if trimmed.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Cow::Owned(trimmed.to_ascii_lowercase())
    } else {
        Cow::Borrowed(trimmed)
    }
}

fn apply_declaration(style: &mut Style, property: &str, value: &str) {
    CURRENT_COLOR.with(|current| current.set(style.color));
    match property {
        "display" => {
            style.display = match ascii_lower(value).as_ref() {
                "none" => Display::None,
                "flex" => Display::Flex,
                "grid" => Display::Grid,
                "inline" => Display::Inline,
                "inline-block" => Display::InlineBlock,
                "inline-flex" => Display::InlineFlex,
                "inline-grid" => Display::InlineGrid,
                "flow-root" => Display::FlowRoot,
                "list-item" => Display::ListItem,
                "table" => Display::Table,
                "inline-table" => Display::InlineTable,
                "table-row-group" => Display::TableRowGroup,
                "table-header-group" => Display::TableHeaderGroup,
                "table-footer-group" => Display::TableFooterGroup,
                "table-row" => Display::TableRow,
                "table-cell" => Display::TableCell,
                "table-caption" => Display::TableCaption,
                "table-column" => Display::TableColumn,
                "table-column-group" => Display::TableColumnGroup,
                _ => Display::Block,
            };
        }
        "float" => {
            style.float = match ascii_lower(value).as_ref() {
                "left" => Float::Left,
                "right" => Float::Right,
                "inline-start" => {
                    if style.rtl {
                        Float::Right
                    } else {
                        Float::Left
                    }
                }
                "inline-end" => {
                    if style.rtl {
                        Float::Left
                    } else {
                        Float::Right
                    }
                }
                _ => Float::None,
            };
        }
        "clear" => {
            style.clear = match ascii_lower(value).as_ref() {
                "left" => Clear::Left,
                "right" => Clear::Right,
                "inline-start" => {
                    if style.rtl {
                        Clear::Right
                    } else {
                        Clear::Left
                    }
                }
                "inline-end" => {
                    if style.rtl {
                        Clear::Left
                    } else {
                        Clear::Right
                    }
                }
                "both" => Clear::Both,
                _ => Clear::None,
            };
        }
        "position" => {
            style.position = match ascii_lower(value).as_ref() {
                "relative" => Position::Relative,
                "sticky" => Position::Sticky,
                "absolute" => Position::Absolute,
                "fixed" => Position::Fixed,
                _ => Position::Static,
            };
        }
        "z-index" => style.z_index = parse_z_index(value),
        "anchor-name" => {
            if let Some(names) = parse_anchor_names(value) {
                mutate_anchor_style(style, |data| data.anchor_names = names);
            }
        }
        "anchor-scope" => {
            if let Some(scope) = parse_anchor_scope(value) {
                mutate_anchor_style(style, |data| data.anchor_scope = scope);
            }
        }
        "position-anchor" => {
            if let Some(anchor) = parse_position_anchor(value) {
                mutate_anchor_style(style, |data| data.position_anchor = anchor);
            }
        }
        "position-area" => {
            let trimmed = value.trim();
            if trimmed.eq_ignore_ascii_case("none") {
                if style.anchor.is_some() {
                    mutate_anchor_style(style, |data| {
                        data.position_area = None;
                        data.resolved_area_override = None;
                    });
                }
            } else if let Some(area) = PositionArea::parse(trimmed) {
                mutate_anchor_style(style, |data| {
                    data.position_area = Some(area);
                    data.resolved_area_override = None;
                });
            }
        }
        "position-try-fallbacks" => {
            if let Some(fallbacks) = parse_position_try_fallbacks(value) {
                mutate_anchor_style(style, |data| data.try_fallbacks = fallbacks);
            }
        }
        "position-try-order" => {
            if let Some(order) = PositionTryOrder::parse(value) {
                mutate_anchor_style(style, |data| data.try_order = order);
            }
        }
        "position-try" => {
            if let Some((order, fallbacks)) = parse_position_try_shorthand(value) {
                mutate_anchor_style(style, |data| {
                    data.try_order = order;
                    data.try_fallbacks = fallbacks;
                });
            }
        }
        "position-visibility" => {
            if let Some(vis) = PositionVisibility::parse(value) {
                mutate_anchor_style(style, |data| data.visibility = vis);
            }
        }
        "scroll-timeline" => {
            if let Some((name, axis)) = parse_named_timeline_shorthand(value) {
                mutate_scroll_timeline(style, |data| {
                    data.scroll_timeline_name = name;
                    data.scroll_timeline_axis = axis;
                });
            }
        }
        "scroll-timeline-name" => {
            let first = first_top_level_item(value);
            if first.eq_ignore_ascii_case("none") {
                mutate_scroll_timeline(style, |data| data.scroll_timeline_name = None);
            } else if let Some(name) = parse_dashed_ident(first) {
                mutate_scroll_timeline(style, |data| data.scroll_timeline_name = Some(name));
            }
        }
        "scroll-timeline-axis" => {
            if let Some(axis) = TimelineAxis::parse(first_top_level_item(value)) {
                mutate_scroll_timeline(style, |data| data.scroll_timeline_axis = axis);
            }
        }
        "view-timeline" => {
            if let Some((name, axis)) = parse_named_timeline_shorthand(value) {
                mutate_scroll_timeline(style, |data| {
                    data.view_timeline_name = name;
                    data.view_timeline_axis = axis;
                });
            }
        }
        "view-timeline-name" => {
            let first = first_top_level_item(value);
            if first.eq_ignore_ascii_case("none") {
                mutate_scroll_timeline(style, |data| data.view_timeline_name = None);
            } else if let Some(name) = parse_dashed_ident(first) {
                mutate_scroll_timeline(style, |data| data.view_timeline_name = Some(name));
            }
        }
        "view-timeline-axis" => {
            if let Some(axis) = TimelineAxis::parse(first_top_level_item(value)) {
                mutate_scroll_timeline(style, |data| data.view_timeline_axis = axis);
            }
        }
        "view-timeline-inset" => {
            if let Some(inset) = ViewInset::parse_pair(first_top_level_item(value)) {
                mutate_scroll_timeline(style, |data| data.view_timeline_inset = inset);
            }
        }
        "timeline-scope" => {
            if let Some(scope) = parse_timeline_scope(value) {
                mutate_scroll_timeline(style, |data| data.timeline_scope = scope);
            }
        }
        "animation-timeline" => {
            if let Some(tl) = parse_animation_timeline(value) {
                mutate_scroll_timeline(style, |data| data.animation_timeline = Some(tl));
            }
        }
        "animation-range" => {
            if let Some(range) = parse_animation_range(value) {
                mutate_scroll_timeline(style, |data| data.animation_range = Some(range));
            }
        }
        "animation-range-start" => {
            if let Some(point) = parse_range_point(value) {
                mutate_scroll_timeline(style, |data| {
                    let mut range = data.animation_range.unwrap_or_default();
                    range.start = point;
                    data.animation_range = Some(range);
                });
            }
        }
        "animation-range-end" => {
            if let Some(point) = parse_range_point(value) {
                mutate_scroll_timeline(style, |data| {
                    let mut range = data.animation_range.unwrap_or_default();
                    range.end = point;
                    data.animation_range = Some(range);
                });
            }
        }
        "inset" => {
            if style.anchor.is_some() || contains_anchor_fn(value) {
                apply_inset_shorthand_with_anchor(style, value);
            } else {
                style.inset = parse_edges(value);
            }
        }
        "top" => {
            if let Some(len) = parse_length(value) {
                style.inset.top = len;
                if style.anchor.is_some() {
                    clear_anchor_inset(style, 0);
                }
            } else if is_valid_anchor_expr(value, true) {
                style.inset.top = Length::Auto;
                set_anchor_inset(style, 0, value);
            }
        }
        "right" => {
            if let Some(len) = parse_length(value) {
                style.inset.right = len;
                if style.anchor.is_some() {
                    clear_anchor_inset(style, 1);
                }
            } else if is_valid_anchor_expr(value, true) {
                style.inset.right = Length::Auto;
                set_anchor_inset(style, 1, value);
            }
        }
        "bottom" => {
            if let Some(len) = parse_length(value) {
                style.inset.bottom = len;
                if style.anchor.is_some() {
                    clear_anchor_inset(style, 2);
                }
            } else if is_valid_anchor_expr(value, true) {
                style.inset.bottom = Length::Auto;
                set_anchor_inset(style, 2, value);
            }
        }
        "left" => {
            if let Some(len) = parse_length(value) {
                style.inset.left = len;
                if style.anchor.is_some() {
                    clear_anchor_inset(style, 3);
                }
            } else if is_valid_anchor_expr(value, true) {
                style.inset.left = Length::Auto;
                set_anchor_inset(style, 3, value);
            }
        }
        "overflow" | "overflow-x" | "overflow-y" => {
            let words = value
                .split_ascii_whitespace()
                .map(Overflow::parse)
                .collect::<Option<Vec<_>>>();
            match (property, words.as_deref()) {
                ("overflow", Some([both])) => (style.overflow_x, style.overflow_y) = (*both, *both),
                ("overflow", Some([x, y])) => (style.overflow_x, style.overflow_y) = (*x, *y),
                ("overflow-x", Some([x])) => style.overflow_x = *x,
                ("overflow-y", Some([y])) => style.overflow_y = *y,
                _ => {}
            }
            style.overflow = match style.overflow_axes() {
                axes if axes.contains(&Overflow::Auto) => Overflow::Auto,
                axes if axes.contains(&Overflow::Hidden) => Overflow::Hidden,
                axes if axes.contains(&Overflow::Clip) => Overflow::Clip,
                _ => Overflow::Visible,
            };
        }
        "visibility" => {
            style.visibility = match value.trim().to_ascii_lowercase().as_str() {
                "hidden" => Visibility::Hidden,
                "collapse" => Visibility::Collapse,
                _ => Visibility::Visible,
            };
        }
        "content-visibility" => {
            if let Some(cv) = ContentVisibility::parse(value) {
                style.content_visibility = cv;
            }
        }
        "contain-intrinsic-size" => {
            if let Some(pair) = parse_contain_intrinsic_size(value) {
                style.contain_intrinsic = ContainIntrinsicSize::intern(pair);
            }
        }
        "contain-intrinsic-width" => {
            if let Some(axis) = parse_contain_intrinsic_one(value) {
                let mut axes = style.contain_intrinsic_axes();
                axes[0] = axis;
                style.contain_intrinsic = ContainIntrinsicSize::intern(axes);
            }
        }
        "contain-intrinsic-height" => {
            if let Some(axis) = parse_contain_intrinsic_one(value) {
                let mut axes = style.contain_intrinsic_axes();
                axes[1] = axis;
                style.contain_intrinsic = ContainIntrinsicSize::intern(axes);
            }
        }
        "cursor" => style.cursor = Cursor::parse(value).unwrap_or(style.cursor),
        "app-region" | "-webkit-app-region" => match value.trim().to_ascii_lowercase().as_str() {
            "drag" => style.drag_region = true,
            "no-drag" => style.drag_region = false,
            _ => {}
        },
        "pointer-events" => style.pointer_events = !value.trim().eq_ignore_ascii_case("none"),
        "user-select" | "-webkit-user-select" => {
            style.selectable = !value.trim().eq_ignore_ascii_case("none");
        }
        "forced-color-adjust" => {
            style.keep_colors = !value.trim().eq_ignore_ascii_case("auto");
        }
        "list-style-type" => {
            style.list_style_type =
                ListStyleType::parse(value.trim()).unwrap_or(style.list_style_type);
        }
        "list-style-position" => style.list_inside = value.trim().eq_ignore_ascii_case("inside"),
        "border-collapse" => style.border_collapse = value.trim().eq_ignore_ascii_case("collapse"),
        "text-decoration"
        | "text-decoration-line"
        | "text-decoration-style"
        | "text-decoration-color"
        | "text-decoration-thickness" => {
            apply_decoration(&mut style.text_decoration, value, &parse_color)
        }
        "text-shadow" => {
            if let Some(list) = parse_text_shadows(value) {
                style.text_decoration.shadows = list;
            }
        }
        "-webkit-text-stroke" => apply_text_stroke(&mut style.text_decoration.stroke, value),
        "-webkit-text-stroke-width" => {
            if let Some(width) = parse_stroke_width(value) {
                style.text_decoration.stroke.width = width;
            }
        }
        "-webkit-text-stroke-color" => {
            if let Some(color) = parse_stroke_color(value) {
                style.text_decoration.stroke.color = color;
            }
        }
        "text-overflow" => {
            style.text_overflow_ellipsis = value.trim().eq_ignore_ascii_case("ellipsis");
        }
        "direction" => match value.trim().to_ascii_lowercase().as_str() {
            "rtl" => style.rtl = true,
            "ltr" => style.rtl = false,
            _ => {}
        },
        "unicode-bidi" => {
            if let Some(bidi) = UnicodeBidi::parse(value) {
                style.unicode_bidi = bidi;
            }
        }
        "writing-mode" => {
            if let Some(mode) = WritingMode::parse(value) {
                style.writing_mode = mode;
            }
        }
        "text-orientation" => {
            if let Some(orientation) = TextOrientation::parse(value) {
                style.text_orientation = orientation;
            }
        }
        "white-space" => {
            let (collapse, wrap, reset_style) = match value.trim().to_ascii_lowercase().as_str() {
                "normal" => (SpaceCollapse::Collapse, true, true),
                "nowrap" => (SpaceCollapse::Collapse, false, true),
                "pre" => (SpaceCollapse::Preserve, false, true),
                "pre-wrap" => (SpaceCollapse::Preserve, true, true),
                "pre-line" => (SpaceCollapse::PreserveBreaks, true, true),
                "break-spaces" => (SpaceCollapse::BreakSpaces, true, true),
                _ => (style.space_collapse, style.wrap, false),
            };
            style.space_collapse = collapse;
            style.wrap = wrap;
            if reset_style {
                style.text_wrap_style = TextWrapStyle::Auto;
            }
        }
        "white-space-collapse" => {
            style.space_collapse = match value.trim().to_ascii_lowercase().as_str() {
                "collapse" => SpaceCollapse::Collapse,
                "preserve" => SpaceCollapse::Preserve,
                "preserve-breaks" => SpaceCollapse::PreserveBreaks,
                "break-spaces" => SpaceCollapse::BreakSpaces,
                _ => style.space_collapse,
            };
        }
        "text-wrap-mode" => match value.trim().to_ascii_lowercase().as_str() {
            "nowrap" => style.wrap = false,
            "wrap" => style.wrap = true,
            _ => {}
        },
        "text-wrap-style" => {
            if let Some(wrap_style) = TextWrapStyle::parse(value) {
                style.text_wrap_style = wrap_style;
            }
        }
        "text-wrap" => {
            if let Some((wrap, wrap_style)) = parse_text_wrap_shorthand(value) {
                style.wrap = wrap;
                style.text_wrap_style = wrap_style;
            }
        }
        "hyphens" | "-webkit-hyphens" | "-moz-hyphens" => {
            if let Some(hyphens) = Hyphens::parse(value) {
                style.hyphens = hyphens;
            }
        }
        "word-break" => {
            use crate::linebreak::WordBreak;
            match value.trim().to_ascii_lowercase().as_str() {
                "normal" => style.word_break = WordBreak::Normal,
                "break-all" => style.word_break = WordBreak::BreakAll,
                "keep-all" => style.word_break = WordBreak::KeepAll,
                // the legacy value reads as a normal word-break with words broken anywhere
                "break-word" => {
                    style.word_break = WordBreak::Normal;
                    style.overflow_wrap = OverflowWrap::Anywhere;
                }
                _ => {}
            }
        }
        "overflow-wrap" | "word-wrap" => {
            style.overflow_wrap = match value.trim().to_ascii_lowercase().as_str() {
                "anywhere" => OverflowWrap::Anywhere,
                "break-word" => OverflowWrap::BreakWord,
                "normal" => OverflowWrap::Normal,
                _ => style.overflow_wrap,
            };
        }
        "appearance" | "-webkit-appearance" | "-moz-appearance" => {
            style.appearance_none = value.trim().eq_ignore_ascii_case("none");
        }
        "accent-color" => {
            style.accent_color = if value.trim().eq_ignore_ascii_case("auto") {
                None
            } else {
                parse_color(value).or(style.accent_color)
            };
        }
        "scrollbar-color" => {
            let words = split_words(value);
            match words.as_slice() {
                [auto] if auto.eq_ignore_ascii_case("auto") => style.scrollbar_color = None,
                [thumb, track] => {
                    if let (Some(thumb), Some(track)) = (parse_color(thumb), parse_color(track)) {
                        style.scrollbar_color = Some((thumb, track));
                    }
                }
                _ => {}
            }
        }
        "scrollbar-width" => {
            style.scrollbar_width = match value.trim().to_ascii_lowercase().as_str() {
                "auto" => ScrollbarWidth::Auto,
                "thin" => ScrollbarWidth::Thin,
                "none" => ScrollbarWidth::None,
                _ => style.scrollbar_width,
            };
        }
        "scrollbar-gutter" => {
            style.scrollbar_gutter = value
                .split_ascii_whitespace()
                .any(|word| word.eq_ignore_ascii_case("stable"));
        }
        "filter" => {
            if value.trim().eq_ignore_ascii_case("none") {
                style.filter = None;
                style.svg.set_filter_url(0);
            } else if let Some(id) = crate::svg::parse_url_ref(value) {
                style.filter = None;
                style.svg.set_filter_url(id);
            } else if let Some(parsed) = parse_filter_list(value) {
                style.filter = parsed;
                style.svg.set_filter_url(0);
            }
        }
        "backdrop-filter" => {
            style.backdrop_filter = parse_filter_list(value).unwrap_or(style.backdrop_filter);
        }
        "mix-blend-mode" => {
            if let Some(mode) = BlendMode::parse(value) {
                style.mix_blend_mode = mode;
            }
        }
        "isolation" => match value.trim().to_ascii_lowercase().as_str() {
            "isolate" => style.isolate = true,
            "auto" => style.isolate = false,
            _ => {}
        },
        "overlay" => match value.trim().to_ascii_lowercase().as_str() {
            "auto" => style.overlay = Overlay::Auto,
            "none" => style.overlay = Overlay::None,
            _ => {}
        },
        "container-type" => style.container_type = parse_container_type(value),
        "container-name" => style.container_name = parse_container_name(value),
        "container" => {
            let (names, container_type) = value.split_once('/').unwrap_or((value, "normal"));
            style.container_name = parse_container_name(names);
            style.container_type = parse_container_type(container_type);
        }
        "border-spacing" => {
            let lengths = split_words(value)
                .into_iter()
                .map(|word| parse_length(word).and_then(|length| length.resolve(0.0, 16.0)))
                .collect::<Option<Vec<_>>>();
            match lengths.as_deref() {
                Some([both]) => style.border_spacing = (both.max(0.0), both.max(0.0)),
                Some([horizontal, vertical]) => {
                    style.border_spacing = (horizontal.max(0.0), vertical.max(0.0));
                }
                _ => {}
            }
        }
        "caption-side" => style.caption_bottom = value.trim().eq_ignore_ascii_case("bottom"),
        "table-layout" => style.table_fixed = value.trim().eq_ignore_ascii_case("fixed"),
        "vertical-align" => {
            let value = value.trim().to_ascii_lowercase();
            if let Some(align) = match value.as_str() {
                "baseline" => Some(VerticalAlign::Baseline),
                "top" => Some(VerticalAlign::Top),
                "text-top" => Some(VerticalAlign::TextTop),
                "middle" => Some(VerticalAlign::Middle),
                "bottom" => Some(VerticalAlign::Bottom),
                "text-bottom" => Some(VerticalAlign::TextBottom),
                "sub" => Some(VerticalAlign::Sub),
                "super" => Some(VerticalAlign::Super),
                _ => parse_length(&value).map(VerticalAlign::Raise),
            } {
                style.vertical_align = align;
            }
        }
        "list-style" => {
            // images are not loaded, so the type stands in for them
            let mut list_type = None;
            let mut inside = false;
            for word in split_css_tokens(value) {
                if word.eq_ignore_ascii_case("inside") {
                    inside = true;
                } else if word.eq_ignore_ascii_case("outside") {
                    inside = false;
                } else if word.len() >= 4 && word[..4].eq_ignore_ascii_case("url(") {
                    continue;
                } else if let Some(parsed) = ListStyleType::parse(word) {
                    list_type = Some(parsed);
                }
            }
            style.list_style_type = list_type.unwrap_or(ListStyleType::Disc);
            style.list_inside = inside;
        }
        "column-count" => {
            if let Some(count) = parse_column_count(value) {
                mutate_multicol_style(style, |data| data.count = count);
            }
        }
        "column-width" => {
            if let Some(width) = parse_column_width(value) {
                mutate_multicol_style(style, |data| data.width = width);
            }
        }
        "columns" => {
            if let Some((width, count)) = parse_columns_shorthand(value) {
                mutate_multicol_style(style, |data| {
                    data.width = width;
                    data.count = count;
                });
            }
        }
        "column-rule" => {
            if let Some((width, rule_style, color)) = parse_column_rule_shorthand(value) {
                mutate_multicol_style(style, |data| {
                    data.rule_width = width;
                    data.rule_style = rule_style;
                    data.rule_color = color;
                });
            }
        }
        "column-rule-width" => {
            if let Some(width) = parse_line_width(value) {
                mutate_multicol_style(style, |data| data.rule_width = width);
            }
        }
        "column-rule-style" => {
            if let Some(rule_style) = BorderStyle::parse(value.trim()) {
                mutate_multicol_style(style, |data| data.rule_style = rule_style);
            }
        }
        "column-rule-color" => {
            if value.trim().eq_ignore_ascii_case("currentcolor") {
                mutate_multicol_style(style, |data| data.rule_color = None);
            } else if let Some(color) = parse_color(value) {
                mutate_multicol_style(style, |data| data.rule_color = Some(color));
            }
        }
        "column-span" => match value.trim().to_ascii_lowercase().as_str() {
            "none" => mutate_multicol_style(style, |data| data.span = ColumnSpan::None),
            "all" => mutate_multicol_style(style, |data| data.span = ColumnSpan::All),
            _ => {}
        },
        "column-fill" => match value.trim().to_ascii_lowercase().as_str() {
            "balance" => mutate_multicol_style(style, |data| data.fill = ColumnFill::Balance),
            "auto" => mutate_multicol_style(style, |data| data.fill = ColumnFill::Auto),
            _ => {}
        },
        "break-before" => {
            if let Some(edge) = BreakEdge::parse(value) {
                style.break_before = edge;
            }
        }
        "break-after" => {
            if let Some(edge) = BreakEdge::parse(value) {
                style.break_after = edge;
            }
        }
        "break-inside" => {
            if let Some(inside) = BreakInside::parse(value) {
                style.break_inside = inside;
            }
        }
        "page-break-before" => {
            if let Some(edge) = BreakEdge::parse_legacy_page_break(value) {
                style.break_before = edge;
            }
        }
        "page-break-after" => {
            if let Some(edge) = BreakEdge::parse_legacy_page_break(value) {
                style.break_after = edge;
            }
        }
        "page-break-inside" => {
            if let Some(inside) = BreakInside::parse_legacy_page_break(value) {
                style.break_inside = inside;
            }
        }
        "page" => {
            let trimmed = value.trim();
            if trimmed.eq_ignore_ascii_case("auto") {
                style.page_name = 0;
            } else if is_valid_custom_ident(trimmed) {
                style.page_name = intern_css_string(trimmed);
            }
        }
        "counter-reset" => {
            if let Some(ops) = parse_counter_ops(value, 0) {
                mutate_counter_ops(style, |data| data.reset = ops);
            }
        }
        "counter-set" => {
            if let Some(ops) = parse_counter_ops(value, 0) {
                mutate_counter_ops(style, |data| data.set = ops);
            }
        }
        "counter-increment" => {
            if let Some(ops) = parse_counter_ops(value, 1) {
                mutate_counter_ops(style, |data| data.increment = ops);
            }
        }
        "width" | "height" => {
            let axis = usize::from(property == "height");
            if let Some(length) = parse_length(value) {
                style.content_size[axis] = ContentSize::None;
                if axis == 0 {
                    style.width = length;
                } else {
                    style.height = length;
                }
                if style.anchor.is_some() {
                    clear_anchor_size(style, axis);
                }
            } else if is_valid_anchor_expr(value, false) {
                style.content_size[axis] = ContentSize::None;
                if axis == 0 {
                    style.width = Length::Auto;
                } else {
                    style.height = Length::Auto;
                }
                set_anchor_size(style, axis, value);
            } else {
                style.content_size[axis] = match ascii_lower(value).as_ref() {
                    "fit-content" => ContentSize::Fit,
                    "max-content" => ContentSize::Max,
                    "min-content" => ContentSize::Min,
                    _ => ContentSize::None,
                };
                if axis == 0 {
                    style.width = Length::Auto;
                } else {
                    style.height = Length::Auto;
                }
                if style.anchor.is_some() {
                    clear_anchor_size(style, axis);
                }
            }
        }
        // none and auto both read as no limit
        "min-width" => {
            if let Some(length) = parse_length(value) {
                style.min_width = length;
                if style.anchor.is_some() {
                    clear_anchor_size(style, 2);
                }
            } else if is_valid_anchor_expr(value, false) {
                style.min_width = Length::Auto;
                set_anchor_size(style, 2, value);
            } else {
                style.min_width = Length::Auto;
                if style.anchor.is_some() {
                    clear_anchor_size(style, 2);
                }
            }
        }
        "max-width" => {
            if let Some(length) = parse_length(value) {
                style.max_width = length;
                if style.anchor.is_some() {
                    clear_anchor_size(style, 3);
                }
            } else if is_valid_anchor_expr(value, false) {
                style.max_width = Length::Auto;
                set_anchor_size(style, 3, value);
            } else {
                style.max_width = Length::Auto;
                if style.anchor.is_some() {
                    clear_anchor_size(style, 3);
                }
            }
        }
        "min-height" => {
            if let Some(length) = parse_length(value) {
                style.min_height = length;
                if style.anchor.is_some() {
                    clear_anchor_size(style, 4);
                }
            } else if is_valid_anchor_expr(value, false) {
                style.min_height = Length::Auto;
                set_anchor_size(style, 4, value);
            } else {
                style.min_height = Length::Auto;
                if style.anchor.is_some() {
                    clear_anchor_size(style, 4);
                }
            }
        }
        "max-height" => {
            if let Some(length) = parse_length(value) {
                style.max_height = length;
                if style.anchor.is_some() {
                    clear_anchor_size(style, 5);
                }
            } else if is_valid_anchor_expr(value, false) {
                style.max_height = Length::Auto;
                set_anchor_size(style, 5, value);
            } else {
                style.max_height = Length::Auto;
                if style.anchor.is_some() {
                    clear_anchor_size(style, 5);
                }
            }
        }
        "box-sizing" => {
            style.box_sizing = if value.trim().eq_ignore_ascii_case("border-box") {
                BoxSizing::BorderBox
            } else {
                BoxSizing::ContentBox
            };
        }
        "margin" => style.margin = parse_edges(value),
        "margin-top" => style.margin.top = parse_length(value).unwrap_or(style.margin.top),
        "margin-right" => style.margin.right = parse_length(value).unwrap_or(style.margin.right),
        "margin-bottom" => style.margin.bottom = parse_length(value).unwrap_or(style.margin.bottom),
        "margin-left" => style.margin.left = parse_length(value).unwrap_or(style.margin.left),
        "padding" => style.padding = parse_edges(value),
        "padding-top" => style.padding.top = parse_length(value).unwrap_or(style.padding.top),
        "padding-right" => style.padding.right = parse_length(value).unwrap_or(style.padding.right),
        "padding-bottom" => {
            style.padding.bottom = parse_length(value).unwrap_or(style.padding.bottom)
        }
        "padding-left" => style.padding.left = parse_length(value).unwrap_or(style.padding.left),
        "background-color" => {
            if let Some(color) = parse_color(value) {
                style.background = color;
            }
        }
        "background" => {
            if let Some((layers, color)) = parse_layer_shorthand(value, false) {
                style.backgrounds = Some(intern_layers(None, property, value, layers));
                style.background = color;
                style.background_clip_text = false;
            }
        }
        "background-clip" | "-webkit-background-clip" => {
            match value
                .split(',')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "text" => style.background_clip_text = true,
                "border-box" | "padding-box" | "content-box" => style.background_clip_text = false,
                _ => {}
            }
        }
        "-webkit-text-fill-color" => {
            if value.trim().eq_ignore_ascii_case("currentcolor") {
                style.text_fill = None;
            } else if let Some(color) = parse_color(value) {
                style.text_fill = Some(color);
            }
        }
        "background-image" | "background-size" | "background-position" | "background-repeat" => {
            if property == "background-image"
                && style.backgrounds.is_none()
                && value.trim().eq_ignore_ascii_case("none")
            {
                return;
            }
            if let Some(list) = edit_layers(style.backgrounds, property, value) {
                style.backgrounds = Some(list);
            }
        }
        "mask" | "-webkit-mask" => {
            if value.trim().eq_ignore_ascii_case("none") {
                style.masks = None;
                style.svg.set_mask_url(0);
            } else if let Some(id) = crate::svg::parse_url_ref(value) {
                style.masks = None;
                style.svg.set_mask_url(id);
            } else if let Some((layers, _)) = parse_layer_shorthand(value, true) {
                style.masks = Some(intern_layers(None, property, value, layers));
                style.svg.set_mask_url(0);
            }
        }
        "mask-image"
        | "mask-size"
        | "mask-position"
        | "mask-repeat"
        | "-webkit-mask-image"
        | "-webkit-mask-size"
        | "-webkit-mask-position"
        | "-webkit-mask-repeat" => {
            if let Some(list) = edit_layers(style.masks, property, value) {
                style.masks = Some(list);
            }
        }
        "aspect-ratio" => {
            if let Some(ratio) = parse_aspect_ratio(value) {
                style.aspect_ratio = ratio;
            }
        }
        "object-position" => {
            let centre = Length::percent(50.0);
            style.object_position =
                parse_background_position(value).filter(|&position| position != (centre, centre));
        }
        "object-fit" => {
            style.object_fit = match value.trim().to_ascii_lowercase().as_str() {
                "contain" => ObjectFit::Contain,
                "cover" => ObjectFit::Cover,
                "none" => ObjectFit::None,
                "scale-down" => ObjectFit::ScaleDown,
                _ => ObjectFit::Fill,
            };
        }
        "clip-path" => {
            if value.trim().eq_ignore_ascii_case("none") {
                style.clip_path = None;
                style.svg.set_clip_path_url(0);
            } else if let Some(id) = crate::svg::parse_url_ref(value) {
                style.clip_path = None;
                style.svg.set_clip_path_url(id);
            } else if let Some(path) = crate::clip_path::ClipPath::parse(value) {
                style.clip_path = Some(path);
                style.svg.set_clip_path_url(0);
            }
        }
        "transform" => {
            if value.trim().eq_ignore_ascii_case("none") {
                style.translate = (Length::px(0.0), Length::px(0.0));
                style.transform = None;
            } else if let Some(translate) = parse_translate(value) {
                style.translate = translate;
                style.transform = None;
            } else if let Some(list) = crate::transform::parse_transform_list(value)
                .map(|ops| crate::transform::TransformList::intern(value.trim(), ops))
            {
                style.translate = (Length::px(0.0), Length::px(0.0));
                style.transform = Some(list);
            }
        }
        "translate" | "rotate" | "scale" => {
            let parsed = if value.trim().eq_ignore_ascii_case("none") {
                Some(None)
            } else {
                parse_individual_transform(property, value)
                    .map(|op| {
                        crate::transform::TransformList::intern(
                            &format!("{property}:{}", value.trim()),
                            vec![op],
                        )
                    })
                    .map(Some)
            };
            if let Some(list) = parsed {
                match property {
                    "translate" => style.translate_property = list,
                    "rotate" => style.rotate_property = list,
                    _ => style.scale_property = list,
                }
            }
        }
        "transform-origin" => {
            if let Some(origin) = parse_origin(value) {
                style.transform_origin = origin;
            }
        }
        "transform-style" => match value.trim().to_ascii_lowercase().as_str() {
            "preserve-3d" => style.transform_style_3d = true,
            "flat" => style.transform_style_3d = false,
            _ => {}
        },
        "perspective" => {
            let value = value.trim();
            if value.eq_ignore_ascii_case("none") {
                style.perspective = None;
            } else if let Some(distance) = parse_perspective_px(value) {
                style.perspective = Some(distance);
            }
        }
        "perspective-origin" => {
            if let Some(origin) = parse_origin(value) {
                style.perspective_origin = origin;
            }
        }
        "backface-visibility" => match value.trim().to_ascii_lowercase().as_str() {
            "hidden" => style.backface_hidden = true,
            "visible" => style.backface_hidden = false,
            _ => {}
        },
        "transition"
        | "transition-property"
        | "transition-duration"
        | "transition-timing-function"
        | "transition-delay" => {}
        "opacity" => {
            if let Some(opacity) = parse_number(value) {
                style.opacity = opacity.clamp(0.0, 1.0);
            }
        }
        "box-shadow" => {
            if value.trim().eq_ignore_ascii_case("none") {
                style.shadows = None;
            } else if let Some(shadows) = parse_box_shadows(value) {
                style.shadows = Some(shadows);
            }
        }
        "color" => style.color = parse_color(value).unwrap_or(style.color),
        "font-size" => {
            // the named sizes, with medium the 16px default, and a step down or up of 1.2
            style.font_size = match value.trim().to_ascii_lowercase().as_str() {
                "xx-small" => Length::px(9.0),
                "x-small" => Length::px(10.0),
                "small" => Length::px(13.0),
                "medium" => Length::px(16.0),
                "large" => Length::px(18.0),
                "x-large" => Length::px(24.0),
                "xx-large" => Length::px(32.0),
                "xxx-large" => Length::px(48.0),
                "smaller" => Length::em(1.0 / 1.2),
                "larger" => Length::em(1.2),
                _ => parse_length(value).unwrap_or(style.font_size),
            }
        }
        "line-height" => {
            if let Some((height, absolute)) = parse_line_height(value) {
                style.line_height = height;
                style.line_height_absolute = absolute;
            }
        }
        "font-weight" => {
            style.font_weight =
                FontWeight::parse(value, style.font_weight).unwrap_or(style.font_weight);
        }
        "font-style" => match value
            .trim()
            .split_ascii_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "italic" | "oblique" => style.italic = true,
            "normal" => style.italic = false,
            _ => {}
        },
        "font-variation-settings" => {
            if let Some(variations) = crate::font::parse_font_variations(value) {
                style.font_variations = variations;
            }
        }
        "font-optical-sizing" => match value.trim().to_ascii_lowercase().as_str() {
            "auto" => style.optical_sizing = true,
            "none" => style.optical_sizing = false,
            _ => {}
        },
        "font-variant" => {
            if let Some((ligatures, numeric)) = parse_font_variant_shorthand(value) {
                style.font_features.ligatures = ligatures;
                style.font_features.numeric = numeric;
            }
        }
        "font-variant-ligatures" => {
            if let Some(ligatures) = crate::font::parse_variant_ligatures(value) {
                style.font_features.ligatures = ligatures;
            }
        }
        "font-variant-numeric" => {
            if let Some(numeric) = crate::font::parse_variant_numeric(value) {
                style.font_features.numeric = numeric;
            }
        }
        "font-kerning" => match value.trim().to_ascii_lowercase().as_str() {
            "auto" | "normal" => style.font_features.no_kerning = false,
            "none" => style.font_features.no_kerning = true,
            _ => {}
        },
        "font-feature-settings" => {
            if let Some(settings) = crate::font::parse_feature_settings(value) {
                style.font_features.settings = settings;
            }
        }
        "font" => {
            apply_font_shorthand(style, value);
        }
        "flex-direction" => {
            if let Some(direction) = parse_flex_direction(value) {
                style.flex_direction = direction;
            }
        }
        "flex-wrap" => {
            if let Some(wrap) = parse_flex_wrap(value) {
                style.flex_wrap = wrap;
            }
        }
        "flex-flow" => {
            for word in value.split_ascii_whitespace() {
                if let Some(direction) = parse_flex_direction(word) {
                    style.flex_direction = direction;
                } else if let Some(wrap) = parse_flex_wrap(word) {
                    style.flex_wrap = wrap;
                }
            }
        }
        "justify-content" => {
            style.justify_content = match last_keyword(value).as_str() {
                "center" => JustifyContent::Center,
                "flex-end" | "end" | "right" => JustifyContent::FlexEnd,
                "space-between" => JustifyContent::SpaceBetween,
                "space-around" => JustifyContent::SpaceAround,
                "space-evenly" => JustifyContent::SpaceEvenly,
                _ => JustifyContent::FlexStart,
            };
        }
        "align-items" => style.align_items = parse_align(value).unwrap_or(AlignItems::Stretch),
        "align-self" => {
            if value.trim().eq_ignore_ascii_case("anchor-center") {
                style.align_self = None;
                mutate_anchor_style(style, |data| data.align_self_anchor_center = true);
            } else {
                style.align_self = parse_align(value);
                if style
                    .anchor
                    .is_some_and(|h| h.data().align_self_anchor_center)
                {
                    mutate_anchor_style(style, |data| data.align_self_anchor_center = false);
                }
            }
        }
        "align-content" => {
            style.align_content = match last_keyword(value).as_str() {
                "flex-start" | "start" => AlignContent::FlexStart,
                "flex-end" | "end" => AlignContent::FlexEnd,
                "center" => AlignContent::Center,
                "space-between" => AlignContent::SpaceBetween,
                "space-around" => AlignContent::SpaceAround,
                "space-evenly" => AlignContent::SpaceEvenly,
                _ => AlignContent::Stretch,
            };
        }
        "gap" | "grid-gap" => {
            let mut parts = split_words(value).into_iter().filter_map(parse_gap_length);
            if let Some(row) = parts.next() {
                style.row_gap = row;
                style.gap = parts.next().unwrap_or(row);
            }
        }
        "row-gap" | "grid-row-gap" => {
            style.row_gap = parse_gap_length(value).unwrap_or(style.row_gap)
        }
        "column-gap" | "grid-column-gap" => {
            style.gap = parse_gap_length(value).unwrap_or(style.gap)
        }
        "flex-shrink" => {
            style.flex_shrink = parse_number(value).unwrap_or(style.flex_shrink).max(0.0);
        }
        "flex-basis" => {
            style.flex_basis = if value.trim().eq_ignore_ascii_case("content") {
                Length::Auto
            } else {
                parse_length(value).unwrap_or(style.flex_basis)
            };
        }
        "order" => {
            if let Ok(order) = value.trim().parse::<i32>() {
                style.order = order;
            }
        }
        "grid-template-columns" => {
            style.grid_template_columns =
                Tracks::parse(value).unwrap_or(style.grid_template_columns);
        }
        "grid-template-rows" => {
            style.grid_template_rows = Tracks::parse(value).unwrap_or(style.grid_template_rows);
        }
        "grid-template-areas" => {
            style.grid_template_areas = Areas::parse(value).unwrap_or(style.grid_template_areas);
        }
        "grid-template" | "grid" => apply_grid_template(style, value),
        "grid-auto-columns" => {
            style.grid_auto_columns = Tracks::parse_auto(value).unwrap_or(style.grid_auto_columns);
        }
        "grid-auto-rows" => {
            style.grid_auto_rows = Tracks::parse_auto(value).unwrap_or(style.grid_auto_rows);
        }
        "grid-auto-flow" => {
            let value = value.to_ascii_lowercase();
            style.grid_auto_flow_column = value.contains("column");
            style.grid_auto_flow_dense = value.contains("dense");
        }
        "grid-column" => style.grid_column = parse_placement(value).unwrap_or(style.grid_column),
        "grid-row" => style.grid_row = parse_placement(value).unwrap_or(style.grid_row),
        "grid-column-start" => {
            style.grid_column.start = parse_line(value).unwrap_or(style.grid_column.start);
        }
        "grid-column-end" => {
            style.grid_column.end = parse_line(value).unwrap_or(style.grid_column.end);
        }
        "grid-row-start" => {
            style.grid_row.start = parse_line(value).unwrap_or(style.grid_row.start)
        }
        "grid-row-end" => style.grid_row.end = parse_line(value).unwrap_or(style.grid_row.end),
        "grid-area" => {
            let parts = value.split('/').collect::<Vec<_>>();
            let lines = parts
                .iter()
                .map(|part| parse_line(part))
                .collect::<Option<Vec<_>>>();
            if let Some(lines) = lines.filter(|lines| (1..=4).contains(&lines.len())) {
                // omitted lines copy a named start, or are auto
                let copy = |line: GridLine| match line {
                    GridLine::Named(..) => line,
                    _ => GridLine::Auto,
                };
                let row_start = lines[0];
                let column_start = lines.get(1).copied().unwrap_or(copy(row_start));
                let row_end = lines.get(2).copied().unwrap_or(copy(row_start));
                let column_end = lines.get(3).copied().unwrap_or(copy(column_start));
                style.grid_row = GridPlacement {
                    start: row_start,
                    end: row_end,
                };
                style.grid_column = GridPlacement {
                    start: column_start,
                    end: column_end,
                };
            }
        }
        "justify-items" => {
            style.justify_items = parse_align(value).unwrap_or(AlignItems::Stretch);
        }
        "justify-self" => {
            if value.trim().eq_ignore_ascii_case("anchor-center") {
                style.justify_self = None;
                mutate_anchor_style(style, |data| data.justify_self_anchor_center = true);
            } else {
                style.justify_self = parse_align(value);
                if style
                    .anchor
                    .is_some_and(|h| h.data().justify_self_anchor_center)
                {
                    mutate_anchor_style(style, |data| data.justify_self_anchor_center = false);
                }
            }
        }
        "place-items" => {
            let mut parts = value.split_ascii_whitespace().map(parse_align);
            if let Some(align) = parts.next() {
                let align = align.unwrap_or(AlignItems::Stretch);
                style.align_items = align;
                style.justify_items = parts.next().flatten().unwrap_or(align);
            }
        }
        "place-self" => {
            let mut words = value.split_ascii_whitespace();
            if let Some(first) = words.next() {
                let second = words.next().unwrap_or(first);
                let align_ac = first.eq_ignore_ascii_case("anchor-center");
                let justify_ac = second.eq_ignore_ascii_case("anchor-center");
                style.align_self = if align_ac { None } else { parse_align(first) };
                style.justify_self = if justify_ac {
                    None
                } else {
                    parse_align(second)
                };
                if align_ac || justify_ac || style.anchor.is_some() {
                    mutate_anchor_style(style, |data| {
                        data.align_self_anchor_center = align_ac;
                        data.justify_self_anchor_center = justify_ac;
                    });
                }
            }
        }
        "flex-grow" => style.flex_grow = parse_number(value).unwrap_or(style.flex_grow).max(0.0),
        "flex" => {
            if let Some((grow, shrink, basis)) = parse_flex_shorthand(value) {
                style.flex_grow = grow;
                style.flex_shrink = shrink;
                style.flex_basis = basis;
            }
        }
        "text-align" => {
            style.text_align = match ascii_lower(value).as_ref() {
                "center" | "-webkit-center" => TextAlign::Center,
                "right" | "-webkit-right" => TextAlign::Right,
                "left" | "-webkit-left" => TextAlign::Left,
                "start" | "justify" => TextAlign::Start,
                "end" => TextAlign::End,
                _ => style.text_align,
            };
        }
        "font-family" => {
            style.font_family = crate::font::intern_font_stack(value);
        }
        "text-transform" => {
            style.text_transform = match ascii_lower(value).as_ref() {
                "uppercase" => TextTransform::Uppercase,
                "lowercase" => TextTransform::Lowercase,
                "capitalize" => TextTransform::Capitalize,
                _ => TextTransform::None,
            };
        }
        "letter-spacing" => {
            if value.trim().eq_ignore_ascii_case("normal") {
                style.letter_spacing = Length::px(0.0);
            } else if let Some(length) = parse_length(value) {
                style.letter_spacing = length;
            }
        }
        property if crate::svg::PROPERTIES.contains(&property) => {
            let current = CURRENT_COLOR.with(std::cell::Cell::get);
            crate::svg::apply_property(&mut style.svg, property, value, current);
        }
        _ => {
            if crate::border::apply(style, property, value, &parse_color) {
                return;
            }
            apply_logical_declaration(style, property, value);
        }
    }
}

#[inline(never)]
fn apply_logical_declaration(style: &mut Style, property: &str, value: &str) {
    if let Some(corner) = logical_corner_index(property, style.writing_mode, style.rtl) {
        crate::border::apply_logical_corner(style, corner, value, style.writing_mode.is_vertical());
        return;
    }
    if let Some(physical) = map_logical_single(property, style.writing_mode, style.rtl) {
        apply_declaration(style, physical, value);
        return;
    }
    if let Some([first, second]) = map_logical_pair(property, style.writing_mode, style.rtl) {
        if matches!(property, "border-inline" | "border-block") {
            apply_declaration(style, first, value);
            apply_declaration(style, second, value);
        } else {
            let words = split_words(value);
            match words.as_slice() {
                [both] => {
                    apply_declaration(style, first, both);
                    apply_declaration(style, second, both);
                }
                [start, end] => {
                    apply_declaration(style, first, start);
                    apply_declaration(style, second, end);
                }
                _ => {}
            }
        }
    }
}

fn parse_edges(value: &str) -> Edges {
    let mut values = [Length::Auto; 4];
    let mut count = 0;
    for word in split_words(value) {
        if let Some(length) = parse_length(word) {
            values[count] = length;
            count += 1;
            if count == 4 {
                break;
            }
        }
    }
    match count {
        0 => Edges::zero(),
        1 => Edges::all(values[0]),
        2 => Edges {
            top: values[0],
            right: values[1],
            bottom: values[0],
            left: values[1],
        },
        3 => Edges {
            top: values[0],
            right: values[1],
            bottom: values[2],
            left: values[1],
        },
        _ => Edges {
            top: values[0],
            right: values[1],
            bottom: values[2],
            left: values[3],
        },
    }
}

pub(crate) fn parse_length(value: &str) -> Option<Length> {
    let value = ascii_lower(value);
    let value = value.as_ref();
    if value == "auto" {
        return Some(Length::Auto);
    }
    if let Some(expression) = value
        .strip_prefix("calc(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        return parse_length_sum(expression).map(Length::from_terms);
    }
    if let Some(arguments) = value
        .strip_prefix("clamp(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let terms = parse_length_arguments(arguments, 3)?;
        return Some(Length::Clamp(TermsList::new(terms)));
    }
    if let Some(arguments) = value
        .strip_prefix("min(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let terms = parse_length_arguments(arguments, 2)?;
        return Some(Length::Smallest(TermsList::new(terms)));
    }
    if let Some(arguments) = value
        .strip_prefix("max(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let terms = parse_length_arguments(arguments, 2)?;
        return Some(Length::Largest(TermsList::new(terms)));
    }
    parse_length_unit(value).map(Length::from_terms)
}

fn parse_length_arguments(arguments: &str, expected: usize) -> Option<Vec<LengthTerms>> {
    let terms: Vec<LengthTerms> = arguments
        .split(',')
        .map(|argument| {
            let argument = argument.trim();
            match argument
                .strip_prefix("calc(")
                .and_then(|rest| rest.strip_suffix(')'))
            {
                Some(expression) => parse_length_sum(expression),
                // a math function's arguments are sums already, which minifiers leave bare
                None => parse_length_sum(argument),
            }
        })
        .collect::<Option<Vec<_>>>()?;
    (terms.len() == expected).then_some(terms)
}

fn parse_length_unit(value: &str) -> Option<LengthTerms> {
    let value = value.trim();
    let mut terms = LengthTerms::default();
    let (number, unit) = split_length_unit(value)?;
    match unit {
        "px" | "" => terms.px = number,
        "in" => terms.px = number * 96.0,
        "cm" => terms.px = number * (96.0 / 2.54),
        "mm" => terms.px = number * (96.0 / 25.4),
        "q" => terms.px = number * (96.0 / 101.6),
        "pt" => terms.px = number * (96.0 / 72.0),
        "pc" => terms.px = number * 16.0,
        "em" => terms.em = number,
        "rem" => terms.rem = number,
        "%" => terms.percent = number,
        "vw" => terms.viewport_width = number,
        "vh" => terms.viewport_height = number,
        "vmin" | "vmax" => {
            let environment = layout_environment();
            let smaller_is_width = environment.viewport.width <= environment.viewport.height;
            if (unit == "vmin") == smaller_is_width {
                terms.viewport_width = number;
            } else {
                terms.viewport_height = number;
            }
        }
        "ch" => terms.zero_width = number,
        _ => return None,
    }
    terms.is_finite().then_some(terms)
}

fn split_length_unit(value: &str) -> Option<(f32, &str)> {
    if value == "0" {
        return Some((0.0, "px"));
    }
    let split = value
        .find(|character: char| !matches!(character, '0'..='9' | '.' | '-' | '+'))
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let number = number.trim();
    if number.is_empty() {
        return None;
    }
    number.parse::<f32>().ok().map(|number| (number, unit))
}

fn parse_function_argument(source: &str, cursor: &mut usize) -> Result<String, String> {
    if *cursor >= source.len() || source.as_bytes()[*cursor] != b'(' {
        return Err(format!("functional pseudo-class has no argument: {source}"));
    }
    let open = *cursor;
    let mut depth = 0usize;
    let mut quote = None;
    let mut index = open;
    while index < source.len() {
        let byte = source.as_bytes()[index];
        if let Some(expected) = quote {
            if byte == expected {
                quote = None;
            } else if byte == b'\\' {
                index += 1;
            }
        } else if byte == b'\'' || byte == b'"' {
            quote = Some(byte);
        } else if byte == b'(' {
            depth += 1;
        } else if byte == b')' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                *cursor = index + 1;
                return Ok(source[open + 1..index].to_string());
            }
        }
        index += 1;
    }
    Err(format!("unterminated functional pseudo-class: {source}"))
}

pub(crate) fn split_selector_list(source: &str) -> Result<Vec<&str>, String> {
    let mut selectors = Vec::new();
    let mut start = 0;
    let mut bracket_depth = 0usize;
    let mut parenthesis_depth = 0usize;
    let mut quote = None;
    let bytes = source.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(expected) = quote {
            if byte == expected {
                quote = None;
            } else if byte == b'\\' {
                index += 1;
            }
        } else if byte == b'\'' || byte == b'"' {
            quote = Some(byte);
        } else {
            match byte {
                b'[' => bracket_depth += 1,
                b']' => bracket_depth = bracket_depth.saturating_sub(1),
                b'(' => parenthesis_depth += 1,
                b')' => parenthesis_depth = parenthesis_depth.saturating_sub(1),
                b',' if bracket_depth == 0 && parenthesis_depth == 0 => {
                    let selector = source[start..index].trim();
                    if selector.is_empty() {
                        return Err(format!("selector list has an empty entry: {source}"));
                    }
                    selectors.push(selector);
                    start = index + 1;
                }
                _ => {}
            }
        }
        index += 1;
    }
    if quote.is_some() || bracket_depth != 0 || parenthesis_depth != 0 {
        return Err(format!("unterminated selector list: {source}"));
    }
    let selector = source[start..].trim();
    if selector.is_empty() {
        return Err(format!("selector list has an empty entry: {source}"));
    }
    selectors.push(selector);
    Ok(selectors)
}

// a calc() expression with +, -, * and / and nested parentheses, kept as a sum of unit
// terms; a product or quotient needs a plain number on one side, as CSS requires
fn parse_length_sum(expression: &str) -> Option<LengthTerms> {
    let tokens = calc_tokens(expression)?;
    let mut cursor = 0;
    let value = calc_sum(&tokens, &mut cursor)?;
    if cursor != tokens.len() {
        return None;
    }
    let terms = match value {
        CalcValue::Number(number) => LengthTerms {
            px: number,
            ..LengthTerms::default()
        },
        CalcValue::Length(terms) => terms,
    };
    terms.is_finite().then_some(terms)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum CalcToken {
    Value(CalcValue),
    Operator(u8),
    Open,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum CalcValue {
    Number(f32),
    Length(LengthTerms),
}

fn calc_tokens(expression: &str) -> Option<Vec<CalcToken>> {
    let bytes = expression.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_whitespace() {
            index += 1;
            continue;
        }
        let operand_expected = matches!(
            tokens.last(),
            None | Some(CalcToken::Operator(_) | CalcToken::Open)
        );
        let starts_number = byte.is_ascii_digit()
            || byte == b'.'
            || (matches!(byte, b'+' | b'-')
                && operand_expected
                && bytes
                    .get(index + 1)
                    .is_some_and(|next| next.is_ascii_digit() || *next == b'.'));
        if starts_number {
            let start = index;
            index += 1;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || matches!(bytes[index], b'.' | b'%'))
            {
                index += 1;
            }
            let token = &expression[start..index];
            let value = match token.parse::<f32>() {
                Ok(number) => CalcValue::Number(number),
                Err(_) => CalcValue::Length(parse_length_unit(token)?),
            };
            tokens.push(CalcToken::Value(value));
            continue;
        }
        match byte {
            b'+' | b'-' | b'*' | b'/' => tokens.push(CalcToken::Operator(byte)),
            b'(' => tokens.push(CalcToken::Open),
            b')' => tokens.push(CalcToken::Close),
            _ => {
                // a nested calc() reads as plain parentheses; other functions are not linear
                let rest = &expression[index..];
                if rest.len() >= 5 && rest[..5].eq_ignore_ascii_case("calc(") {
                    tokens.push(CalcToken::Open);
                    index += 5;
                    continue;
                }
                return None;
            }
        }
        index += 1;
    }
    Some(tokens)
}

fn calc_sum(tokens: &[CalcToken], cursor: &mut usize) -> Option<CalcValue> {
    let mut total = calc_product(tokens, cursor)?;
    while let Some(CalcToken::Operator(operator @ (b'+' | b'-'))) = tokens.get(*cursor) {
        *cursor += 1;
        let right = calc_product(tokens, cursor)?;
        let sign = if *operator == b'-' { -1.0 } else { 1.0 };
        total = match (total, right) {
            (CalcValue::Number(left), CalcValue::Number(right)) => {
                CalcValue::Number(left + sign * right)
            }
            (left, right) => {
                let (left, right) = (calc_terms(left), calc_terms(right).scaled(sign));
                CalcValue::Length(left.plus(right))
            }
        };
    }
    Some(total)
}

fn calc_product(tokens: &[CalcToken], cursor: &mut usize) -> Option<CalcValue> {
    let mut total = calc_factor(tokens, cursor)?;
    while let Some(CalcToken::Operator(operator @ (b'*' | b'/'))) = tokens.get(*cursor) {
        *cursor += 1;
        let right = calc_factor(tokens, cursor)?;
        total = match (*operator, total, right) {
            (b'*', CalcValue::Number(left), CalcValue::Number(right)) => {
                CalcValue::Number(left * right)
            }
            (b'*', CalcValue::Number(number), CalcValue::Length(terms))
            | (b'*', CalcValue::Length(terms), CalcValue::Number(number)) => {
                CalcValue::Length(terms.scaled(number))
            }
            (b'/', left, CalcValue::Number(divisor)) if divisor != 0.0 => match left {
                CalcValue::Number(number) => CalcValue::Number(number / divisor),
                CalcValue::Length(terms) => CalcValue::Length(terms.scaled(1.0 / divisor)),
            },
            _ => return None,
        };
    }
    Some(total)
}

fn calc_factor(tokens: &[CalcToken], cursor: &mut usize) -> Option<CalcValue> {
    match *tokens.get(*cursor)? {
        CalcToken::Value(value) => {
            *cursor += 1;
            Some(value)
        }
        CalcToken::Open => {
            *cursor += 1;
            let value = calc_sum(tokens, cursor)?;
            (tokens.get(*cursor) == Some(&CalcToken::Close)).then(|| {
                *cursor += 1;
                value
            })
        }
        _ => None,
    }
}

fn calc_terms(value: CalcValue) -> LengthTerms {
    match value {
        CalcValue::Number(number) => LengthTerms {
            px: number,
            ..LengthTerms::default()
        },
        CalcValue::Length(terms) => terms,
    }
}

// linear and radial gradients and their repeating forms
fn parse_gradient(value: &str) -> Option<Gradient> {
    let value = value.trim();
    let open = value.find('(')?;
    let name = value[..open].trim().to_ascii_lowercase();
    let arguments = value[open + 1..].strip_suffix(')')?;
    let (repeating, name) = match name.strip_prefix("repeating-") {
        Some(name) => (true, name),
        None => (false, name.as_str()),
    };
    let parts = split_top_level(arguments);
    let first = parts.first()?.trim();
    let (kind, stops) = match name {
        "linear-gradient" => match parse_linear_direction(first) {
            Some(kind) => (kind, &parts[1..]),
            None => (GradientKind::Linear(180.0), &parts[..]),
        },
        "radial-gradient" => match parse_radial_shape(first) {
            Some(kind) => (kind, &parts[1..]),
            None => (
                GradientKind::Radial(Box::new(Radial {
                    circle: false,
                    size: RadialSize::FarthestCorner,
                    center: (Length::percent(50.0), Length::percent(50.0)),
                })),
                &parts[..],
            ),
        },
        _ => return None,
    };
    let mut parsed = Vec::new();
    for part in stops {
        let words = split_words(part.trim());
        let (color, positions) = words.split_first()?;
        let Some(color) = parse_color(color) else {
            // a lone position is a transition hint, which blends as a plain midpoint here
            if words.len() == 1 && parse_length(words[0]).is_some() {
                continue;
            }
            return None;
        };
        if positions.len() > 2 {
            return None;
        }
        if positions.is_empty() {
            parsed.push(GradientStop {
                color,
                position: None,
            });
        }
        for position in positions {
            parsed.push(GradientStop {
                color,
                position: Some(parse_length(position)?),
            });
        }
    }
    (parsed.len() >= 2).then_some(Gradient {
        kind,
        repeating,
        stops: parsed,
    })
}

fn parse_linear_direction(value: &str) -> Option<GradientKind> {
    let value = value.to_ascii_lowercase();
    let Some(side) = value.strip_prefix("to ") else {
        return crate::transform::parse_angle(&value)
            .map(|angle| GradientKind::Linear(angle.to_degrees()));
    };
    let (mut x, mut y) = (0.0_f32, 0.0_f32);
    for word in side.split_whitespace() {
        match word {
            "left" if x == 0.0 => x = -1.0,
            "right" if x == 0.0 => x = 1.0,
            "top" if y == 0.0 => y = -1.0,
            "bottom" if y == 0.0 => y = 1.0,
            _ => return None,
        }
    }
    Some(match (x, y) {
        (0.0, 0.0) => return None,
        (0.0, y) => GradientKind::Linear(if y < 0.0 { 0.0 } else { 180.0 }),
        (x, 0.0) => GradientKind::Linear(if x > 0.0 { 90.0 } else { 270.0 }),
        (x, y) => GradientKind::Corner(x, y),
    })
}

// the shape, size and center ahead of a radial gradient's stops
fn parse_radial_shape(value: &str) -> Option<GradientKind> {
    let words = split_words(value);
    let at = words
        .iter()
        .position(|word| word.eq_ignore_ascii_case("at"));
    let (shape, center) = match at {
        Some(index) => (
            &words[..index],
            parse_background_position(&words[index + 1..].join(" "))?,
        ),
        None => (&words[..], (Length::percent(50.0), Length::percent(50.0))),
    };
    if shape.is_empty() && at.is_none() {
        return None;
    }
    let mut circle = None;
    let mut keyword = None;
    let mut lengths = Vec::new();
    for word in shape {
        match word.to_ascii_lowercase().as_str() {
            "circle" if circle.is_none() => circle = Some(true),
            "ellipse" if circle.is_none() => circle = Some(false),
            "closest-side" if keyword.is_none() => keyword = Some(RadialSize::ClosestSide),
            "closest-corner" if keyword.is_none() => keyword = Some(RadialSize::ClosestCorner),
            "farthest-side" if keyword.is_none() => keyword = Some(RadialSize::FarthestSide),
            "farthest-corner" if keyword.is_none() => keyword = Some(RadialSize::FarthestCorner),
            other => lengths.push(parse_length(other)?),
        }
    }
    let circle = circle.unwrap_or(lengths.len() == 1);
    let size = match (keyword, lengths.as_slice(), circle) {
        (Some(size), [], _) => size,
        (None, [], _) => RadialSize::FarthestCorner,
        (None, [radius], true) => RadialSize::Explicit(*radius, *radius),
        (None, [horizontal, vertical], false) => RadialSize::Explicit(*horizontal, *vertical),
        _ => return None,
    };
    Some(GradientKind::Radial(Box::new(Radial {
        circle,
        size,
        center,
    })))
}

fn parse_layer_image(value: &str) -> Option<Option<LayerImage>> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("none") {
        return Some(None);
    }
    if let Some(url) = parse_url(value) {
        return crate::image::intern_image_source(url).map(|source| Some(LayerImage::Url(source)));
    }
    parse_gradient(value).map(|gradient| Some(LayerImage::Gradient(gradient)))
}

// a longhand edits one list of the layers already declared
fn edit_layers(list: Option<LayerList>, property: &str, value: &str) -> Option<LayerList> {
    let mut layers = list
        .and_then(|list| LAYER_LISTS.with(|lists| lists.borrow().get(list.0)))
        .map(|layers| (*layers).clone())
        .unwrap_or_default();
    let parts = split_top_level(value);
    let parts = parts.iter().map(|part| part.trim());
    match property.rsplit('-').next()? {
        "image" => layers.images = parts.map(parse_layer_image).collect::<Option<_>>()?,
        "size" => layers.sizes = parts.map(parse_background_size).collect::<Option<_>>()?,
        "position" => {
            layers.positions = parts
                .map(parse_background_position)
                .collect::<Option<_>>()?
        }
        "repeat" => layers.repeats = parts.map(parse_background_repeat).collect::<Option<_>>()?,
        _ => return None,
    }
    Some(intern_layers(list, property, value, layers))
}

// keyed by the list edited and the current color, which a gradient stop may take
fn intern_layers(
    list: Option<LayerList>,
    property: &str,
    value: &str,
    layers: Layers,
) -> LayerList {
    let current = CURRENT_COLOR.with(std::cell::Cell::get);
    let key = format!(
        "{:?}|{property}|{}|{:02x}{:02x}{:02x}{:02x}",
        list.map(|list| list.0),
        value.trim(),
        current.red,
        current.green,
        current.blue,
        current.alpha
    );
    LayerList(LAYER_LISTS.with(|lists| lists.borrow_mut().insert(&key, Rc::new(layers))))
}

// keyed by the current color too, which a shadow without its own color takes
fn parse_box_shadows(value: &str) -> Option<ShadowList> {
    let current = CURRENT_COLOR.with(std::cell::Cell::get);
    let key = format!(
        "{}|{:02x}{:02x}{:02x}{:02x}",
        value.trim(),
        current.red,
        current.green,
        current.blue,
        current.alpha
    );
    if let Some(id) = SHADOW_LISTS.with(|lists| lists.borrow().find(&key)) {
        return Some(ShadowList(id));
    }
    let shadows = split_top_level(value)
        .into_iter()
        .map(|shadow| parse_box_shadow(shadow, current))
        .collect::<Option<Rc<[BoxShadow]>>>()?;
    Some(ShadowList(
        SHADOW_LISTS.with(|lists| lists.borrow_mut().insert(&key, shadows)),
    ))
}

// two to four lengths, an optional color and an optional inset keyword, in any order
fn parse_box_shadow(value: &str, current: Color) -> Option<BoxShadow> {
    let mut lengths = Vec::new();
    let mut color = None;
    let mut inset = false;
    for token in split_words(value) {
        if let Some(length) = parse_length(token) {
            lengths.push(length);
        } else if token.eq_ignore_ascii_case("inset") && !inset {
            inset = true;
        } else if color.is_none() {
            color = Some(parse_color(token)?);
        } else {
            return None;
        }
    }
    if lengths.len() < 2 || lengths.len() > 4 {
        return None;
    }
    Some(BoxShadow {
        offset_x: lengths[0],
        offset_y: lengths[1],
        blur: lengths.get(2).copied().unwrap_or(Length::px(0.0)),
        spread: lengths.get(3).copied().unwrap_or(Length::px(0.0)),
        color: color.unwrap_or(current),
        inset,
    })
}

// splits on commas that are not inside a function call
pub(crate) fn split_top_level(source: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0;
    for (index, byte) in source.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(&source[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&source[start..]);
    parts
}

// normal stays auto, for each element's own font to size; a plain number stays a factor of
// the font size; a length is computed once
fn parse_line_height(value: &str) -> Option<(Length, bool)> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("normal") {
        return Some((Length::Auto, false));
    }
    if let Ok(multiplier) = value.parse::<f32>() {
        return Some((Length::em(multiplier), false));
    }
    parse_length(value).map(|length| (length, true))
}

fn parse_number(value: &str) -> Option<f32> {
    value.trim().parse().ok()
}

fn initial_animatable_value(property: &str) -> Option<&'static str> {
    Some(match property {
        "margin-top"
        | "margin-right"
        | "margin-bottom"
        | "margin-left"
        | "padding-top"
        | "padding-right"
        | "padding-bottom"
        | "padding-left"
        | "border-top-left-radius"
        | "border-top-right-radius"
        | "border-bottom-right-radius"
        | "border-bottom-left-radius"
        | "outline-offset"
        | "row-gap"
        | "column-gap" => "0px",
        "border-top-width"
        | "border-right-width"
        | "border-bottom-width"
        | "border-left-width"
        | "outline-width" => "3px",
        "opacity" | "flex-shrink" => "1",
        "flex-grow" => "0",
        "box-shadow" | "text-shadow" | "clip-path" | "transform" | "translate" | "rotate"
        | "scale" | "overlay" | "float" | "clear" => "none",
        "background-color" => "transparent",
        "visibility" | "content-visibility" | "overflow" => "visible",
        "position" => "static",
        "flex-direction" => "row",
        "justify-content" => "flex-start",
        "align-items" => "stretch",
        "align-self" | "pointer-events" | "user-select" | "cursor" | "isolation" => "auto",
        "text-align" => "start",
        "box-sizing" => "content-box",
        "white-space" | "mix-blend-mode" => "normal",
        "object-fit" => "fill",
        _ => return None,
    })
}

fn covering_shorthands(property: &str) -> &'static [&'static str] {
    match property {
        "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => &["margin"],
        "padding-top" | "padding-right" | "padding-bottom" | "padding-left" => &["padding"],
        "top" | "right" | "bottom" | "left" => &["inset"],
        "border-top-left-radius"
        | "border-top-right-radius"
        | "border-bottom-right-radius"
        | "border-bottom-left-radius" => &["border-radius"],
        "border-top-width" => &["border-width", "border-top", "border"],
        "border-right-width" => &["border-width", "border-right", "border"],
        "border-bottom-width" => &["border-width", "border-bottom", "border"],
        "border-left-width" => &["border-width", "border-left", "border"],
        "border-top-color" => &["border-color", "border-top", "border"],
        "border-right-color" => &["border-color", "border-right", "border"],
        "border-bottom-color" => &["border-color", "border-bottom", "border"],
        "border-left-color" => &["border-color", "border-left", "border"],
        "outline-width" | "outline-color" => &["outline"],
        "row-gap" => &["grid-row-gap", "gap", "grid-gap"],
        "column-gap" => &["grid-column-gap", "gap", "grid-gap"],
        "flex-grow" | "flex-shrink" | "flex-basis" => &["flex"],
        "background-color" | "background-image" | "background-position" | "background-size" => {
            &["background"]
        }
        _ => &[],
    }
}

fn normalize_border_width_token(value: &str) -> Cow<'_, str> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("thin") {
        Cow::Borrowed("1px")
    } else if trimmed.eq_ignore_ascii_case("medium") {
        Cow::Borrowed("3px")
    } else if trimmed.eq_ignore_ascii_case("thick") {
        Cow::Borrowed("5px")
    } else {
        Cow::Borrowed(trimmed)
    }
}

fn is_border_style_word(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "none"
            | "hidden"
            | "solid"
            | "dashed"
            | "dotted"
            | "double"
            | "groove"
            | "ridge"
            | "inset"
            | "outset"
            | "auto"
    )
}

fn is_border_width_word(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "thin" | "medium" | "thick"
    ) || parse_length(word)
        .filter(|length| !length.has_percent())
        .and_then(|length| length.resolve(0.0, 16.0))
        .is_some_and(|width| width >= 0.0)
}

fn extract_border_side_parts(value: &str) -> Option<(String, String)> {
    let mut width: Option<String> = None;
    let mut color: Option<String> = None;
    let mut visible_style = false;
    let mut seen_any = false;
    for word in split_words(value) {
        seen_any = true;
        if is_border_style_word(word) {
            visible_style =
                !word.eq_ignore_ascii_case("none") && !word.eq_ignore_ascii_case("hidden");
            continue;
        }
        if is_border_width_word(word) {
            width = Some(normalize_border_width_token(word).into_owned());
        } else if word.eq_ignore_ascii_case("currentcolor") || Color::parse(word).is_some() {
            color = Some(word.to_string());
        } else {
            return None;
        }
    }
    if !seen_any {
        return None;
    }
    let resolved_width = if visible_style {
        width.unwrap_or_else(|| "3px".to_string())
    } else {
        "0px".to_string()
    };
    Some((
        resolved_width,
        color.unwrap_or_else(|| "currentcolor".to_string()),
    ))
}

fn expand_four_side_words(value: &str) -> Option<[&str; 4]> {
    let words = split_words(value);
    crate::border::expand(&words)
}

fn expand_radius_corners(value: &str) -> Option<[String; 4]> {
    let (h_raw, v_raw) = match value.split_once('/') {
        Some((h, v)) => (h, Some(v)),
        None => (value, None),
    };
    let h = expand_four_side_words(h_raw)?;
    let v = match v_raw {
        Some(v) => expand_four_side_words(v)?,
        None => h,
    };
    Some([0, 1, 2, 3].map(|corner| {
        if h[corner] == v[corner] {
            h[corner].to_string()
        } else {
            format!("{} {}", h[corner], v[corner])
        }
    }))
}

fn extract_flex_parts(value: &str) -> Option<(String, String, String)> {
    let trimmed = value.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "none" => return Some(("0".to_string(), "0".to_string(), "auto".to_string())),
        "auto" => return Some(("1".to_string(), "1".to_string(), "auto".to_string())),
        "initial" => return Some(("0".to_string(), "1".to_string(), "auto".to_string())),
        _ => {}
    }
    let mut numbers = Vec::new();
    let mut basis: Option<&str> = None;
    for word in split_words(value) {
        if let Some(number) = parse_number(word) {
            numbers.push(number);
        } else if word.eq_ignore_ascii_case("content") {
            basis = Some("auto");
        } else if parse_length(word).is_some() {
            basis = Some(word);
        } else {
            return None;
        }
    }
    let grow = numbers.first().copied();
    let shrink = numbers.get(1).copied();
    if grow.is_none() && basis.is_none() {
        return None;
    }
    let basis = basis.unwrap_or(if grow.is_some() { "0px" } else { "auto" });
    Some((
        format!("{}", grow.unwrap_or(1.0).max(0.0)),
        format!("{}", shrink.unwrap_or(1.0).max(0.0)),
        basis.to_string(),
    ))
}

fn extract_background_parts(value: &str) -> Option<(String, String, String, String)> {
    let parts = split_top_level(value);
    let mut images = Vec::with_capacity(parts.len());
    let mut positions = Vec::with_capacity(parts.len());
    let mut sizes = Vec::with_capacity(parts.len());
    let mut color = "transparent".to_string();
    for (index, layer) in parts.iter().enumerate() {
        let mut depth = 0_usize;
        let slash = layer.char_indices().find_map(|(at, ch)| {
            match ch {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                '/' if depth == 0 => return Some(at),
                _ => {}
            }
            None
        });
        let (place, size) = match slash {
            Some(at) => (&layer[..at], Some(&layer[at + 1..])),
            None => (*layer, None),
        };
        let mut size_words = Vec::new();
        let mut trailing = Vec::new();
        for word in size.map(split_words).unwrap_or_default() {
            let is_size = matches!(
                word.to_ascii_lowercase().as_str(),
                "auto" | "cover" | "contain"
            ) || parse_length(word).is_some();
            if is_size && size_words.len() < 2 && trailing.is_empty() {
                size_words.push(word);
            } else {
                trailing.push(word);
            }
        }
        let mut image_word: Option<&str> = None;
        let mut pos_words = Vec::new();
        for word in split_words(place).into_iter().chain(trailing) {
            let lower = word.to_ascii_lowercase();
            if image_word.is_none() && parse_layer_image(word).is_some() {
                image_word = Some(word);
            } else if matches!(
                lower.as_str(),
                "repeat" | "no-repeat" | "repeat-x" | "repeat-y"
            ) {
                continue;
            } else if index + 1 == parts.len()
                && (word.eq_ignore_ascii_case("currentcolor") || Color::parse(word).is_some())
            {
                color = word.to_string();
            } else if !matches!(
                lower.as_str(),
                "border-box" | "padding-box" | "content-box" | "scroll" | "fixed" | "local"
            ) {
                pos_words.push(word);
            }
        }
        images.push(image_word.unwrap_or("none").to_string());
        positions.push(if pos_words.is_empty() {
            "0% 0%".to_string()
        } else {
            pos_words.join(" ")
        });
        sizes.push(if size_words.is_empty() {
            "auto".to_string()
        } else {
            size_words.join(" ")
        });
    }
    Some((
        color,
        images.join(", "),
        positions.join(", "),
        sizes.join(", "),
    ))
}

fn expand_shorthand_entries(property: &str, value: &str) -> Option<Vec<(&'static str, String)>> {
    match property {
        "margin" => {
            let sides = expand_four_side_words(value)?;
            Some(vec![
                ("margin-top", sides[0].to_string()),
                ("margin-right", sides[1].to_string()),
                ("margin-bottom", sides[2].to_string()),
                ("margin-left", sides[3].to_string()),
            ])
        }
        "padding" => {
            let sides = expand_four_side_words(value)?;
            Some(vec![
                ("padding-top", sides[0].to_string()),
                ("padding-right", sides[1].to_string()),
                ("padding-bottom", sides[2].to_string()),
                ("padding-left", sides[3].to_string()),
            ])
        }
        "inset" => {
            let sides = expand_four_side_words(value)?;
            Some(vec![
                ("top", sides[0].to_string()),
                ("right", sides[1].to_string()),
                ("bottom", sides[2].to_string()),
                ("left", sides[3].to_string()),
            ])
        }
        "border-radius" => {
            let corners = expand_radius_corners(value)?;
            Some(vec![
                ("border-top-left-radius", corners[0].clone()),
                ("border-top-right-radius", corners[1].clone()),
                ("border-bottom-right-radius", corners[2].clone()),
                ("border-bottom-left-radius", corners[3].clone()),
            ])
        }
        "border-width" => {
            let sides = expand_four_side_words(value)?;
            Some(vec![
                (
                    "border-top-width",
                    normalize_border_width_token(sides[0]).into_owned(),
                ),
                (
                    "border-right-width",
                    normalize_border_width_token(sides[1]).into_owned(),
                ),
                (
                    "border-bottom-width",
                    normalize_border_width_token(sides[2]).into_owned(),
                ),
                (
                    "border-left-width",
                    normalize_border_width_token(sides[3]).into_owned(),
                ),
            ])
        }
        "border-color" => {
            let sides = expand_four_side_words(value)?;
            Some(vec![
                ("border-top-color", sides[0].to_string()),
                ("border-right-color", sides[1].to_string()),
                ("border-bottom-color", sides[2].to_string()),
                ("border-left-color", sides[3].to_string()),
            ])
        }
        "border" => {
            let (width, color) = extract_border_side_parts(value)?;
            Some(vec![
                ("border-top-width", width.clone()),
                ("border-right-width", width.clone()),
                ("border-bottom-width", width.clone()),
                ("border-left-width", width),
                ("border-top-color", color.clone()),
                ("border-right-color", color.clone()),
                ("border-bottom-color", color.clone()),
                ("border-left-color", color),
            ])
        }
        "border-top" => {
            let (width, color) = extract_border_side_parts(value)?;
            Some(vec![
                ("border-top-width", width),
                ("border-top-color", color),
            ])
        }
        "border-right" => {
            let (width, color) = extract_border_side_parts(value)?;
            Some(vec![
                ("border-right-width", width),
                ("border-right-color", color),
            ])
        }
        "border-bottom" => {
            let (width, color) = extract_border_side_parts(value)?;
            Some(vec![
                ("border-bottom-width", width),
                ("border-bottom-color", color),
            ])
        }
        "border-left" => {
            let (width, color) = extract_border_side_parts(value)?;
            Some(vec![
                ("border-left-width", width),
                ("border-left-color", color),
            ])
        }
        "outline" => {
            let (width, color) = extract_border_side_parts(value)?;
            Some(vec![("outline-width", width), ("outline-color", color)])
        }
        "gap" | "grid-gap" => {
            let words = split_words(value);
            let row = *words.first()?;
            let col = *words.get(1).unwrap_or(&row);
            Some(vec![
                ("row-gap", row.to_string()),
                ("column-gap", col.to_string()),
            ])
        }
        "flex" => {
            let (grow, shrink, basis) = extract_flex_parts(value)?;
            Some(vec![
                ("flex-grow", grow),
                ("flex-shrink", shrink),
                ("flex-basis", basis),
            ])
        }
        "background" => {
            let (color, image, position, size) = extract_background_parts(value)?;
            Some(vec![
                ("background-color", color),
                ("background-image", image),
                ("background-position", position),
                ("background-size", size),
            ])
        }
        _ => None,
    }
}

fn extract_longhand_from_shorthand(shorthand: &str, value: &str, longhand: &str) -> Option<String> {
    match shorthand {
        "margin" | "padding" | "inset" => {
            let sides = expand_four_side_words(value)?;
            let index = match longhand {
                "margin-top" | "padding-top" | "top" => 0,
                "margin-right" | "padding-right" | "right" => 1,
                "margin-bottom" | "padding-bottom" | "bottom" => 2,
                "margin-left" | "padding-left" | "left" => 3,
                _ => return None,
            };
            Some(sides[index].to_string())
        }
        "border-radius" => {
            let corners = expand_radius_corners(value)?;
            let index = match longhand {
                "border-top-left-radius" => 0,
                "border-top-right-radius" => 1,
                "border-bottom-right-radius" => 2,
                "border-bottom-left-radius" => 3,
                _ => return None,
            };
            Some(corners[index].clone())
        }
        "border-width" => {
            let sides = expand_four_side_words(value)?;
            let index = match longhand {
                "border-top-width" => 0,
                "border-right-width" => 1,
                "border-bottom-width" => 2,
                "border-left-width" => 3,
                _ => return None,
            };
            Some(normalize_border_width_token(sides[index]).into_owned())
        }
        "border-color" => {
            let sides = expand_four_side_words(value)?;
            let index = match longhand {
                "border-top-color" => 0,
                "border-right-color" => 1,
                "border-bottom-color" => 2,
                "border-left-color" => 3,
                _ => return None,
            };
            Some(sides[index].to_string())
        }
        "border" | "border-top" | "border-right" | "border-bottom" | "border-left" | "outline" => {
            let (width, color) = extract_border_side_parts(value)?;
            if longhand.ends_with("-width") {
                Some(width)
            } else if longhand.ends_with("-color") {
                Some(color)
            } else {
                None
            }
        }
        "grid-row-gap" => Some(value.trim().to_string()),
        "grid-column-gap" => Some(value.trim().to_string()),
        "gap" | "grid-gap" => {
            let words = split_words(value);
            let row = *words.first()?;
            let col = *words.get(1).unwrap_or(&row);
            Some(if longhand == "row-gap" { row } else { col }.to_string())
        }
        "flex" => {
            let (grow, shrink, basis) = extract_flex_parts(value)?;
            match longhand {
                "flex-grow" => Some(grow),
                "flex-shrink" => Some(shrink),
                "flex-basis" => Some(basis),
                _ => None,
            }
        }
        "background" => {
            let (color, image, position, size) = extract_background_parts(value)?;
            match longhand {
                "background-color" => Some(color),
                "background-image" => Some(image),
                "background-position" => Some(position),
                "background-size" => Some(size),
                _ => None,
            }
        }
        _ => None,
    }
}

const MARGIN_SIDES: [&str; 4] = ["margin-top", "margin-right", "margin-bottom", "margin-left"];
const PADDING_SIDES: [&str; 4] = [
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
];
const INSET_SIDES: [&str; 4] = ["top", "right", "bottom", "left"];
const BORDER_SIDES: [&str; 4] = ["border-top", "border-right", "border-bottom", "border-left"];
const BORDER_WIDTH_SIDES: [&str; 4] = [
    "border-top-width",
    "border-right-width",
    "border-bottom-width",
    "border-left-width",
];
const BORDER_STYLE_SIDES: [&str; 4] = [
    "border-top-style",
    "border-right-style",
    "border-bottom-style",
    "border-left-style",
];
const BORDER_COLOR_SIDES: [&str; 4] = [
    "border-top-color",
    "border-right-color",
    "border-bottom-color",
    "border-left-color",
];
const BORDER_CORNER_PROPS: [&str; 4] = [
    "border-top-left-radius",
    "border-top-right-radius",
    "border-bottom-right-radius",
    "border-bottom-left-radius",
];
const BORDER_CORNER_ANIM: [AnimatableProperty; 4] = [
    AnimatableProperty::BorderTopLeftRadius,
    AnimatableProperty::BorderTopRightRadius,
    AnimatableProperty::BorderBottomRightRadius,
    AnimatableProperty::BorderBottomLeftRadius,
];

fn logical_corner_index(property: &str, mode: WritingMode, rtl: bool) -> Option<usize> {
    match property {
        "border-start-start-radius" => Some(mode.corner_index(rtl, false, false)),
        "border-start-end-radius" => Some(mode.corner_index(rtl, false, true)),
        "border-end-start-radius" => Some(mode.corner_index(rtl, true, false)),
        "border-end-end-radius" => Some(mode.corner_index(rtl, true, true)),
        _ => None,
    }
}

fn map_logical_single(property: &str, mode: WritingMode, rtl: bool) -> Option<&'static str> {
    let vertical = mode.is_vertical();
    let is = mode.inline_start_side(rtl);
    let ie = mode.inline_end_side(rtl);
    let bs = mode.block_start_side();
    let be = mode.block_end_side();
    Some(match property {
        "inline-size" => {
            if vertical {
                "height"
            } else {
                "width"
            }
        }
        "block-size" => {
            if vertical {
                "width"
            } else {
                "height"
            }
        }
        "min-inline-size" => {
            if vertical {
                "min-height"
            } else {
                "min-width"
            }
        }
        "max-inline-size" => {
            if vertical {
                "max-height"
            } else {
                "max-width"
            }
        }
        "min-block-size" => {
            if vertical {
                "min-width"
            } else {
                "min-height"
            }
        }
        "max-block-size" => {
            if vertical {
                "max-width"
            } else {
                "max-height"
            }
        }
        "contain-intrinsic-inline-size" => {
            if vertical {
                "contain-intrinsic-height"
            } else {
                "contain-intrinsic-width"
            }
        }
        "contain-intrinsic-block-size" => {
            if vertical {
                "contain-intrinsic-width"
            } else {
                "contain-intrinsic-height"
            }
        }
        "overflow-inline" => {
            if vertical {
                "overflow-y"
            } else {
                "overflow-x"
            }
        }
        "overflow-block" => {
            if vertical {
                "overflow-x"
            } else {
                "overflow-y"
            }
        }
        "margin-inline-start" => MARGIN_SIDES[is],
        "margin-inline-end" => MARGIN_SIDES[ie],
        "margin-block-start" => MARGIN_SIDES[bs],
        "margin-block-end" => MARGIN_SIDES[be],
        "padding-inline-start" => PADDING_SIDES[is],
        "padding-inline-end" => PADDING_SIDES[ie],
        "padding-block-start" => PADDING_SIDES[bs],
        "padding-block-end" => PADDING_SIDES[be],
        "inset-inline-start" => INSET_SIDES[is],
        "inset-inline-end" => INSET_SIDES[ie],
        "inset-block-start" => INSET_SIDES[bs],
        "inset-block-end" => INSET_SIDES[be],
        "border-inline-start" => BORDER_SIDES[is],
        "border-inline-end" => BORDER_SIDES[ie],
        "border-block-start" => BORDER_SIDES[bs],
        "border-block-end" => BORDER_SIDES[be],
        "border-inline-start-width" => BORDER_WIDTH_SIDES[is],
        "border-inline-end-width" => BORDER_WIDTH_SIDES[ie],
        "border-block-start-width" => BORDER_WIDTH_SIDES[bs],
        "border-block-end-width" => BORDER_WIDTH_SIDES[be],
        "border-inline-start-style" => BORDER_STYLE_SIDES[is],
        "border-inline-end-style" => BORDER_STYLE_SIDES[ie],
        "border-block-start-style" => BORDER_STYLE_SIDES[bs],
        "border-block-end-style" => BORDER_STYLE_SIDES[be],
        "border-inline-start-color" => BORDER_COLOR_SIDES[is],
        "border-inline-end-color" => BORDER_COLOR_SIDES[ie],
        "border-block-start-color" => BORDER_COLOR_SIDES[bs],
        "border-block-end-color" => BORDER_COLOR_SIDES[be],
        _ => return None,
    })
}

fn map_logical_pair(property: &str, mode: WritingMode, rtl: bool) -> Option<[&'static str; 2]> {
    let is = mode.inline_start_side(rtl);
    let ie = mode.inline_end_side(rtl);
    let bs = mode.block_start_side();
    let be = mode.block_end_side();
    Some(match property {
        "margin-inline" => [MARGIN_SIDES[is], MARGIN_SIDES[ie]],
        "margin-block" => [MARGIN_SIDES[bs], MARGIN_SIDES[be]],
        "padding-inline" => [PADDING_SIDES[is], PADDING_SIDES[ie]],
        "padding-block" => [PADDING_SIDES[bs], PADDING_SIDES[be]],
        "inset-inline" => [INSET_SIDES[is], INSET_SIDES[ie]],
        "inset-block" => [INSET_SIDES[bs], INSET_SIDES[be]],
        "border-inline" => [BORDER_SIDES[is], BORDER_SIDES[ie]],
        "border-block" => [BORDER_SIDES[bs], BORDER_SIDES[be]],
        "border-inline-width" => [BORDER_WIDTH_SIDES[is], BORDER_WIDTH_SIDES[ie]],
        "border-block-width" => [BORDER_WIDTH_SIDES[bs], BORDER_WIDTH_SIDES[be]],
        "border-inline-style" => [BORDER_STYLE_SIDES[is], BORDER_STYLE_SIDES[ie]],
        "border-block-style" => [BORDER_STYLE_SIDES[bs], BORDER_STYLE_SIDES[be]],
        "border-inline-color" => [BORDER_COLOR_SIDES[is], BORDER_COLOR_SIDES[ie]],
        "border-block-color" => [BORDER_COLOR_SIDES[bs], BORDER_COLOR_SIDES[be]],
        _ => return None,
    })
}

fn expand_declaration_for_motion(
    property: &str,
    value: &str,
    mode: WritingMode,
    rtl: bool,
) -> Vec<(String, String)> {
    if let Some(corner) = logical_corner_index(property, mode, rtl) {
        let formatted = if mode.is_vertical() {
            let words = split_words(value);
            if words.len() == 2 {
                format!("{} {}", words[1], words[0])
            } else {
                value.trim().to_string()
            }
        } else {
            value.trim().to_string()
        };
        return vec![(BORDER_CORNER_PROPS[corner].to_string(), formatted)];
    }
    if let Some(physical) = map_logical_single(property, mode, rtl) {
        return expand_declaration_for_motion(physical, value, mode, rtl);
    }
    if let Some([first, second]) = map_logical_pair(property, mode, rtl) {
        let mut out = Vec::new();
        if matches!(property, "border-inline" | "border-block") {
            out.extend(expand_declaration_for_motion(first, value, mode, rtl));
            out.extend(expand_declaration_for_motion(second, value, mode, rtl));
        } else {
            let words = split_words(value);
            if let Some(&start) = words.first() {
                let end = *words.get(1).unwrap_or(&start);
                out.extend(expand_declaration_for_motion(first, start, mode, rtl));
                out.extend(expand_declaration_for_motion(second, end, mode, rtl));
            }
        }
        return out;
    }
    if let Some(expanded) = expand_shorthand_entries(property, value) {
        let mut out: Vec<(String, String)> = expanded
            .into_iter()
            .map(|(longhand, part)| (longhand.to_string(), part))
            .collect();
        out.push((property.to_string(), value.to_string()));
        return out;
    }
    vec![(property.to_string(), value.to_string())]
}

fn resolve_transition_targets(
    name: &str,
    mode: WritingMode,
    rtl: bool,
) -> Option<[Option<AnimatableProperty>; 2]> {
    if let Some(parsed) = AnimatableProperty::parse(name) {
        return Some([Some(parsed), None]);
    }
    if let Some(corner) = logical_corner_index(name, mode, rtl) {
        return Some([Some(BORDER_CORNER_ANIM[corner]), None]);
    }
    if let Some(physical) = map_logical_single(name, mode, rtl) {
        return AnimatableProperty::parse(physical).map(|parsed| [Some(parsed), None]);
    }
    if let Some([first, second]) = map_logical_pair(name, mode, rtl) {
        let a = AnimatableProperty::parse(first);
        let b = AnimatableProperty::parse(second);
        if a.is_some() || b.is_some() {
            return Some([a, b]);
        }
    }
    None
}

// returns (logical_side_name, logical_pair_name) for a physical side index (0=top,1=right,2=bottom,3=left)
fn logical_axis_for_side(side: usize, mode: WritingMode, rtl: bool) -> (bool, bool) {
    if side == mode.inline_start_side(rtl) {
        (true, false)
    } else if side == mode.inline_end_side(rtl) {
        (true, true)
    } else if side == mode.block_start_side() {
        (false, false)
    } else {
        (false, true)
    }
}

fn covering_logical_properties(
    physical: &str,
    mode: WritingMode,
    rtl: bool,
) -> ([&'static str; 4], usize) {
    let vertical = mode.is_vertical();
    let mut out = [""; 4];
    let mut len = 0;
    let mut push = |name: &'static str| {
        out[len] = name;
        len += 1;
    };
    match physical {
        "width" => push(if vertical {
            "block-size"
        } else {
            "inline-size"
        }),
        "height" => push(if vertical {
            "inline-size"
        } else {
            "block-size"
        }),
        "min-width" => push(if vertical {
            "min-block-size"
        } else {
            "min-inline-size"
        }),
        "max-width" => push(if vertical {
            "max-block-size"
        } else {
            "max-inline-size"
        }),
        "min-height" => push(if vertical {
            "min-inline-size"
        } else {
            "min-block-size"
        }),
        "max-height" => push(if vertical {
            "max-inline-size"
        } else {
            "max-block-size"
        }),
        "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => {
            let side = MARGIN_SIDES
                .iter()
                .position(|&s| s == physical)
                .unwrap_or(0);
            match logical_axis_for_side(side, mode, rtl) {
                (true, false) => {
                    push("margin-inline-start");
                    push("margin-inline");
                }
                (true, true) => {
                    push("margin-inline-end");
                    push("margin-inline");
                }
                (false, false) => {
                    push("margin-block-start");
                    push("margin-block");
                }
                (false, true) => {
                    push("margin-block-end");
                    push("margin-block");
                }
            }
        }
        "padding-top" | "padding-right" | "padding-bottom" | "padding-left" => {
            let side = PADDING_SIDES
                .iter()
                .position(|&s| s == physical)
                .unwrap_or(0);
            match logical_axis_for_side(side, mode, rtl) {
                (true, false) => {
                    push("padding-inline-start");
                    push("padding-inline");
                }
                (true, true) => {
                    push("padding-inline-end");
                    push("padding-inline");
                }
                (false, false) => {
                    push("padding-block-start");
                    push("padding-block");
                }
                (false, true) => {
                    push("padding-block-end");
                    push("padding-block");
                }
            }
        }
        "top" | "right" | "bottom" | "left" => {
            let side = INSET_SIDES.iter().position(|&s| s == physical).unwrap_or(0);
            match logical_axis_for_side(side, mode, rtl) {
                (true, false) => {
                    push("inset-inline-start");
                    push("inset-inline");
                }
                (true, true) => {
                    push("inset-inline-end");
                    push("inset-inline");
                }
                (false, false) => {
                    push("inset-block-start");
                    push("inset-block");
                }
                (false, true) => {
                    push("inset-block-end");
                    push("inset-block");
                }
            }
        }
        "border-top-width" | "border-right-width" | "border-bottom-width" | "border-left-width" => {
            let side = BORDER_WIDTH_SIDES
                .iter()
                .position(|&s| s == physical)
                .unwrap_or(0);
            match logical_axis_for_side(side, mode, rtl) {
                (true, false) => {
                    push("border-inline-start-width");
                    push("border-inline-width");
                    push("border-inline-start");
                    push("border-inline");
                }
                (true, true) => {
                    push("border-inline-end-width");
                    push("border-inline-width");
                    push("border-inline-end");
                    push("border-inline");
                }
                (false, false) => {
                    push("border-block-start-width");
                    push("border-block-width");
                    push("border-block-start");
                    push("border-block");
                }
                (false, true) => {
                    push("border-block-end-width");
                    push("border-block-width");
                    push("border-block-end");
                    push("border-block");
                }
            }
        }
        "border-top-color" | "border-right-color" | "border-bottom-color" | "border-left-color" => {
            let side = BORDER_COLOR_SIDES
                .iter()
                .position(|&s| s == physical)
                .unwrap_or(0);
            match logical_axis_for_side(side, mode, rtl) {
                (true, false) => {
                    push("border-inline-start-color");
                    push("border-inline-color");
                    push("border-inline-start");
                    push("border-inline");
                }
                (true, true) => {
                    push("border-inline-end-color");
                    push("border-inline-color");
                    push("border-inline-end");
                    push("border-inline");
                }
                (false, false) => {
                    push("border-block-start-color");
                    push("border-block-color");
                    push("border-block-start");
                    push("border-block");
                }
                (false, true) => {
                    push("border-block-end-color");
                    push("border-block-color");
                    push("border-block-end");
                    push("border-block");
                }
            }
        }
        "border-top-left-radius"
        | "border-top-right-radius"
        | "border-bottom-right-radius"
        | "border-bottom-left-radius" => {
            let target = BORDER_CORNER_PROPS
                .iter()
                .position(|&s| s == physical)
                .unwrap_or(0);
            for (name, block_end, inline_end) in [
                ("border-start-start-radius", false, false),
                ("border-start-end-radius", false, true),
                ("border-end-start-radius", true, false),
                ("border-end-end-radius", true, true),
            ] {
                if mode.corner_index(rtl, block_end, inline_end) == target {
                    push(name);
                    break;
                }
            }
        }
        _ => {}
    }
    (out, len)
}

fn extract_longhand_from_logical(
    winner: &str,
    value: &str,
    physical: &str,
    mode: WritingMode,
    rtl: bool,
) -> Option<String> {
    if logical_corner_index(winner, mode, rtl).is_some() {
        if mode.is_vertical() {
            let words = split_words(value);
            if words.len() == 2 {
                return Some(format!("{} {}", words[1], words[0]));
            }
        }
        return Some(value.trim().to_string());
    }
    if let Some(mapped) = map_logical_single(winner, mode, rtl) {
        if mapped == physical {
            if physical.ends_with("-width") {
                return Some(normalize_border_width_token(value).into_owned());
            }
            return Some(value.trim().to_string());
        }
        return extract_longhand_from_shorthand(mapped, value, physical);
    }
    if let Some([first, second]) = map_logical_pair(winner, mode, rtl) {
        if matches!(winner, "border-inline" | "border-block") {
            return extract_longhand_from_shorthand("border", value, physical);
        }
        let words = split_words(value);
        let start = *words.first()?;
        let end = *words.get(1).unwrap_or(&start);
        let picked = if physical == first {
            start
        } else if physical == second {
            end
        } else {
            return None;
        };
        if physical.ends_with("-width") {
            return Some(normalize_border_width_token(picked).into_owned());
        }
        return Some(picked.to_string());
    }
    None
}

fn parse_transition_property_list(
    value: &str,
    mode: WritingMode,
    rtl: bool,
) -> Vec<[Option<AnimatableProperty>; 2]> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    split_top_level(trimmed)
        .into_iter()
        .map(|part| {
            let trimmed_part = part.trim();
            if trimmed_part.starts_with("--") {
                return [AnimatableProperty::custom(trimmed_part), None];
            }
            let lowered = trimmed_part.to_ascii_lowercase();
            if lowered == "none" {
                [None, None]
            } else {
                resolve_transition_targets(&lowered, mode, rtl).unwrap_or([None, None])
            }
        })
        .collect()
}

fn parse_duration_list(value: &str) -> Vec<u64> {
    split_top_level(value)
        .into_iter()
        .map(|part| {
            let lowered = part.trim().to_ascii_lowercase();
            parse_duration(&lowered).unwrap_or(0)
        })
        .collect()
}

fn parse_timing_list(value: &str) -> Vec<Timing> {
    split_top_level(value)
        .into_iter()
        .map(|part| parse_timing(&part.trim().to_ascii_lowercase()).unwrap_or(Timing::EASE))
        .collect()
}

fn parse_transition_behavior_list(value: &str) -> Vec<TransitionBehavior> {
    split_top_level(value)
        .into_iter()
        .map(|part| {
            if part.trim().eq_ignore_ascii_case("allow-discrete") {
                TransitionBehavior::AllowDiscrete
            } else {
                TransitionBehavior::Normal
            }
        })
        .collect()
}

// an element without its own entry reads its nearest ancestor's properties
impl CascadeIdentity {
    pub(crate) fn ptr(&self) -> usize {
        // cascade pointers are at least 8-byte aligned, so the low 3 bits hold writing-mode and rtl
        let raw = Rc::as_ptr(&self.0) as usize;
        debug_assert_eq!(raw & 7, 0);
        raw | ((self.1 as usize) << 1) | usize::from(self.2)
    }

    fn all_cutoff(&self) -> Option<(Specificity, usize)> {
        self.0.get("all").map(|(rank, order, _)| (*rank, *order))
    }

    fn raw_entry<'a>(
        &'a self,
        property: &str,
        cutoff: Option<(Specificity, usize)>,
        custom_properties: Option<&'a BTreeMap<String, String>>,
    ) -> Option<(Specificity, usize, Cow<'a, str>)> {
        static EMPTY: BTreeMap<String, String> = BTreeMap::new();
        let (rank, order, raw) = self.0.get(property)?;
        if cutoff.is_some_and(|cut| (*rank, *order) <= cut) {
            return None;
        }
        let resolved = resolve_custom_value(raw, custom_properties.unwrap_or(&EMPTY))?;
        Some((*rank, *order, resolved))
    }

    pub(crate) fn value<'a>(
        &'a self,
        property: &str,
        custom_properties: Option<&'a BTreeMap<String, String>>,
    ) -> Option<Cow<'a, str>> {
        let cutoff = self.all_cutoff();
        let mut best: Option<(&str, Specificity, usize, Cow<'a, str>)> = self
            .raw_entry(property, cutoff, custom_properties)
            .map(|(rank, order, value)| (property, rank, order, value));
        if property.starts_with("--") {
            return best.map(|(_, _, _, value)| value).or_else(|| {
                let raw = custom_properties?.get(property)?;
                resolve_custom_value(raw, custom_properties?)
            });
        }
        for &shorthand in covering_shorthands(property) {
            if let Some((rank, order, value)) = self.raw_entry(shorthand, cutoff, custom_properties)
                && best
                    .as_ref()
                    .is_none_or(|(_, br, bo, _)| (rank, order) > (*br, *bo))
            {
                best = Some((shorthand, rank, order, value));
            }
        }
        if self.3 {
            let (logical_list, logical_len) = covering_logical_properties(property, self.1, self.2);
            for &logical in &logical_list[..logical_len] {
                if let Some((rank, order, value)) =
                    self.raw_entry(logical, cutoff, custom_properties)
                    && best
                        .as_ref()
                        .is_none_or(|(_, br, bo, _)| (rank, order) > (*br, *bo))
                {
                    best = Some((logical, rank, order, value));
                }
            }
        }
        let Some((winner, _, _, resolved)) = best else {
            if property == "display" {
                return Some(Cow::Borrowed(self.4.name()));
            }
            return initial_animatable_value(property).map(Cow::Borrowed);
        };
        if let Some(keyword) = css_wide_keyword(&resolved) {
            if matches!(keyword, "initial" | "unset") {
                if property == "display" {
                    return Some(Cow::Borrowed(if keyword == "initial" {
                        "inline"
                    } else {
                        self.4.name()
                    }));
                }
                return initial_animatable_value(property).map(Cow::Borrowed);
            }
            return None;
        }
        if winner == property {
            if matches!(
                property,
                "border-top-width"
                    | "border-right-width"
                    | "border-bottom-width"
                    | "border-left-width"
                    | "outline-width"
            ) {
                return match normalize_border_width_token(&resolved) {
                    Cow::Borrowed(text) if text.len() == resolved.len() => Some(resolved),
                    Cow::Borrowed(text) => Some(Cow::Owned(text.to_string())),
                    Cow::Owned(text) => Some(Cow::Owned(text)),
                };
            }
            return Some(resolved);
        }
        extract_longhand_from_shorthand(winner, &resolved, property)
            .or_else(|| extract_longhand_from_logical(winner, &resolved, property, self.1, self.2))
            .map(Cow::Owned)
    }

    pub(crate) fn transitions(
        &self,
        custom_properties: Option<&BTreeMap<String, String>>,
    ) -> [Option<Transition>; MAX_TRANSITIONS] {
        let cutoff = self.all_cutoff();
        let shorthand = self.raw_entry("transition", cutoff, custom_properties);
        let sh_rank = shorthand.as_ref().map(|(rank, order, _)| (*rank, *order));
        let prop_entry = self
            .raw_entry("transition-property", cutoff, custom_properties)
            .filter(|(r, o, _)| sh_rank.is_none_or(|sh| (*r, *o) > sh));
        let dur_entry = self
            .raw_entry("transition-duration", cutoff, custom_properties)
            .filter(|(r, o, _)| sh_rank.is_none_or(|sh| (*r, *o) > sh));
        let timing_entry = self
            .raw_entry("transition-timing-function", cutoff, custom_properties)
            .filter(|(r, o, _)| sh_rank.is_none_or(|sh| (*r, *o) > sh));
        let delay_entry = self
            .raw_entry("transition-delay", cutoff, custom_properties)
            .filter(|(r, o, _)| sh_rank.is_none_or(|sh| (*r, *o) > sh));
        let behavior_entry = self
            .raw_entry("transition-behavior", cutoff, custom_properties)
            .filter(|(r, o, _)| sh_rank.is_none_or(|sh| (*r, *o) > sh));
        if shorthand.is_none()
            && prop_entry.is_none()
            && dur_entry.is_none()
            && timing_entry.is_none()
            && delay_entry.is_none()
            && behavior_entry.is_none()
        {
            return [None; MAX_TRANSITIONS];
        }
        let (mut props, mut durations, mut timings, mut delays, mut behaviors) = match shorthand {
            Some((_, _, value)) => {
                let items = parse_transition_shorthand_items(&value, self.1, self.2);
                let props = items.iter().map(|item| item.properties).collect::<Vec<_>>();
                let durations = items.iter().map(|item| item.duration).collect::<Vec<_>>();
                let timings = items.iter().map(|item| item.timing).collect::<Vec<_>>();
                let delays = items.iter().map(|item| item.delay).collect::<Vec<_>>();
                let behaviors = items.iter().map(|item| item.behavior).collect::<Vec<_>>();
                (props, durations, timings, delays, behaviors)
            }
            None => (
                vec![[Some(AnimatableProperty::All), None]],
                vec![0],
                vec![Timing::EASE],
                vec![0],
                vec![TransitionBehavior::Normal],
            ),
        };
        if let Some((_, _, value)) = prop_entry {
            props = parse_transition_property_list(&value, self.1, self.2);
        }
        if let Some((_, _, value)) = dur_entry {
            durations = parse_duration_list(&value);
        }
        if let Some((_, _, value)) = timing_entry {
            timings = parse_timing_list(&value);
        }
        if let Some((_, _, value)) = delay_entry {
            delays = parse_duration_list(&value);
        }
        if let Some((_, _, value)) = behavior_entry {
            behaviors = parse_transition_behavior_list(&value);
        }
        if props.is_empty() || durations.is_empty() {
            return [None; MAX_TRANSITIONS];
        }
        if timings.is_empty() {
            timings.push(Timing::EASE);
        }
        if delays.is_empty() {
            delays.push(0);
        }
        if behaviors.is_empty() {
            behaviors.push(TransitionBehavior::Normal);
        }
        let mut collected = Vec::with_capacity(props.len());
        for (index, targets) in props.into_iter().enumerate() {
            let duration = durations[index % durations.len()];
            let timing = timings[index % timings.len()];
            let delay = delays[index % delays.len()];
            let behavior = behaviors[index % behaviors.len()];
            for property in targets.into_iter().flatten() {
                if property.is_discrete() && behavior != TransitionBehavior::AllowDiscrete {
                    continue;
                }
                let property = if property == AnimatableProperty::All
                    && behavior == TransitionBehavior::AllowDiscrete
                {
                    AnimatableProperty::AllDiscrete
                } else {
                    property
                };
                collected.push(Transition {
                    property,
                    duration,
                    delay,
                    timing,
                });
            }
        }
        // reverse before truncating so the last matching css transition entries win
        collected.reverse();
        collected.truncate(MAX_TRANSITIONS);
        let mut out = [None; MAX_TRANSITIONS];
        for (slot, item) in out.iter_mut().zip(collected) {
            *slot = Some(item);
        }
        out
    }

    pub(crate) fn animation(
        &self,
        custom_properties: Option<&BTreeMap<String, String>>,
    ) -> Option<Animation> {
        if !self.0.contains_key("animation") && !self.0.contains_key("animation-name") {
            return None;
        }
        let cutoff = self.all_cutoff();
        let mut entries = [
            "animation",
            "animation-name",
            "animation-duration",
            "animation-delay",
            "animation-timing-function",
            "animation-iteration-count",
            "animation-direction",
            "animation-fill-mode",
        ]
        .into_iter()
        .filter_map(|property| {
            self.raw_entry(property, cutoff, custom_properties)
                .map(|(rank, order, value)| (rank, order, property, value))
        })
        .collect::<Vec<_>>();
        if entries.is_empty() {
            return None;
        }
        entries.sort_unstable_by_key(|(rank, order, _, _)| (*rank, *order));
        let mut builder = AnimationBuilder::default();
        for (_, _, property, value) in entries {
            builder.apply(property, &value);
        }
        builder.finish()
    }
}

#[derive(Default)]
struct AnimationBuilder {
    animation: Option<Animation>,
    duration: Option<u64>,
    delay: Option<u64>,
    timing: Option<Timing>,
    iterations: Option<Option<f32>>,
    alternate: Option<bool>,
    reverse: Option<bool>,
    fill_backwards: Option<bool>,
    fill_forwards: Option<bool>,
}

fn first_top_level_item(value: &str) -> &str {
    let mut depth = 0_usize;
    for (index, byte) in value.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => return value[..index].trim(),
            _ => {}
        }
    }
    value.trim()
}

impl AnimationBuilder {
    fn apply(&mut self, property: &str, value: &str) -> bool {
        let wide = css_wide_keyword(value).is_some();
        match property {
            "animation" => {
                self.animation = if wide { None } else { parse_animation(value) };
                self.duration = None;
                self.delay = None;
                self.timing = None;
                self.iterations = None;
                self.alternate = None;
                self.reverse = None;
                self.fill_backwards = None;
                self.fill_forwards = None;
                true
            }
            "animation-name" => {
                let first = first_top_level_item(value);
                if wide || first.is_empty() || first.eq_ignore_ascii_case("none") {
                    self.animation = None;
                } else if let Some(animation) = &mut self.animation {
                    animation.name = first.to_string();
                } else {
                    self.animation = Some(Animation {
                        name: first.to_string(),
                        duration: 0,
                        delay: 0,
                        timing: Timing::EASE,
                        iterations: Some(1.0),
                        alternate: false,
                        reverse: false,
                        fill_backwards: false,
                        fill_forwards: false,
                    });
                }
                true
            }
            "animation-duration" => {
                if wide {
                    self.duration = Some(0);
                } else {
                    let first = first_top_level_item(value).to_ascii_lowercase();
                    if first == "auto" {
                        self.duration = Some(0);
                    } else if let Some(duration) = parse_duration(&first) {
                        self.duration = Some(duration);
                    }
                }
                true
            }
            "animation-delay" => {
                if wide {
                    self.delay = Some(0);
                } else if let Some(delay) =
                    parse_duration(&first_top_level_item(value).to_ascii_lowercase())
                {
                    self.delay = Some(delay);
                }
                true
            }
            "animation-timing-function" => {
                if wide {
                    self.timing = Some(Timing::EASE);
                } else if let Some(timing) =
                    parse_timing(&first_top_level_item(value).to_ascii_lowercase())
                {
                    self.timing = Some(timing);
                }
                true
            }
            "animation-iteration-count" => {
                if wide {
                    self.iterations = Some(Some(1.0));
                } else {
                    let first = first_top_level_item(value).to_ascii_lowercase();
                    if first == "infinite" {
                        self.iterations = Some(None);
                    } else if let Ok(count) = first.parse::<f32>()
                        && count.is_finite()
                        && count >= 0.0
                    {
                        self.iterations = Some(Some(count));
                    }
                }
                true
            }
            "animation-direction" => {
                if wide {
                    self.alternate = Some(false);
                    self.reverse = Some(false);
                } else {
                    match first_top_level_item(value).to_ascii_lowercase().as_str() {
                        "alternate" => {
                            self.alternate = Some(true);
                            self.reverse = Some(false);
                        }
                        "alternate-reverse" => {
                            self.alternate = Some(true);
                            self.reverse = Some(true);
                        }
                        "reverse" => {
                            self.alternate = Some(false);
                            self.reverse = Some(true);
                        }
                        "normal" => {
                            self.alternate = Some(false);
                            self.reverse = Some(false);
                        }
                        _ => {}
                    }
                }
                true
            }
            "animation-fill-mode" => {
                if wide {
                    self.fill_backwards = Some(false);
                    self.fill_forwards = Some(false);
                } else {
                    match first_top_level_item(value).to_ascii_lowercase().as_str() {
                        "none" => {
                            self.fill_backwards = Some(false);
                            self.fill_forwards = Some(false);
                        }
                        "forwards" => {
                            self.fill_backwards = Some(false);
                            self.fill_forwards = Some(true);
                        }
                        "backwards" => {
                            self.fill_backwards = Some(true);
                            self.fill_forwards = Some(false);
                        }
                        "both" => {
                            self.fill_backwards = Some(true);
                            self.fill_forwards = Some(true);
                        }
                        _ => {}
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn finish(self) -> Option<Animation> {
        let mut animation = self.animation?;
        if let Some(duration) = self.duration {
            animation.duration = duration;
        }
        if let Some(delay) = self.delay {
            animation.delay = delay;
        }
        if let Some(timing) = self.timing {
            animation.timing = timing;
        }
        if let Some(iterations) = self.iterations {
            animation.iterations = iterations;
        }
        if let Some(alternate) = self.alternate {
            animation.alternate = alternate;
        }
        if let Some(reverse) = self.reverse {
            animation.reverse = reverse;
        }
        if let Some(fill_backwards) = self.fill_backwards {
            animation.fill_backwards = fill_backwards;
        }
        if let Some(fill_forwards) = self.fill_forwards {
            animation.fill_forwards = fill_forwards;
        }
        Some(animation)
    }
}

pub(crate) fn inherited_custom_properties<'a>(
    state: &'a StyleState,
    document: &Document,
    node: NodeId,
) -> Option<&'a BTreeMap<String, String>> {
    if state.custom_properties.is_empty() {
        return None;
    }
    if document.has_shadow_roots() {
        let mut current = Some(node);
        while let Some(candidate) = current {
            if let Some(map) = state.custom_properties.get(&candidate) {
                return Some(map);
            }
            current = document.composed_parent(candidate);
        }
        return None;
    }
    // when only one ancestor (typically :root) declares custom properties, avoid per-hop hashing
    if state.custom_properties.len() == 1
        && let Some((&owner, map)) = state.custom_properties.iter().next()
    {
        let mut current = Some(node);
        while let Some(candidate) = current {
            if candidate == owner {
                return Some(map);
            }
            current = document.parent(candidate);
        }
        return None;
    }
    let mut current = Some(node);
    while let Some(candidate) = current {
        if let Some(map) = state.custom_properties.get(&candidate) {
            return Some(map);
        }
        current = document.parent(candidate);
    }
    None
}

fn resolve_custom_value<'a>(
    value: &'a str,
    properties: &'a BTreeMap<String, String>,
) -> Option<Cow<'a, str>> {
    let Some(first) = find_var_function(value) else {
        return Some(Cow::Borrowed(value));
    };
    // borrow directly without allocating when the entire value is a single non-nested var()
    if first == 0
        && value.as_bytes().last() == Some(&b')')
        && let Some(close) = matching_parenthesis(value, 3)
        && close + 1 == value.len()
        && let Some((name, fallback)) = parse_var_arguments(&value[4..close])
    {
        if let Some(raw) = properties.get(name) {
            if find_var_function(raw).is_none() {
                return Some(Cow::Borrowed(raw.as_str()));
            }
        } else {
            let fb = fallback?;
            if find_var_function(fb).is_none() {
                return Some(Cow::Borrowed(fb));
            }
        }
    }
    let mut output = String::with_capacity(value.len());
    let mut stack = Vec::new();
    resolve_custom_value_into(value, first, properties, &mut stack, &mut output)?;
    Some(Cow::Owned(output))
}

fn resolve_custom_value_into<'a>(
    value: &'a str,
    first: usize,
    properties: &'a BTreeMap<String, String>,
    stack: &mut Vec<&'a str>,
    output: &mut String,
) -> Option<()> {
    let mut cursor = 0;
    let mut next = Some(first);
    while let Some(start) = next {
        output.push_str(&value[cursor..start]);
        let open = start + 3;
        let close = matching_parenthesis(value, open)?;
        let (name, fallback) = parse_var_arguments(&value[open + 1..close])?;
        let write_resolved =
            |raw: &'a str, stack: &mut Vec<&'a str>, out: &mut String| match find_var_function(raw)
            {
                Some(at) => {
                    let saved = out.len();
                    if resolve_custom_value_into(raw, at, properties, stack, out).is_none() {
                        out.truncate(saved);
                        None
                    } else {
                        Some(())
                    }
                }
                None => {
                    out.push_str(raw);
                    Some(())
                }
            };
        if stack.contains(&name) {
            write_resolved(fallback?, stack, output)?;
        } else if let Some(raw) = properties.get(name) {
            stack.push(name);
            let ok = write_resolved(raw.as_str(), stack, output);
            stack.pop();
            if ok.is_none() {
                write_resolved(fallback?, stack, output)?;
            }
        } else {
            write_resolved(fallback?, stack, output)?;
        }
        cursor = close + 1;
        next = find_var_function(&value[cursor..]).map(|relative| cursor + relative);
    }
    output.push_str(&value[cursor..]);
    Some(())
}

fn find_var_function(value: &str) -> Option<usize> {
    let bytes = value.as_bytes();
    if bytes.len() < 5 {
        return None;
    }
    let mut pos = 3;
    while pos < bytes.len() {
        let rel = bytes[pos..].iter().position(|&b| b == b'(')?;
        let open = pos + rel;
        if bytes[open - 3..open].eq_ignore_ascii_case(b"var") {
            return Some(open - 3);
        }
        pos = open + 1;
    }
    None
}

fn matching_parenthesis(value: &str, open: usize) -> Option<usize> {
    let bytes = value.as_bytes();
    if bytes.get(open) != Some(&b'(') {
        return None;
    }
    let mut depth = 1_usize;
    for (offset, &byte) in bytes[open + 1..].iter().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + 1 + offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_var_arguments(value: &str) -> Option<(&str, Option<&str>)> {
    let mut depth: usize = 0;
    let mut comma = None;
    for (index, byte) in value.as_bytes().iter().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                comma = Some(index);
                break;
            }
            _ => {}
        }
    }
    let name_end = comma.unwrap_or(value.len());
    let name = value[..name_end].trim();
    if !name.starts_with("--") || name.len() == 2 {
        return None;
    }
    let fallback = comma
        .map(|index| value[index + 1..].trim())
        .filter(|fallback| !fallback.is_empty());
    Some((name, fallback))
}

fn parse_z_index(value: &str) -> Option<i32> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("auto") {
        return None;
    }
    value.parse().ok()
}

fn parse_gap_length(value: &str) -> Option<Length> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("normal") {
        return Some(Length::Auto);
    }
    let length = parse_length(value)?;
    match length {
        Length::Auto => None,
        Length::Px(px) if px < 0.0 => None,
        other => Some(other),
    }
}

// grid-template and grid: rows and columns around a slash, optionally with quoted area rows
fn apply_grid_template(style: &mut Style, value: &str) {
    let value = value.trim();
    if value.eq_ignore_ascii_case("none") {
        style.grid_template_rows = Tracks::NONE;
        style.grid_template_columns = Tracks::NONE;
        style.grid_template_areas = Areas::NONE;
        return;
    }
    let (rows, columns) = match value.rsplit_once('/') {
        Some((rows, columns)) => (rows.trim(), columns.trim()),
        None => (value, "none"),
    };
    let auto_flow = |side: &str| {
        let lower = side.to_ascii_lowercase();
        lower.contains("auto-flow").then(|| {
            let dense = lower.contains("dense");
            let sizes = lower.replace("auto-flow", "").replace("dense", "");
            (
                dense,
                Tracks::parse_auto(if sizes.trim().is_empty() {
                    "none"
                } else {
                    &sizes
                }),
            )
        })
    };
    if let Some((dense, sizes)) = auto_flow(rows) {
        style.grid_auto_flow_column = false;
        style.grid_auto_flow_dense = dense;
        style.grid_auto_rows = sizes.unwrap_or(Tracks::NONE);
        style.grid_template_rows = Tracks::NONE;
        style.grid_template_columns = Tracks::parse(columns).unwrap_or(Tracks::NONE);
        style.grid_template_areas = Areas::NONE;
        return;
    }
    if let Some((dense, sizes)) = auto_flow(columns) {
        style.grid_auto_flow_column = true;
        style.grid_auto_flow_dense = dense;
        style.grid_auto_columns = sizes.unwrap_or(Tracks::NONE);
        style.grid_template_columns = Tracks::NONE;
        style.grid_template_rows = Tracks::parse(rows).unwrap_or(Tracks::NONE);
        style.grid_template_areas = Areas::NONE;
        return;
    }
    if rows.contains(['"', '\'']) {
        // each quoted row may be followed by its size
        let mut areas = String::new();
        let mut sizes = Vec::new();
        for (index, part) in rows.split(['"', '\'']).enumerate() {
            if index % 2 == 1 {
                areas.push_str(&format!("\"{part}\" "));
                sizes.push("auto".to_string());
            } else if let Some(size) = sizes.last_mut() {
                let size_text = part
                    .split_ascii_whitespace()
                    .filter(|word| !word.starts_with('[') && !word.ends_with(']'))
                    .collect::<Vec<_>>()
                    .join(" ");
                if !size_text.is_empty() {
                    *size = size_text;
                }
            }
        }
        if let Some(areas) = Areas::parse(&areas) {
            style.grid_template_areas = areas;
            style.grid_template_rows = Tracks::parse(&sizes.join(" ")).unwrap_or(Tracks::NONE);
            style.grid_template_columns = Tracks::parse(columns).unwrap_or(Tracks::NONE);
        }
        return;
    }
    if let (Some(rows), Some(columns)) = (Tracks::parse(rows), Tracks::parse(columns)) {
        style.grid_template_rows = rows;
        style.grid_template_columns = columns;
        style.grid_template_areas = Areas::NONE;
    }
}

// the translate, rotate and scale properties, which apply before transform in that order
fn parse_individual_transform(
    property: &str,
    value: &str,
) -> Option<crate::transform::TransformOp> {
    use crate::transform::{TransformOp, parse_angle};
    let words = value.split_whitespace().collect::<Vec<_>>();
    let number = |word: &str| -> Option<f32> {
        match word.strip_suffix('%') {
            Some(percent) => percent.parse::<f32>().ok().map(|value| value / 100.0),
            None => word.parse::<f32>().ok(),
        }
        .filter(|value| value.is_finite())
    };
    match (property, words.as_slice()) {
        ("translate", [x]) => Some(TransformOp::Translate(
            parse_length(x)?,
            Length::px(0.0),
            0.0,
        )),
        ("translate", [x, y]) => Some(TransformOp::Translate(
            parse_length(x)?,
            parse_length(y)?,
            0.0,
        )),
        ("translate", [x, y, z]) => match parse_length(z)?.as_terms() {
            Some(terms) => Some(TransformOp::Translate(
                parse_length(x)?,
                parse_length(y)?,
                terms.px,
            )),
            _ => None,
        },
        ("rotate", [angle]) => Some(TransformOp::Rotate(0.0, 0.0, 1.0, parse_angle(angle)?)),
        ("rotate", [axis, angle]) => {
            let angle = parse_angle(angle)?;
            match axis.to_ascii_lowercase().as_str() {
                "x" => Some(TransformOp::Rotate(1.0, 0.0, 0.0, angle)),
                "y" => Some(TransformOp::Rotate(0.0, 1.0, 0.0, angle)),
                "z" => Some(TransformOp::Rotate(0.0, 0.0, 1.0, angle)),
                _ => None,
            }
        }
        ("rotate", [x, y, z, angle]) => Some(TransformOp::Rotate(
            number(x)?,
            number(y)?,
            number(z)?,
            parse_angle(angle)?,
        )),
        ("scale", [both]) => Some(TransformOp::Scale(number(both)?, number(both)?, 1.0)),
        ("scale", [x, y]) => Some(TransformOp::Scale(number(x)?, number(y)?, 1.0)),
        ("scale", [x, y, z]) => Some(TransformOp::Scale(number(x)?, number(y)?, number(z)?)),
        _ => None,
    }
}

fn parse_perspective_px(value: &str) -> Option<f32> {
    let terms = parse_length(value)?.as_terms()?;
    if terms.percent != 0.0
        || terms.viewport_width != 0.0
        || terms.viewport_height != 0.0
        || terms.zero_width != 0.0
    {
        return None;
    }
    let px = terms.px + (terms.em + terms.rem) * 16.0;
    (px.is_finite() && px >= 0.0).then(|| px.max(1.0))
}

// transform-origin and perspective-origin: keywords or lengths, with a centered default axis
fn parse_origin(value: &str) -> Option<(Length, Length)> {
    let words = value
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    parse_background_position(&words)
}

// splits on whitespace outside parentheses, so url(...) and functions stay whole
pub(crate) fn split_words(value: &str) -> Vec<&str> {
    let mut words = Vec::new();
    let mut depth = 0_usize;
    let mut start = None;
    if value.is_ascii() {
        for (index, &byte) in value.as_bytes().iter().enumerate() {
            match byte {
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                _ => {}
            }
            if byte.is_ascii_whitespace() && depth == 0 {
                if let Some(begin) = start.take() {
                    words.push(&value[begin..index]);
                }
            } else if start.is_none() {
                start = Some(index);
            }
        }
    } else {
        for (index, character) in value.char_indices() {
            match character {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            }
            if character.is_whitespace() && depth == 0 {
                if let Some(begin) = start.take() {
                    words.push(&value[begin..index]);
                }
            } else if start.is_none() {
                start = Some(index);
            }
        }
    }
    if let Some(begin) = start {
        words.push(&value[begin..]);
    }
    words
}

fn parse_url(word: &str) -> Option<&str> {
    let inner = word
        .get(..4)
        .filter(|prefix| prefix.eq_ignore_ascii_case("url("))
        .and_then(|_| word[4..].strip_suffix(')'))?
        .trim();
    Some(inner.trim_matches(['"', '\'']))
}

// every layer of the shorthand resets all four lists; only the last may carry the color
// a mask takes no color, and its mode and composite words are the alpha and add it draws with
fn parse_layer_shorthand(value: &str, mask: bool) -> Option<(Layers, Color)> {
    let mut layers = Layers::default();
    let mut background = Color::transparent();
    let parts = split_top_level(value);
    for (index, layer) in parts.iter().enumerate() {
        // the size follows a slash outside parentheses, so a slash inside url() stays put
        let mut depth = 0_usize;
        let slash = layer.char_indices().find_map(|(index, character)| {
            match character {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                '/' if depth == 0 => return Some(index),
                _ => {}
            }
            None
        });
        let (place, size) = match slash {
            Some(index) => (&layer[..index], Some(&layer[index + 1..])),
            None => (&layer[..], None),
        };
        // after the slash, only the leading one or two words are the size
        let mut size_words = Vec::new();
        let mut trailing = Vec::new();
        for word in size.map(split_words).unwrap_or_default() {
            let is_size = matches!(
                word.to_ascii_lowercase().as_str(),
                "auto" | "cover" | "contain"
            ) || parse_length(word).is_some();
            if is_size && size_words.len() < 2 && trailing.is_empty() {
                size_words.push(word);
            } else {
                trailing.push(word);
            }
        }
        let mut image = None;
        let mut positions = Vec::new();
        let mut repeat = Vec::new();
        for word in split_words(place).into_iter().chain(trailing) {
            let lower = word.to_ascii_lowercase();
            if image.is_none()
                && let Some(parsed) = parse_layer_image(word)
            {
                image = Some(parsed);
            } else if matches!(
                lower.as_str(),
                "repeat" | "no-repeat" | "repeat-x" | "repeat-y"
            ) {
                repeat.push(word);
            } else if !mask
                && index + 1 == parts.len()
                && let Some(color) = parse_color(word)
            {
                background = color;
            } else if !matches!(
                (mask, lower.as_str()),
                (_, "border-box" | "padding-box" | "content-box")
                    | (false, "scroll" | "fixed" | "local")
                    | (true, "alpha" | "match-source" | "add")
            ) {
                positions.push(word);
            }
        }
        layers.images.push(image.flatten());
        layers.positions.push(if positions.is_empty() {
            (Length::px(0.0), Length::px(0.0))
        } else {
            parse_background_position(&positions.join(" "))?
        });
        layers.sizes.push(if size_words.is_empty() {
            BackgroundSize::Auto
        } else {
            parse_background_size(&size_words.join(" "))?
        });
        layers.repeats.push(if repeat.is_empty() {
            BackgroundRepeat { x: true, y: true }
        } else {
            parse_background_repeat(&repeat.join(" "))?
        });
    }
    Some((layers, background))
}

fn parse_background_size(value: &str) -> Option<BackgroundSize> {
    let value = value.trim().to_ascii_lowercase();
    match value.as_str() {
        "cover" => return Some(BackgroundSize::Cover),
        "contain" => return Some(BackgroundSize::Contain),
        "auto" | "auto auto" => return Some(BackgroundSize::Auto),
        _ => {}
    }
    let mut words = split_words(&value).into_iter();
    let parse = |word: &str| {
        if word == "auto" {
            Some(Length::Auto)
        } else {
            parse_length(word)
        }
    };
    let width = parse(words.next()?)?;
    let height = words.next().map(parse).unwrap_or(Some(Length::Auto))?;
    Some(BackgroundSize::Explicit(width, height))
}

// keywords become percentages; one value centers the other axis
pub(crate) fn parse_background_position(value: &str) -> Option<(Length, Length)> {
    let percent = Length::percent;
    let words = split_words(value.trim());
    if words.is_empty() || words.len() > 2 {
        return None;
    }
    let mut horizontal = None;
    let mut vertical = None;
    let mut loose = Vec::new();
    for word in &words {
        match word.to_ascii_lowercase().as_str() {
            "left" => horizontal = Some(percent(0.0)),
            "right" => horizontal = Some(percent(100.0)),
            "top" => vertical = Some(percent(0.0)),
            "bottom" => vertical = Some(percent(100.0)),
            "center" => loose.push(percent(50.0)),
            other => loose.push(parse_length(other)?),
        }
    }
    let mut loose = loose.into_iter();
    let horizontal = horizontal.or_else(|| loose.next()).unwrap_or(percent(50.0));
    let vertical = vertical.or_else(|| loose.next()).unwrap_or(percent(50.0));
    Some((horizontal, vertical))
}

fn parse_background_repeat(value: &str) -> Option<BackgroundRepeat> {
    let repeat = |x, y| Some(BackgroundRepeat { x, y });
    match value.trim().to_ascii_lowercase().as_str() {
        "repeat" | "repeat repeat" => repeat(true, true),
        "no-repeat" | "no-repeat no-repeat" => repeat(false, false),
        "repeat-x" | "repeat no-repeat" => repeat(true, false),
        "repeat-y" | "no-repeat repeat" => repeat(false, true),
        _ => None,
    }
}

// "16 / 9", "1.5" or "auto 4 / 3"; Some(None) clears a declared ratio
fn parse_aspect_ratio(value: &str) -> Option<Option<f32>> {
    let value = value.trim().to_ascii_lowercase();
    let ratio = value.trim_start_matches("auto").trim();
    if ratio.is_empty() {
        return (value == "auto").then_some(None);
    }
    let (width, height) = match ratio.split_once('/') {
        Some((width, height)) => (
            width.trim().parse::<f32>().ok()?,
            height.trim().parse::<f32>().ok()?,
        ),
        None => (ratio.parse::<f32>().ok()?, 1.0),
    };
    (width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0)
        .then_some(Some(width / height))
}

// flex-direction keywords
fn parse_flex_direction(value: &str) -> Option<FlexDirection> {
    Some(match value.trim().to_ascii_lowercase().as_str() {
        "row" => FlexDirection::Row,
        "row-reverse" => FlexDirection::RowReverse,
        "column" => FlexDirection::Column,
        "column-reverse" => FlexDirection::ColumnReverse,
        _ => return None,
    })
}

fn parse_flex_wrap(value: &str) -> Option<FlexWrap> {
    Some(match value.trim().to_ascii_lowercase().as_str() {
        "nowrap" => FlexWrap::NoWrap,
        "wrap" => FlexWrap::Wrap,
        "wrap-reverse" => FlexWrap::WrapReverse,
        _ => return None,
    })
}

// the last word of an alignment value, which drops prefixes such as `safe` and `unsafe`
fn last_keyword(value: &str) -> String {
    value
        .split_ascii_whitespace()
        .last()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

// align-items and align-self; auto and normal give None
fn parse_align(value: &str) -> Option<AlignItems> {
    Some(match last_keyword(value).as_str() {
        "flex-start" | "start" | "self-start" => AlignItems::FlexStart,
        "center" => AlignItems::Center,
        "flex-end" | "end" | "self-end" => AlignItems::FlexEnd,
        "baseline" => AlignItems::Baseline,
        "stretch" => AlignItems::Stretch,
        _ => return None,
    })
}

// the flex shorthand: none, auto, initial, or up to two numbers and a basis
fn parse_flex_shorthand(value: &str) -> Option<(f32, f32, Length)> {
    match value.trim().to_ascii_lowercase().as_str() {
        "none" => return Some((0.0, 0.0, Length::Auto)),
        "auto" => return Some((1.0, 1.0, Length::Auto)),
        "initial" => return Some((0.0, 1.0, Length::Auto)),
        _ => {}
    }
    let mut numbers = Vec::new();
    let mut basis = None;
    for word in split_words(value) {
        if let Some(number) = parse_number(word) {
            numbers.push(number);
        } else if word.eq_ignore_ascii_case("content") {
            basis = Some(Length::Auto);
        } else {
            basis = Some(parse_length(word)?);
        }
    }
    let grow = numbers.first().copied();
    let shrink = numbers.get(1).copied();
    if grow.is_none() && basis.is_none() {
        return None;
    }
    // a bare flex factor sets the basis to zero, so items share all the space
    let basis = basis.unwrap_or(if grow.is_some() {
        Length::px(0.0)
    } else {
        Length::Auto
    });
    Some((
        grow.unwrap_or(1.0).max(0.0),
        shrink.unwrap_or(1.0).max(0.0),
        basis,
    ))
}

fn default_display(name: &str) -> Display {
    match name {
        "#document" | "html" | "body" | "address" | "article" | "aside" | "blockquote" | "div"
        | "dl" | "dd" | "dt" | "details" | "summary" | "fieldset" | "figcaption" | "figure"
        | "footer" | "form" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "header" | "hgroup"
        | "hr" | "legend" | "main" | "menu" | "nav" | "ol" | "p" | "pre" | "search" | "section"
        | "ul" | "center" | "dialog" => Display::Block,
        "li" => Display::ListItem,
        "table" => Display::Table,
        "thead" => Display::TableHeaderGroup,
        "tbody" => Display::TableRowGroup,
        "tfoot" => Display::TableFooterGroup,
        "tr" => Display::TableRow,
        "td" | "th" => Display::TableCell,
        "caption" => Display::TableCaption,
        "col" => Display::TableColumn,
        "colgroup" => Display::TableColumnGroup,
        "head" | "link" | "meta" | "noscript" | "script" | "style" | "template" | "title" => {
            Display::None
        }
        _ => Display::Inline,
    }
}

// removes comments, leaving any comment-like text inside strings alone
// the text without its comments, and after each comment taken out, where it was in the text
// left and how many bytes all of them so far took
fn strip_comments(source: &str) -> (String, Vec<(usize, usize)>) {
    let mut output = String::with_capacity(source.len());
    let mut shifts = Vec::new();
    let mut characters = source.char_indices().peekable();
    let mut quote = None;
    while let Some((index, character)) = characters.next() {
        match quote {
            Some(expected) => {
                output.push(character);
                if character == '\\' {
                    if let Some((_, escaped)) = characters.next() {
                        output.push(escaped);
                    }
                } else if character == expected {
                    quote = None;
                }
            }
            None if character == '/' && source[index..].starts_with("/*") => {
                match source[index + 2..].find("*/") {
                    Some(end) => {
                        let resume = index + 2 + end + 2;
                        shifts.push((output.len(), resume - output.len()));
                        while characters.peek().is_some_and(|(next, _)| *next < resume) {
                            characters.next();
                        }
                    }
                    None => break,
                }
            }
            None => {
                if matches!(character, '"' | '\'') {
                    quote = Some(character);
                }
                output.push(character);
            }
        }
    }
    (output, shifts)
}

// moves the rules' places in comment-free text back to where they are in the text as written; a
// comment touching a selector stays outside it, and one touching a block's brace inside it
fn unshift_rules(rules: &mut [Rule], shifts: &[(usize, usize)]) {
    if shifts.is_empty() {
        return;
    }
    let shifted = |offset: usize, inclusive: bool| {
        let before = shifts.partition_point(|&(at, _)| at < offset || (inclusive && at == offset));
        offset + before.checked_sub(1).map_or(0, |last| shifts[last].1)
    };
    for rule in rules {
        rule.header = shifted(rule.header.start, true)..shifted(rule.header.end, false);
        rule.block = shifted(rule.block.start, false)..shifted(rule.block.end, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_style_stays_small_enough_to_keep_one_per_element() {
        assert!(std::mem::size_of::<Length>() <= 32);
        assert!(std::mem::size_of::<Style>() <= 2048);
    }

    #[test]
    fn clamp_min_and_max_lengths_resolve_through_their_kept_arguments() {
        let clamp = parse_length("clamp(10px, 50%, 30px)").expect("clamp parses");
        assert_eq!(clamp.resolve(100.0, 16.0), Some(30.0));
        assert_eq!(clamp.resolve(40.0, 16.0), Some(20.0));
        assert!(clamp.has_percent());
        assert_eq!(
            parse_length("min(10px, 2em)").and_then(|l| l.resolve(0.0, 4.0)),
            Some(8.0)
        );
        assert_eq!(
            parse_length("max(10px, 2em)").and_then(|l| l.resolve(0.0, 4.0)),
            Some(10.0)
        );
        assert_eq!(parse_length("clamp(10px,50%,30px)"), Some(clamp));
    }

    // an element placed under its ancestors, outermost first, in a fresh document
    fn placed(element: &Element, ancestors: &[&Element]) -> (Document, NodeId) {
        let mut document = Document::new();
        let mut parent = document.root();
        for element in ancestors.iter().copied().chain(std::iter::once(element)) {
            let node = document.adopt_element(element.clone());
            document
                .append_child(parent, node)
                .expect("an element fits under its parent");
            parent = node;
        }
        (document, parent)
    }

    fn context<'a>(placed: &'a (Document, NodeId), state: &'a StyleState) -> StyleContext<'a> {
        document_context(&placed.0, placed.1, state)
    }

    fn document_context<'a>(
        document: &'a Document,
        node: NodeId,
        state: &'a StyleState,
    ) -> StyleContext<'a> {
        StyleContext {
            document,
            node,
            pseudo: None,
            parent_font_size: 16.0,
            parent_color: Color::BLACK,
            parent_weight: FontWeight::NORMAL,
            parent_text: SharedText::default(),
            state,
        }
    }

    #[test]
    fn css_wide_keywords_take_the_parent_or_initial_value() {
        let stylesheet = Stylesheet::parse(
            "button { font: inherit; color: inherit; letter-spacing: 3px }
             button { letter-spacing: initial; text-align: unset }
             .reset { all: unset; cursor: pointer }",
        )
        .expect("stylesheet should parse");
        let parent_color = Color::opaque(1, 2, 3);
        let mut button = Element::new("button");
        let style = style_within(
            &stylesheet,
            &button,
            &[],
            12.0,
            parent_color,
            FontWeight::BOLD,
        );
        assert_eq!(style.font_size, Length::px(12.0));
        assert_eq!(style.font_family, InheritedText::default().family);
        assert_eq!(style.font_weight, FontWeight::BOLD);
        assert_eq!(style.color, parent_color);
        assert_eq!(
            style.letter_spacing,
            Style::default_for(
                "",
                16.0,
                Color::BLACK,
                FontWeight::NORMAL,
                InheritedText::default()
            )
            .letter_spacing
        );
        assert_eq!(style.display, Display::InlineBlock);

        button
            .attrs
            .insert("class".to_string(), "reset".to_string());
        let style = style_within(
            &stylesheet,
            &button,
            &[],
            12.0,
            parent_color,
            FontWeight::BOLD,
        );
        assert_eq!(style.display, Display::Inline);
        assert_eq!(style.font_size, Length::px(12.0));
        assert_eq!(style.color, parent_color);
        assert_eq!(style.cursor, Cursor::Pointer);
        assert_eq!(style.border, [BorderSide::INITIAL; 4]);
    }

    #[test]
    fn inherit_copies_a_non_inherited_property_from_the_parent() {
        let stylesheet = Stylesheet::parse(
            "nav { border-radius: 9px; border: 2px solid #0f0; padding: 4px; display: flex }
             i { border-radius: inherit; border-color: inherit; padding: inherit; display: initial }
             b { padding: 3px; padding: unset }",
        )
        .expect("stylesheet should parse");
        let nav = Element::new("nav");
        let style = style_within(
            &stylesheet,
            &Element::new("i"),
            &[&nav],
            16.0,
            Color::BLACK,
            FontWeight::NORMAL,
        );
        assert_eq!(style.border_radius[0].0, Length::px(9.0));
        assert_eq!(style.border[0].color, Some(Color::opaque(0, 255, 0)));
        assert_eq!(style.border[0].width, BorderSide::INITIAL.width);
        assert_eq!(style.padding.left, Length::px(4.0));
        assert_eq!(style.display, Display::Inline);
        let style = style_within(
            &stylesheet,
            &Element::new("b"),
            &[&nav],
            16.0,
            Color::BLACK,
            FontWeight::NORMAL,
        );
        assert_eq!(style.padding.left, Length::px(0.0));
    }

    fn style_within(
        stylesheet: &Stylesheet,
        element: &Element,
        ancestors: &[&Element],
        parent_font_size: f32,
        parent_color: Color,
        parent_weight: FontWeight,
    ) -> Style {
        let placed = placed(element, ancestors);
        stylesheet.style_for(StyleContext {
            parent_font_size,
            parent_color,
            parent_weight,
            ..context(&placed, &StyleState::default())
        })
    }

    #[test]
    fn font_variation_settings_and_font_face_weight_ranges() {
        let stylesheet = Stylesheet::parse(
            "@font-face { font-family: Ranged; src: url(a.woff2); font-weight: 700 200 }
             @font-face { font-family: Open; src: url(a.woff2) }
             @font-face { font-family: Auto; src: url(a.woff2); font-weight: auto }
             p { font-variation-settings: 'wght' 650; font-optical-sizing: none }
             em { font-variation-settings: 'wght' 650; font-optical-sizing: none; font: 12px mono }",
        )
        .expect("stylesheet should parse");
        let weights = stylesheet
            .font_faces()
            .iter()
            .map(|face| face.weights)
            .collect::<Vec<_>>();
        assert_eq!(weights, vec![Some((200, 700)), None, None]);
        let style = |tag: &str| {
            style_within(
                &stylesheet,
                &Element::new(tag),
                &[],
                16.0,
                Color::BLACK,
                FontWeight::NORMAL,
            )
        };
        let paragraph = style("p");
        assert_eq!(
            paragraph.font_variations,
            crate::font::parse_font_variations("\"wght\" 650").expect("settings")
        );
        assert!(!paragraph.optical_sizing);
        // the font shorthand resets both
        let emphasis = style("em");
        assert_eq!(
            emphasis.font_variations,
            crate::font::FontVariations::default()
        );
        assert!(emphasis.optical_sizing);
    }

    #[test]
    fn font_feature_properties_inherit_one_by_one_and_the_font_shorthand_resets_them() {
        let stylesheet = Stylesheet::parse(
            "p { font-variant-numeric: tabular-nums; font-variant-ligatures: none;
                 font-kerning: none; font-feature-settings: 'ss01' }
             em { font-variant-numeric: initial; font-feature-settings: 'tnum' 0, 'zero' }
             b { font: 12px mono; font-variant-numeric: oldstyle-nums }
             i { font-variant-numeric: tabular-nums tabular-nums; font-kerning: sideways }",
        )
        .expect("stylesheet should parse");
        let style = |tag: &str, parent: Option<&Style>| {
            let element = Element::new(tag);
            let placed = placed(&element, &[]);
            stylesheet.style_for(StyleContext {
                parent_text: parent.map_or_else(SharedText::default, |style| {
                    SharedText::of(&inherited_text(style))
                }),
                ..context(&placed, &StyleState::default())
            })
        };
        let paragraph = style("p", None);
        let expected = crate::font::FontFeatures {
            ligatures: crate::font::parse_variant_ligatures("none").expect("ligatures"),
            numeric: crate::font::parse_variant_numeric("tabular-nums").expect("numeric"),
            no_kerning: true,
            settings: crate::font::parse_feature_settings("\"ss01\" 1").expect("settings"),
        };
        assert_eq!(paragraph.font_features, expected);
        let emphasis = style("em", Some(&paragraph));
        assert_eq!(
            emphasis.font_features,
            crate::font::FontFeatures {
                numeric: 0,
                settings: crate::font::parse_feature_settings("'tnum' off, 'zero' on")
                    .expect("settings"),
                ..expected
            }
        );
        let bold = style("b", Some(&paragraph));
        assert_eq!(
            bold.font_features,
            crate::font::FontFeatures {
                numeric: crate::font::parse_variant_numeric("oldstyle-nums").expect("numeric"),
                ..crate::font::FontFeatures::default()
            }
        );
        // invalid values leave the inherited ones
        assert_eq!(style("i", Some(&paragraph)).font_features, expected);
    }

    #[test]
    fn control_parts_cascade_with_their_own_hover() {
        let stylesheet = Stylesheet::parse(
            "input::-webkit-slider-thumb { width: 14px; filter: drop-shadow(0 0 1px red) brightness(150%) }
             input:hover::-webkit-slider-thumb { filter: brightness(1.15) }
             div::-webkit-scrollbar-thumb { background: #111 }
             div::-webkit-scrollbar-thumb:hover { background: #575757 }
             div { scrollbar-color: #c33 #333; scrollbar-width: thin }
             div::-moz-progress-bar { width: 99px }",
        )
        .expect("stylesheet should parse");
        let slider = placed(&Element::new("input"), &[]);
        let thumb = |state: &StyleState| {
            stylesheet.style_for(StyleContext {
                pseudo: Some(PseudoElement::SliderThumb),
                ..context(&slider, state)
            })
        };
        let resting = thumb(&StyleState::default());
        assert_eq!(resting.width, Length::px(14.0));
        let filters = |style: &Style| {
            style
                .filter
                .expect("the thumb should be filtered")
                .filters()
                .to_vec()
        };
        assert_eq!(
            filters(&resting),
            crate::filter::parse("drop-shadow(0 0 1px red) brightness(150%)").unwrap()
        );
        let hovered = thumb(&StyleState {
            hovered: Some(slider.1),
            ..StyleState::default()
        });
        assert_eq!(
            filters(&hovered),
            crate::filter::parse("brightness(1.15)").unwrap()
        );

        let scroller = placed(&Element::new("div"), &[]);
        let part = |pseudo: PseudoElement, hovered_part: Option<PseudoElement>| {
            stylesheet.style_for(StyleContext {
                pseudo: Some(pseudo),
                ..context(
                    &scroller,
                    &StyleState {
                        hovered: Some(scroller.1),
                        hovered_part: hovered_part.map(|part| (scroller.1, part)),
                        ..StyleState::default()
                    },
                )
            })
        };
        let thumb = PseudoElement::ScrollbarThumb;
        assert_eq!(part(thumb, None).background, Color::opaque(17, 17, 17));
        // hovering the element, or another of its parts, leaves the thumb at rest
        assert_eq!(
            part(thumb, Some(PseudoElement::ScrollbarTrack)).background,
            Color::opaque(17, 17, 17)
        );
        assert_eq!(
            part(thumb, Some(thumb)).background,
            Color::opaque(87, 87, 87)
        );
        // other vendor parts stay unrendered rather than styling the scrollbar
        assert_eq!(part(PseudoElement::Scrollbar, None).width, Length::Auto);

        let style = stylesheet.style_for(context(&scroller, &StyleState::default()));
        assert_eq!(
            style.scrollbar_color,
            Some((Color::opaque(204, 51, 51), Color::opaque(51, 51, 51)))
        );
        assert_eq!(style.scrollbar_width, ScrollbarWidth::Thin);
        assert_eq!(style.filter, None);
        assert!(!stylesheet.styles_pseudo(PseudoElement::ScrollbarCorner));
        // the inherited thumb and track colors reach the children of a scroller
        let child = placed(&Element::new("p"), &[&Element::new("div")]);
        let inherited = stylesheet.style_for(StyleContext {
            parent_text: SharedText::of(&InheritedText {
                scrollbar_color: style.scrollbar_color,
                ..InheritedText::default()
            }),
            ..context(&child, &StyleState::default())
        });
        assert_eq!(inherited.scrollbar_color, style.scrollbar_color);
        assert_eq!(inherited.scrollbar_width, ScrollbarWidth::Auto);
    }

    #[test]
    fn parses_colors_and_lengths() {
        assert_eq!(Color::parse("#42d3b4"), Some(Color::opaque(66, 211, 180)));
        assert_eq!(Color::parse("#abc"), Some(Color::opaque(170, 187, 204)));
        assert_eq!(parse_length("2em"), Some(Length::em(2.0)));
        assert_eq!(parse_length("68%"), Some(Length::percent(68.0)));
        assert_eq!(
            parse_length("calc(100% - 20px)"),
            Some(Length::from_terms(LengthTerms {
                px: -20.0,
                percent: 100.0,
                ..LengthTerms::default()
            }))
        );
        assert_eq!(
            parse_length("calc(100% - 20px)")
                .expect("calc length should parse")
                .resolve(200.0, 16.0),
            Some(180.0)
        );
    }

    #[test]
    fn a_finished_animation_stops_reading_the_clock() {
        let stylesheet = Stylesheet::parse(
            "@keyframes view-in { from { opacity: 0 } to { opacity: 1 } } .view { animation: view-in 200ms ease-out }",
        )
        .expect("stylesheet should parse");
        let mut view = Element::new("div");
        view.attrs.insert("class".to_string(), "view".to_string());
        let reads_at = |clock: u64| {
            let before = clock_reads();
            stylesheet.style_for(context(
                &placed(&view, &[]),
                &StyleState {
                    clock,
                    ..StyleState::default()
                },
            ));
            clock_reads() != before
        };
        assert!(reads_at(100));
        assert!(!reads_at(5000));
    }

    #[test]
    fn animations_sample_keyframes_against_the_clock() {
        #[cfg_attr(debug_assertions, inline(never))]
        fn check_slide(bar: &Element) {
            let stylesheet = Stylesheet::parse(
                "@keyframes slide { from { width: 40px; background: #000000 } to { width: 240px; background: #ffffff } } .bar { animation: slide 1000ms linear infinite }",
            )
            .expect("stylesheet should parse");
            assert!(stylesheet.has_animations());
            let style_at = |clock: u64, reduced_motion: bool| {
                stylesheet.style_for(context(
                    &placed(bar, &[]),
                    &StyleState {
                        clock,
                        reduced_motion,
                        ..StyleState::default()
                    },
                ))
            };

            assert_eq!(style_at(0, false).width.resolve(0.0, 16.0), Some(40.0));
            assert_eq!(style_at(250, false).width.resolve(0.0, 16.0), Some(90.0));
            assert_eq!(
                style_at(500, false).background,
                Color::opaque(128, 128, 128)
            );
            // an infinite animation wraps, so the second cycle repeats the first
            assert_eq!(style_at(1250, false).width.resolve(0.0, 16.0), Some(90.0));
            // a motion preference stops the animation from applying at all
            assert_eq!(style_at(500, true).width, Length::Auto);
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn check_stepped(bar: &Element) {
            let stepped = Stylesheet::parse(
                "@keyframes fade { 0% { opacity: 1 } 100% { opacity: 0 } } .bar { animation: fade 800ms steps(2, end) infinite }",
            )
            .expect("stylesheet should parse");
            let opacity_at = |clock: u64| {
                stepped
                    .style_for(context(
                        &placed(bar, &[]),
                        &StyleState {
                            clock,
                            ..StyleState::default()
                        },
                    ))
                    .opacity
            };
            assert_eq!(opacity_at(100), 1.0);
            assert_eq!(opacity_at(500), 0.5);
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn check_once(bar: &Element) {
            let once = Stylesheet::parse(
                "@keyframes grow { from { width: 10px } to { width: 20px } } .bar { animation: grow 100ms linear }",
            )
            .expect("stylesheet should parse");
            let ended = once.style_for(context(
                &placed(bar, &[]),
                &StyleState {
                    clock: 5_000,
                    ..StyleState::default()
                },
            ));
            assert_eq!(ended.width.resolve(0.0, 16.0), Some(20.0));
        }

        let mut bar = Element::new("div");
        bar.attrs.insert("class".to_string(), "bar".to_string());
        check_slide(&bar);
        check_stepped(&bar);
        check_once(&bar);
    }

    #[test]
    fn animations_and_transitions_blend_translate_transforms() {
        #[cfg_attr(debug_assertions, inline(never))]
        fn check_slide(bar: &Element) {
            let stylesheet = Stylesheet::parse(
                "@keyframes slide { from { transform: translateX(0px) } to { transform: translateX(80px) } } .bar { animation: slide 1000ms linear infinite; transform: translate(0px, 0px) }",
            )
            .expect("stylesheet should parse");
            let translate_at = |clock: u64| {
                stylesheet
                    .style_for(context(
                        &placed(bar, &[]),
                        &StyleState {
                            clock,
                            ..StyleState::default()
                        },
                    ))
                    .translate
            };
            assert_eq!(translate_at(250), (Length::px(20.0), Length::px(0.0)));
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn check_drift(bar: &Element) {
            // percentages stay relative to the box and mixed units meet in calc()
            let stepped = Stylesheet::parse(
                "@keyframes drift { from { transform: translate(10%, 0px) } to { transform: translate(30%, 4em) } } .bar { animation: drift 1000ms linear infinite }",
            )
            .expect("stylesheet should parse")
            .style_for(context(
                &placed(bar, &[]),
                &StyleState {
                    clock: 500,
                    ..StyleState::default()
                },
            ));
            let (x, y) = stepped.translate;
            assert_eq!(x.resolve(200.0, 16.0), Some(40.0));
            assert_eq!(y.resolve(200.0, 16.0), Some(32.0));
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn check_transition() {
            let transitioned = Stylesheet::parse(
                ".card { transform: translate(0px, 0px); transition: transform 400ms linear } .card.lift { transform: translateY(-24px) }",
            )
            .expect("stylesheet should parse");
            let mut card = Element::new("div");
            card.attrs.insert("class".to_string(), "card".to_string());
            card.attrs.insert("id".to_string(), "hero".to_string());
            // a lone element lands on the same node in every fresh document
            let card_node = placed(&card, &[]).1;
            let mut style_at = |clock: u64, lifted: bool| {
                if lifted {
                    card.attrs
                        .insert("class".to_string(), "card lift".to_string());
                } else {
                    card.attrs.insert("class".to_string(), "card".to_string());
                }
                transitioned.style_for(context(
                    &placed(&card, &[]),
                    &StyleState {
                        clock,
                        transitions: Shared::new(BTreeMap::from([(
                            (card_node, AnimatableProperty::Transform),
                            TransitionState {
                                from: "translate(0px, 0px)".to_string(),
                                to: "translateY(-24px)".to_string(),
                                started: 0,
                                finishes: 400,
                                delay: 0,
                                duration: 400,
                                timing: Timing::Linear,
                            },
                        )])),
                        ..StyleState::default()
                    },
                ))
            };
            let (x, y) = style_at(100, true).translate;
            assert_eq!(x.resolve(100.0, 16.0), Some(0.0));
            assert_eq!(y.resolve(100.0, 16.0), Some(-6.0));
        }

        let mut bar = Element::new("div");
        bar.attrs.insert("class".to_string(), "bar".to_string());
        check_slide(&bar);
        check_drift(&bar);
        check_transition();
    }

    #[test]
    fn animations_report_when_their_output_next_changes() {
        let animation = |timing: Timing, iterations: Option<f32>| Animation {
            name: "blink".to_string(),
            duration: 1000,
            delay: 200,
            timing,
            iterations,
            alternate: false,
            reverse: false,
            fill_backwards: false,
            fill_forwards: false,
        };
        let stepped = animation(Timing::Steps(2, StepPosition::End), None);
        assert_eq!(stepped.next_change(50), Some(150), "waits out the delay");
        assert_eq!(stepped.next_change(200), Some(500));
        assert_eq!(stepped.next_change(950), Some(250));
        assert_eq!(stepped.next_change(1300), Some(400));
        assert_eq!(animation(Timing::Linear, None).next_change(600), Some(0));
        let once = animation(Timing::Steps(4, StepPosition::End), Some(1.0));
        assert_eq!(once.next_change(1100), Some(100));
        assert_eq!(
            once.next_change(1200),
            None,
            "a finished animation never changes"
        );
    }

    #[test]
    fn timing_functions_follow_their_curves_and_step_positions() {
        let close = |left: f32, right: f32| (left - right).abs() < 1e-3;
        assert!(
            close(Timing::EASE.apply(0.5), 0.8024),
            "{}",
            Timing::EASE.apply(0.5)
        );
        assert!(close(parse_timing("ease-in-out").unwrap().apply(0.5), 0.5));
        assert!(close(parse_timing("ease-in").unwrap().apply(0.25), 0.0935));
        assert!(close(
            parse_timing("cubic-bezier(0, 0, 1, 1)").unwrap().apply(0.3),
            0.3
        ));
        // y values outside the unit range overshoot, as back-out curves do
        assert!(
            parse_timing("cubic-bezier(0.3, 1.5, 0.6, 1)")
                .unwrap()
                .apply(0.6)
                > 1.0
        );
        assert!(parse_timing("cubic-bezier(1.5, 0, 0, 1)").is_none());
        let steps = |value: &str, progress: f32| parse_timing(value).unwrap().apply(progress);
        assert_eq!(steps("steps(4)", 0.3), 0.25);
        assert_eq!(steps("steps(4, jump-start)", 0.3), 0.5);
        assert_eq!(steps("steps(5, jump-none)", 0.3), 0.25);
        assert_eq!(steps("steps(3, jump-both)", 0.0), 0.25);
        assert_eq!(steps("step-end", 0.99), 0.0);
        assert_eq!(steps("step-start", 0.01), 1.0);
        assert!(parse_timing("steps(1, jump-none)").is_none());
    }

    #[test]
    fn transition_all_is_one_entry_that_covers_every_property() {
        let transitions = parse_transitions("all 200ms ease-out, opacity 1s 50ms steps(2)");
        let first = transitions[0].expect("all");
        assert_eq!(first.property, AnimatableProperty::All);
        assert!(
            first
                .property
                .expand()
                .any(|property| property == AnimatableProperty::Transform)
        );
        assert!(first.property.expand().count() > 30);
        let second = transitions[1].expect("opacity");
        assert_eq!(
            (second.property, second.duration, second.delay),
            (AnimatableProperty::Opacity, 1000, 50)
        );
        assert_eq!(second.timing, Timing::Steps(2, StepPosition::End));
        // a shorthand entry without a property name applies to all of them
        assert_eq!(
            parse_transitions("300ms")[0].expect("bare").property,
            AnimatableProperty::All
        );
    }

    #[test]
    fn parses_radius_opacity_shadow_and_gradient_declarations() {
        let stylesheet = Stylesheet::parse(
            ".card { border-radius: 18px 8px; opacity: 0.4; box-shadow: 0 10px 30px #00000080; background: linear-gradient(90deg, #ff0000 0%, #0000ff 100%); }",
        )
        .expect("stylesheet should parse");
        let mut card = Element::new("div");
        card.attrs.insert("class".to_string(), "card".to_string());
        let style = stylesheet.style_for(context(&placed(&card, &[]), &StyleState::default()));
        assert_eq!(style.border_radius[0].0.resolve(0.0, 16.0), Some(18.0));
        assert_eq!(style.border_radius[1].1.resolve(0.0, 16.0), Some(8.0));
        assert_eq!(style.opacity, 0.4);
        let shadow = style.shadows.expect("shadow should parse").shadows()[0];
        assert_eq!(shadow.offset_x.resolve(0.0, 16.0), Some(0.0));
        assert_eq!(shadow.offset_y.resolve(0.0, 16.0), Some(10.0));
        assert_eq!(shadow.blur.resolve(0.0, 16.0), Some(30.0));
        assert_eq!(shadow.color.alpha, 128);
        let layers = style.layers();
        let [
            BackgroundLayer {
                image: LayerImage::Gradient(gradient),
                ..
            },
        ] = layers.as_slice()
        else {
            panic!("one gradient layer, got {layers:?}");
        };
        assert_eq!(gradient.kind, GradientKind::Linear(90.0));
        assert_eq!(
            gradient.stops,
            [
                GradientStop {
                    color: Color::opaque(255, 0, 0),
                    position: Some(Length::percent(0.0)),
                },
                GradientStop {
                    color: Color::opaque(0, 0, 255),
                    position: Some(Length::percent(100.0)),
                },
            ]
        );

        let none = Stylesheet::parse(".card { box-shadow: none; background: #101010; }")
            .expect("stylesheet should parse")
            .style_for(context(&placed(&card, &[]), &StyleState::default()));
        assert!(none.shadows.is_none());
        assert!(none.layers().is_empty());
        assert_eq!(none.background, Color::opaque(16, 16, 16));
    }

    #[test]
    fn background_layers_cycle_their_longhands_and_parse_every_gradient_form() {
        let stylesheet = Stylesheet::parse(concat!(
            ".arrow { background-image: linear-gradient(45deg, transparent 50%, #aaa 50%), linear-gradient(135deg, #aaa 50%, transparent 50%); background-position: calc(100% - 12px) 9px, calc(100% - 8px) 9px; background-size: 4px 4px; background-repeat: no-repeat; }",
            ".track { background: repeating-linear-gradient(to right, red 0 1px, transparent 1px 25%) 7px 0 / calc(100% - 13px) 100% no-repeat, linear-gradient(blue, blue) 0 0 / 50% 100% no-repeat, #101010; }",
            ".dot { background: radial-gradient(circle at 50% 30%, #ff8a80, #d42d20 60%, #8c140b); }",
            ".nav { background: linear-gradient(to bottom, #828282 0%, #535353 4%, #3d3d3d 50%, #222222 51%, #1b1b1b 92%, #101010 100%); }",
            ".gloss { background: radial-gradient(ellipse 95% 100% at 50% 0%, #000 50%, transparent 82%), url(x.png) center; }",
            ".cleared { background-color: red; background: none; }",
            ".single { background: linear-gradient(red); }",
            ".masked { mask: url(x.png) center / contain no-repeat alpha, linear-gradient(#000, transparent) add; }",
            ".tinted { mask: linear-gradient(red, blue) red; }",
            ".prefixed { -webkit-mask-image: linear-gradient(#000, transparent); -webkit-mask-size: 4px; }",
        ))
        .expect("stylesheet should parse");
        let style = |class: &str| {
            let mut element = Element::new("div");
            element.attrs.insert("class".to_string(), class.to_string());
            stylesheet.style_for(context(&placed(&element, &[]), &StyleState::default()))
        };
        let gradient = |layer: &BackgroundLayer| match &layer.image {
            LayerImage::Gradient(gradient) => gradient.clone(),
            other => panic!("expected a gradient, got {other:?}"),
        };
        let px = |length: Length| length.resolve(100.0, 16.0);

        let arrow = style("arrow").layers();
        assert_eq!(arrow.len(), 2);
        assert_eq!(gradient(&arrow[0]).kind, GradientKind::Linear(45.0));
        assert_eq!(gradient(&arrow[1]).kind, GradientKind::Linear(135.0));
        assert_eq!(px(arrow[1].position.0), Some(92.0));
        assert_eq!(
            arrow[1].size,
            BackgroundSize::Explicit(Length::px(4.0), Length::px(4.0)),
            "a shorter longhand list cycles"
        );
        assert_eq!(arrow[1].repeat, BackgroundRepeat { x: false, y: false });

        let track = style("track");
        assert_eq!(track.background, Color::opaque(16, 16, 16));
        let track = track.layers();
        let stripes = gradient(&track[0]);
        assert!(stripes.repeating);
        assert_eq!(stripes.stops.len(), 4, "two positions make two stops");
        assert_eq!(px(track[0].position.0), Some(7.0));
        assert_eq!(
            track[1].size,
            BackgroundSize::Explicit(Length::percent(50.0), Length::percent(100.0))
        );

        let dot = gradient(&style("dot").layers()[0]);
        assert_eq!(
            dot.kind,
            GradientKind::Radial(Box::new(Radial {
                circle: true,
                size: RadialSize::FarthestCorner,
                center: (Length::percent(50.0), Length::percent(30.0)),
            }))
        );
        assert_eq!(dot.stops[0].position, None);
        assert_eq!(gradient(&style("nav").layers()[0]).stops.len(), 6);

        let gloss = style("gloss").layers();
        assert_eq!(
            gradient(&gloss[0]).kind,
            GradientKind::Radial(Box::new(Radial {
                circle: false,
                size: RadialSize::Explicit(Length::percent(95.0), Length::percent(100.0)),
                center: (Length::percent(50.0), Length::percent(0.0)),
            }))
        );
        assert!(matches!(gloss[1].image, LayerImage::Url(_)));
        assert_eq!(px(gloss[1].position.0), Some(50.0));

        let cleared = style("cleared");
        assert_eq!(cleared.background, Color::transparent());
        assert!(cleared.layers().is_empty());
        assert!(
            style("single").layers().is_empty(),
            "a gradient with one stop is invalid"
        );

        let masked = style("masked");
        assert!(masked.layers().is_empty(), "a mask is not a background");
        let masked = masked.mask_layers();
        assert_eq!(masked.len(), 2);
        assert!(matches!(masked[0].image, LayerImage::Url(_)));
        assert_eq!(masked[0].size, BackgroundSize::Contain);
        assert_eq!(masked[0].repeat, BackgroundRepeat { x: false, y: false });
        assert!(
            style("tinted").mask_layers().is_empty(),
            "a mask takes no color"
        );
        let prefixed = style("prefixed").mask_layers();
        assert_eq!(
            prefixed[0].size,
            BackgroundSize::Explicit(Length::px(4.0), Length::Auto)
        );
    }

    #[test]
    fn resolves_root_relative_viewport_and_function_lengths() {
        let _environment = use_layout_environment(LayoutEnvironment {
            viewport: crate::layout::Size {
                width: 1000.0,
                height: 500.0,
            },
            root_font_size: 20.0,
        });
        let resolve = |source: &str| {
            parse_length(source)
                .unwrap_or_else(|| panic!("{source} should parse"))
                .resolve(400.0, 16.0)
        };
        assert_eq!(resolve("1.5rem"), Some(30.0));
        assert_eq!(resolve("2em"), Some(32.0));
        assert_eq!(resolve("10vw"), Some(100.0));
        assert_eq!(resolve("10vh"), Some(50.0));
        assert_eq!(resolve("10vmin"), Some(50.0));
        assert_eq!(resolve("10vmax"), Some(100.0));
        assert_eq!(resolve("50%"), Some(200.0));
        assert_eq!(resolve("clamp(10px, 5vw, 40px)"), Some(40.0));
        assert_eq!(resolve("clamp(10px, 1vw, 40px)"), Some(10.0));
        assert_eq!(resolve("min(30px, 2rem)"), Some(30.0));
        assert_eq!(resolve("max(30px, 2rem)"), Some(40.0));
        // minifiers drop the calc() around sums inside math functions
        assert_eq!(resolve("min(560px,100vw - 48px)"), Some(560.0));
        assert_eq!(resolve("max(10px,50% - 2rem * 2)"), Some(120.0));
        assert_eq!(resolve("calc(2rem + 5%)"), Some(60.0));
        assert_eq!(parse_length("3quirks"), None);
    }

    #[test]
    fn functions_with_spaces_stay_whole_in_gap_edges_and_shadows() {
        let mut style = Style::default_for(
            "div",
            16.0,
            Color::BLACK,
            FontWeight::NORMAL,
            InheritedText::default(),
        );
        apply_declaration(&mut style, "gap", "clamp(3rem, 7vw, 8rem) 2px");
        assert_eq!(
            style.row_gap,
            parse_length("clamp(3rem, 7vw, 8rem)").unwrap()
        );
        assert_eq!(style.gap, Length::px(2.0));
        apply_declaration(&mut style, "padding", "clamp(3rem, 8vh, 7rem) 0");
        assert_eq!(
            style.padding.top,
            parse_length("clamp(3rem, 8vh, 7rem)").unwrap()
        );
        assert_eq!(style.padding.left, Length::px(0.0));
        apply_declaration(&mut style, "margin", "min(1rem, 2vw) auto");
        assert_eq!(style.margin.top, parse_length("min(1rem, 2vw)").unwrap());
        apply_declaration(&mut style, "box-shadow", "0 4px 12px rgba(0, 0, 0, 0.5)");
        let shadow = style
            .shadows
            .expect("a shadow with an rgba color should parse")
            .shadows()[0];
        assert_eq!((shadow.blur, shadow.color.alpha), (Length::px(12.0), 128));
        apply_declaration(&mut style, "color", "#00ff00");
        apply_declaration(
            &mut style,
            "box-shadow",
            "inset 0 1px 0 rgba(255, 255, 255, 0.1), 0 2px 8px",
        );
        let shadows = style.shadows.expect("a shadow list should parse").shadows();
        assert_eq!(shadows.len(), 2);
        assert!(shadows[0].inset && !shadows[1].inset);
        assert_eq!(shadows[0].color.alpha, 26);
        assert_eq!(shadows[1].color, Color::opaque(0, 255, 0));
        apply_declaration(&mut style, "box-shadow", "0 1px red blue");
        assert_eq!(style.shadows.map(|list| list.shadows().len()), Some(2));
    }

    #[test]
    fn selector_specificity_controls_the_cascade() {
        let stylesheet = Stylesheet::parse(
            "p { color: red; } .accent { color: blue; } #hero { color: #42d3b4; }",
        )
        .expect("stylesheet should parse");
        let mut element = Element::new("p");
        element
            .attrs
            .insert("class".to_string(), "accent".to_string());
        element.attrs.insert("id".to_string(), "hero".to_string());
        assert_eq!(
            style_within(
                &stylesheet,
                &element,
                &[],
                16.0,
                Color::BLACK,
                FontWeight::NORMAL
            )
            .color,
            Color::opaque(66, 211, 180)
        );
    }

    #[test]
    fn inherits_custom_properties_and_resolves_fallbacks() {
        let document = Document::parse_markup(
            "<div id='theme' style='--Accent: #00ff00'><div id='card' style='background: var(--Accent); color: var(--blank, #ff0000) var(--missing, #0000ff); padding: var(--gap, 4px); --gap: 8px; --blank: ; --loop: var(--loop, #123456)'></div></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse("").expect("stylesheet should parse");
        let mut state = StyleState::default();
        stylesheet.populate_custom_properties(&document, &mut state);
        let card = document.find_element_by_id("card").expect("card exists");
        let style = stylesheet.style_for(document_context(&document, card, &state));
        assert_eq!(style.background, Color::opaque(0, 255, 0));
        assert_eq!(style.color, Color::opaque(0, 0, 255));
        assert_eq!(style.padding, Edges::all(Length::px(8.0)));
        assert_eq!(
            resolve_custom_value(
                "var(--loop, #abcdef)",
                state.custom_properties.get(&card).expect("card variables")
            )
            .as_deref(),
            Some("#123456")
        );
    }

    #[test]
    fn matches_root_and_resolves_calc_using_custom_properties() {
        let document = Document::parse_markup("<html><div id='card'></div></html>")
            .expect("document should parse");
        let stylesheet = Stylesheet::parse(
            ":root { --accent: #00ff00; } #card { width: calc(100% - 20px); color: var(--accent); }",
        )
        .expect("stylesheet should parse");
        let mut state = StyleState::default();
        stylesheet.populate_custom_properties(&document, &mut state);
        let card = document.find_element_by_id("card").expect("card exists");
        let style = stylesheet.style_for(document_context(&document, card, &state));
        assert_eq!(style.width.resolve(100.0, 16.0), Some(80.0));
        assert_eq!(style.color, Color::opaque(0, 255, 0));
    }

    #[test]
    fn parses_four_edge_shorthand() {
        let edges = parse_edges("1px 2px 3px 4px");
        assert_eq!(edges.top, Length::px(1.0));
        assert_eq!(edges.right, Length::px(2.0));
        assert_eq!(edges.bottom, Length::px(3.0));
        assert_eq!(edges.left, Length::px(4.0));
    }

    #[test]
    fn parses_core_flex_properties() {
        let stylesheet = Stylesheet::parse(
            ".row { display: flex; flex-direction: column; justify-content: center; align-items: flex-end; gap: 12px; flex-grow: 2; }",
        )
        .expect("stylesheet should parse");
        let element = Element::new("div");
        let style = style_within(
            &stylesheet,
            &element,
            &[],
            16.0,
            Color::BLACK,
            FontWeight::NORMAL,
        );
        assert_eq!(style.display, Display::Block);
        let mut element = Element::new("div");
        element.attrs.insert("class".to_string(), "row".to_string());
        let style = style_within(
            &stylesheet,
            &element,
            &[],
            16.0,
            Color::BLACK,
            FontWeight::NORMAL,
        );
        assert_eq!(style.display, Display::Flex);
        assert_eq!(style.flex_direction, FlexDirection::Column);
        assert_eq!(style.justify_content, JustifyContent::Center);
        assert_eq!(style.align_items, AlignItems::FlexEnd);
        assert_eq!(style.gap, Length::px(12.0));
        assert_eq!(style.flex_grow, 2.0);
    }

    #[test]
    fn parses_position_and_overflow_properties() {
        #[cfg_attr(debug_assertions, inline(never))]
        fn check_overlay() {
            let stylesheet = Stylesheet::parse(
                ".overlay { position: absolute; z-index: -2; inset: 10px 20px auto 30px; overflow: clip; }",
            )
            .expect("stylesheet should parse");
            let mut element = Element::new("div");
            element
                .attrs
                .insert("class".to_string(), "overlay".to_string());
            let style = style_within(
                &stylesheet,
                &element,
                &[],
                16.0,
                Color::BLACK,
                FontWeight::NORMAL,
            );
            assert_eq!(style.position, Position::Absolute);
            assert_eq!(style.z_index, Some(-2));
            assert_eq!(style.inset.top, Length::px(10.0));
            assert_eq!(style.inset.right, Length::px(20.0));
            assert_eq!(style.inset.bottom, Length::Auto);
            assert_eq!(style.inset.left, Length::px(30.0));
            assert_eq!(style.overflow, Overflow::Clip);
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn check_auto_scroll() {
            let auto = Stylesheet::parse(".scroll { overflow: auto; }")
                .expect("auto stylesheet should parse");
            let mut scroll = Element::new("div");
            scroll
                .attrs
                .insert("class".to_string(), "scroll".to_string());
            assert_eq!(
                style_within(&auto, &scroll, &[], 16.0, Color::BLACK, FontWeight::NORMAL).overflow,
                Overflow::Auto
            );
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn check_sticky() {
            let sticky = Stylesheet::parse(".sticky { position: sticky; top: 4px; }")
                .expect("sticky stylesheet should parse");
            let mut sticky_element = Element::new("div");
            sticky_element
                .attrs
                .insert("class".to_string(), "sticky".to_string());
            let sticky_style = style_within(
                &sticky,
                &sticky_element,
                &[],
                16.0,
                Color::BLACK,
                FontWeight::NORMAL,
            );
            assert_eq!(sticky_style.position, Position::Sticky);
            assert_eq!(sticky_style.inset.top, Length::px(4.0));
        }

        check_overlay();
        check_auto_scroll();
        check_sticky();
    }

    #[test]
    fn parses_core_grid_tracks() {
        let stylesheet = Stylesheet::parse(
            ".grid { display: grid; grid-template-columns: repeat(2, 1fr); grid-template-rows: 48px auto; gap: 12px; }",
        )
        .expect("stylesheet should parse");
        let mut element = Element::new("div");
        element
            .attrs
            .insert("class".to_string(), "grid".to_string());
        let style = style_within(
            &stylesheet,
            &element,
            &[],
            16.0,
            Color::BLACK,
            FontWeight::NORMAL,
        );
        assert_eq!(style.display, Display::Grid);
        let columns = style.grid_template_columns.list();
        assert_eq!(columns.tracks.len(), 2);
        assert_eq!(columns.tracks[0].max, crate::grid::Breadth::Fr(1.0));
        let rows = style.grid_template_rows.list();
        assert_eq!(rows.tracks.len(), 2);
        assert_eq!(
            rows.tracks[0].max,
            crate::grid::Breadth::Length(Length::px(48.0))
        );
        assert_eq!(style.gap, Length::px(12.0));
    }

    #[test]
    fn matches_descendant_and_child_selector_relationships() {
        let stylesheet =
            Stylesheet::parse(".shell .card { color: red; } .shell > .direct { color: blue; }")
                .expect("stylesheet should parse");
        let mut shell = Element::new("main");
        shell.attrs.insert("class".to_string(), "shell".to_string());
        let mut card = Element::new("section");
        card.attrs.insert("class".to_string(), "card".to_string());
        let mut direct = Element::new("p");
        direct
            .attrs
            .insert("class".to_string(), "direct".to_string());
        let card_style = style_within(
            &stylesheet,
            &card,
            &[&shell],
            16.0,
            Color::BLACK,
            FontWeight::NORMAL,
        );
        let direct_style = style_within(
            &stylesheet,
            &direct,
            &[&shell],
            16.0,
            Color::BLACK,
            FontWeight::NORMAL,
        );
        assert_eq!(card_style.color, Color::opaque(255, 0, 0));
        assert_eq!(direct_style.color, Color::opaque(0, 0, 255));
    }

    #[test]
    fn matches_selector_lists_and_not_with_argument_specificity() {
        let stylesheet = Stylesheet::parse(
            ".card, .panel { color: red; } .card:not(.muted) { color: blue; } .panel:not(.active, [aria-hidden='true']) { background: green; }",
        )
        .expect("selector list should parse");
        let mut card = Element::new("div");
        card.attrs.insert("class".to_string(), "card".to_string());
        let card_style = style_within(
            &stylesheet,
            &card,
            &[],
            16.0,
            Color::BLACK,
            FontWeight::NORMAL,
        );
        assert_eq!(card_style.color, Color::opaque(0, 0, 255));

        let mut muted = Element::new("div");
        muted
            .attrs
            .insert("class".to_string(), "card muted".to_string());
        let muted_style = style_within(
            &stylesheet,
            &muted,
            &[],
            16.0,
            Color::BLACK,
            FontWeight::NORMAL,
        );
        assert_eq!(muted_style.color, Color::opaque(255, 0, 0));

        let mut panel = Element::new("section");
        panel.attrs.insert("class".to_string(), "panel".to_string());
        let panel_style = style_within(
            &stylesheet,
            &panel,
            &[],
            16.0,
            Color::BLACK,
            FontWeight::NORMAL,
        );
        assert_eq!(panel_style.background, Color::opaque(0, 128, 0));

        let selectors = Selector::parse_list("[data-label='a,b'], .card:not(.muted)")
            .expect("nested selector commas should stay inside their arguments");
        assert_eq!(selectors.len(), 2);
        assert!(Selector::parse_list(".card,").is_err());
        assert!(Stylesheet::parse(".card, { color: red; }").is_err());
    }

    #[test]
    fn recovering_parse_keeps_valid_rules_and_reports_the_rest() {
        let (stylesheet, dropped) = Stylesheet::parse_recovering(
            r#"p::nonsense { color: red; } .card { color: red; } @supports (display: grid) { p { color: red } } @supports (display: contents) { p { color: blue } } p { color: } @font-palette-values --x { } .last { color: blue; }"#,
        );
        assert_eq!(
            stylesheet
                .rules
                .iter()
                .map(|rule| rule.declarations.len())
                .collect::<Vec<_>>(),
            vec![1, 1, 1]
        );
        assert_eq!(dropped.len(), 3);
        assert!(dropped[0].starts_with("p::nonsense"));
        assert!(dropped[1].contains("invalid declaration: color:"));
        assert!(dropped[2].starts_with("unsupported at-rule: @font-palette-values"));
        assert!(Stylesheet::parse("p::nonsense { color: red; }").is_err());
        assert!(Stylesheet::parse("p::first-line { color: red; }").is_ok());
        assert!(Stylesheet::parse("body::before { content: \"\"; }").is_ok());
    }

    #[test]
    fn matches_sibling_combinators_and_structural_pseudo_classes() {
        let stylesheet = Stylesheet::parse(
            "p + p { color: red; } h1~p { background-color: green; } li+li:last-child { outline-width: 2px; } li:first-child { color: blue; } li:last-child { color: yellow; } li:nth-child(2n) { border-width: 3px; }",
        )
        .expect("stylesheet should parse");
        let document = Document::parse_markup(
            "<ul><li></li><li></li><li></li></ul><section><h1></h1> <p></p><p></p></section>",
        )
        .expect("document should parse");
        let state = StyleState::default();
        let nodes = |selector: &str| {
            document
                .find_elements_by_selector(selector)
                .expect("selector parses")
        };
        let style = |node: NodeId| stylesheet.style_for(document_context(&document, node, &state));

        let paragraphs = nodes("p");
        let first_paragraph = style(paragraphs[0]);
        assert_eq!(first_paragraph.color, Color::BLACK);
        assert_eq!(first_paragraph.background, Color::opaque(0, 128, 0));
        let second_paragraph = style(paragraphs[1]);
        assert_eq!(second_paragraph.color, Color::opaque(255, 0, 0));
        assert_eq!(second_paragraph.background, Color::opaque(0, 128, 0));

        let items = nodes("li");
        assert_eq!(style(items[0]).color, Color::opaque(0, 0, 255));
        assert_eq!(style(items[2]).color, Color::opaque(255, 255, 0));
        assert_eq!(style(items[1]).border[0].width, 3.0);
        assert_eq!(style(items[0]).border[0].width, 3.0);
        assert_eq!(style(items[0]).border[0].used_width(), 0.0);
        assert_eq!(style(items[2]).outline.side.width, 2.0);
        assert_eq!(style(items[0]).outline.side.width, 3.0);
    }

    #[test]
    fn media_queries_read_host_color_scheme_and_motion_preferences() {
        let stylesheet = Stylesheet::parse(
            "@media (prefers-color-scheme: dark) { p { color: red; } } @media (prefers-reduced-motion: reduce) { p { background-color: green; } }",
        )
        .expect("stylesheet should parse");
        let paragraph = Element::new("p");
        let style_with =
            |state: &StyleState| stylesheet.style_for(context(&placed(&paragraph, &[]), state));

        let light = StyleState::default();
        assert_eq!(style_with(&light).color, Color::BLACK);
        let dark = StyleState {
            color_scheme: ColorScheme::Dark,
            ..StyleState::default()
        };
        assert_eq!(style_with(&dark).color, Color::opaque(255, 0, 0));
        let still = StyleState {
            reduced_motion: true,
            ..StyleState::default()
        };
        assert_eq!(style_with(&still).background, Color::opaque(0, 128, 0));
    }

    #[test]
    fn matches_dynamic_pseudo_classes_from_style_state() {
        let stylesheet = Stylesheet::parse(
            "button:hover { color: red; } button:disabled { color: yellow; } button:enabled { background-color: green; } input:checked { color: blue; } input:disabled { color: yellow; }",
        )
        .expect("stylesheet should parse");
        let document = Document::parse_markup(
            "<button id='hovered'></button><input id='box' type='checkbox' checked><button id='off'></button>",
        )
        .expect("document should parse");
        let id = |value: &str| document.find_element_by_id(value).expect("element exists");
        let (button, input, disabled_button) = (id("hovered"), id("box"), id("off"));
        let mut state = StyleState {
            hovered: Some(button),
            ..StyleState::default()
        };
        state.disabled.make_mut().insert(disabled_button);
        let style = |node: NodeId, state: &StyleState| {
            stylesheet.style_for(document_context(&document, node, state))
        };
        assert_eq!(style(button, &state).color, Color::opaque(255, 0, 0));
        assert_eq!(style(input, &state).color, Color::opaque(0, 0, 255));
        assert_eq!(
            style(disabled_button, &state).color,
            Color::opaque(255, 255, 0)
        );
        assert_eq!(style(button, &state).background, Color::opaque(0, 128, 0));
        state.unchecked.make_mut().insert(input);
        assert_eq!(style(input, &state).color, Color::BLACK);
    }

    #[test]
    fn matches_attribute_selectors() {
        let stylesheet = Stylesheet::parse(
            "[data-check] { color: red; } [data-check='module'] { background-color: blue; }",
        )
        .expect("attribute selectors should parse");
        let mut element = Element::new("p");
        element
            .attrs
            .insert("data-check".to_string(), "module".to_string());
        let style = style_within(
            &stylesheet,
            &element,
            &[],
            16.0,
            Color::BLACK,
            FontWeight::NORMAL,
        );
        assert_eq!(style.color, Color::opaque(255, 0, 0));
        assert_eq!(style.background, Color::opaque(0, 0, 255));
    }

    #[test]
    fn rules_know_where_their_selector_and_block_were_written() {
        let text = "/* a } */ p , em { color: red /* x */ }\n@media (min-width: 1px) { /*b*/ .x{margin:0} }\n.y { & .z { top: 0 } left: 0 }";
        let sheet = Stylesheet::parse(text).expect("the sheet should parse");
        let spans: Vec<_> = sheet
            .rules
            .iter()
            .map(|rule| (&text[rule.header.clone()], &text[rule.block.clone()]))
            .collect();
        assert_eq!(
            spans,
            [
                ("p , em", " color: red /* x */ "),
                (".x", "margin:0"),
                (".y", " & .z { top: 0 } left: 0 "),
                ("& .z", " top: 0 "),
            ]
        );
    }

    #[test]
    fn parses_content_visibility_and_contain_intrinsic_size() {
        let sheet = Stylesheet::parse(
            r#"
            #vis { content-visibility: visible; contain-intrinsic-size: none; }
            #hid { content-visibility: hidden; contain-intrinsic-size: 320px 180px; }
            #auto { content-visibility: auto; contain-intrinsic-size: auto 500px; }
            #both { content-visibility: auto; contain-intrinsic-size: auto 240px auto none; }
            #logical { contain-intrinsic-inline-size: 120px; contain-intrinsic-block-size: auto 90px; }
            #bad { content-visibility: bogus; contain-intrinsic-size: auto; contain-intrinsic-width: -5px; contain-intrinsic-height: 50%; }
            "#,
        )
        .expect("stylesheet should parse");
        let doc = Document::parse_markup(
            "<div id='vis'></div><div id='hid'></div><div id='auto'></div><div id='both'></div><div id='logical'></div><div id='bad'></div>",
        )
        .expect("document should parse");
        let state = StyleState::default();
        let style = |id: &str| {
            let node = doc.find_element_by_id(id).expect("node exists");
            sheet.style_for(document_context(&doc, node, &state))
        };

        let vis = style("vis");
        assert_eq!(vis.content_visibility, ContentVisibility::Visible);
        assert_eq!(
            vis.contain_intrinsic_axes(),
            [ContainIntrinsic::default(); 2]
        );

        let hid = style("hid");
        assert_eq!(hid.content_visibility, ContentVisibility::Hidden);
        assert_eq!(
            hid.contain_intrinsic_axes(),
            [
                ContainIntrinsic {
                    auto: false,
                    length: Length::px(320.0),
                },
                ContainIntrinsic {
                    auto: false,
                    length: Length::px(180.0),
                },
            ]
        );

        let auto = style("auto");
        assert_eq!(auto.content_visibility, ContentVisibility::Auto);
        assert_eq!(
            auto.contain_intrinsic_axes(),
            [
                ContainIntrinsic {
                    auto: true,
                    length: Length::px(500.0),
                },
                ContainIntrinsic {
                    auto: true,
                    length: Length::px(500.0),
                },
            ]
        );

        let both = style("both");
        assert_eq!(
            both.contain_intrinsic_axes(),
            [
                ContainIntrinsic {
                    auto: true,
                    length: Length::px(240.0),
                },
                ContainIntrinsic {
                    auto: true,
                    length: Length::Auto,
                },
            ]
        );

        let logical = style("logical");
        assert_eq!(
            logical.contain_intrinsic_axes(),
            [
                ContainIntrinsic {
                    auto: false,
                    length: Length::px(120.0),
                },
                ContainIntrinsic {
                    auto: true,
                    length: Length::px(90.0),
                },
            ]
        );

        let bad = style("bad");
        assert_eq!(bad.content_visibility, ContentVisibility::Visible);
        assert_eq!(
            bad.contain_intrinsic_axes(),
            [ContainIntrinsic::default(); 2]
        );

        assert!(supports_declaration("content-visibility", "auto"));
        assert!(supports_declaration("content-visibility", "hidden"));
        assert!(!supports_declaration("content-visibility", "bogus"));
        assert!(supports_declaration("contain-intrinsic-size", "auto 500px"));
        assert!(supports_declaration(
            "contain-intrinsic-size",
            "300px auto none"
        ));
        assert!(supports_declaration(
            "contain-intrinsic-block-size",
            "auto 10em"
        ));
        assert!(!supports_declaration("contain-intrinsic-size", "auto"));
        assert!(!supports_declaration("contain-intrinsic-width", "-10px"));
        assert!(!supports_declaration("contain-intrinsic-height", "50%"));
    }

    #[test]
    fn slotted_selector_matching_specificity_and_context_cascade() {
        let mut doc = Document::parse_markup(
            "<x-card id='host'><span id='a' class='badge'>A</span><h2 id='hdr' slot='header'>H</h2><em id='em'>E</em></x-card>",
        )
        .expect("document should parse");
        let host = doc.find_element_by_id("host").expect("host");
        let span_a = doc.find_element_by_id("a").expect("a");
        let hdr = doc.find_element_by_id("hdr").expect("hdr");
        let em = doc.find_element_by_id("em").expect("em");

        let shadow = doc.attach_shadow(host, true).expect("shadow root");
        let style_el = doc.create_element("style");
        let shadow_css = doc.create_text(
            r#"
            ::slotted(span) { color: #ff0000; background-color: #111111; }
            ::slotted(.badge) { color: #00ff00; }
            slot[name="header"]::slotted(h2) { color: #0000ff; }
            slot[name="other"]::slotted(h2) { color: #ff00ff; }
            ::slotted(em) { color: #123456 !important; }
            ::slotted(span)::before { content: ">"; }
            "#,
        );
        doc.append_child(style_el, shadow_css).unwrap();
        doc.append_child(shadow, style_el).unwrap();
        let named_slot = doc.create_element("slot");
        doc.set_attribute(named_slot, "name", "header".to_string());
        let default_slot = doc.create_element("slot");
        doc.append_child(shadow, named_slot).unwrap();
        doc.append_child(shadow, default_slot).unwrap();

        // outer normal beats ::slotted() normal; ::slotted() !important beats outer !important
        let outer = Stylesheet::parse(
            "span { background-color: #222222; } em { color: #654321 !important; }",
        )
        .expect("outer sheet");
        let state = StyleState::default();
        let style_of = |node: NodeId| outer.style_for(document_context(&doc, node, &state));

        let a_style = style_of(span_a);
        assert_eq!(a_style.color, Color::opaque(0, 255, 0));
        assert_eq!(a_style.background, Color::opaque(0x22, 0x22, 0x22));
        assert_eq!(style_of(hdr).color, Color::opaque(0, 0, 255));
        assert_eq!(style_of(em).color, Color::opaque(0x12, 0x34, 0x56));
        assert_eq!(
            outer.generated_content_pair(&doc, span_a, &state),
            [Some(">".to_string()), None]
        );

        // nested slot forwarding across two shadow trees
        let inner_host = doc.create_element("x-inner");
        doc.append_child(shadow, inner_host).unwrap();
        let forwarded_slot = doc.create_element("slot");
        doc.set_attribute(forwarded_slot, "name", "fwd".to_string());
        doc.append_child(inner_host, forwarded_slot).unwrap();
        let inner_shadow = doc.attach_shadow(inner_host, true).expect("inner shadow");
        let inner_style = doc.create_element("style");
        let inner_css = doc.create_text("::slotted(.fwd-item) { color: #abcdef; }");
        doc.append_child(inner_style, inner_css).unwrap();
        doc.append_child(inner_shadow, inner_style).unwrap();
        let inner_slot = doc.create_element("slot");
        doc.append_child(inner_shadow, inner_slot).unwrap();
        let fwd_item = doc.create_element("p");
        doc.set_attribute(fwd_item, "slot", "fwd".to_string());
        doc.set_attribute(fwd_item, "class", "fwd-item".to_string());
        doc.append_child(host, fwd_item).unwrap();
        assert_eq!(
            outer
                .style_for(document_context(&doc, fwd_item, &state))
                .color,
            Color::opaque(0xab, 0xcd, 0xef)
        );

        // invalid ::slotted() forms are rejected
        for invalid in [
            "::slotted()",
            "::slotted(div span)",
            "::slotted(div > span)",
            "::slotted(div, span)",
            "::slotted(span) b",
            "::slotted(span::before)",
            "::slotted(span):hover",
        ] {
            assert!(
                Selector::parse(invalid).is_err(),
                "expected invalid selector: {invalid}"
            );
        }
    }

    #[test]
    fn part_selector_matching_exportparts_pseudo_classes_and_context_cascade() {
        let mut doc = Document::parse_markup("<x-outer id='outer'></x-outer>")
            .expect("document should parse");
        let outer_host = doc.find_element_by_id("outer").expect("outer host");
        let outer_shadow = doc.attach_shadow(outer_host, true).expect("outer shadow");

        let outer_style = doc.create_element("style");
        let outer_shadow_css = doc.create_text(
            r#"
            button { color: #111111; background-color: #222222 !important; }
            x-inner::part(inner-btn) { color: #333333; }
            "#,
        );
        doc.append_child(outer_style, outer_shadow_css).unwrap();
        doc.append_child(outer_shadow, outer_style).unwrap();

        let btn = doc.create_element("button");
        doc.set_attribute(btn, "part", "btn primary".to_string());
        doc.append_child(outer_shadow, btn).unwrap();

        let inner_host = doc.create_element("x-inner");
        doc.set_attribute(
            inner_host,
            "exportparts",
            "inner-btn: forwarded-btn, badge, tag: x-tag".to_string(),
        );
        doc.append_child(outer_shadow, inner_host).unwrap();

        let inner_shadow = doc.attach_shadow(inner_host, true).expect("inner shadow");
        let inner_style = doc.create_element("style");
        let inner_css = doc.create_text("button { color: #444444; }");
        doc.append_child(inner_style, inner_css).unwrap();
        doc.append_child(inner_shadow, inner_style).unwrap();

        let inner_btn = doc.create_element("button");
        doc.set_attribute(inner_btn, "part", "inner-btn badge".to_string());
        doc.append_child(inner_shadow, inner_btn).unwrap();

        let secret = doc.create_element("span");
        doc.set_attribute(secret, "part", "secret".to_string());
        doc.append_child(inner_shadow, secret).unwrap();

        let page_sheet = Stylesheet::parse(
            r#"
            x-outer { --brand: #778899; }
            x-outer::part(btn primary) { color: var(--brand); background-color: #999999 !important; }
            x-outer::part(btn missing) { color: #ff0000; }
            x-outer:hover::part(btn):focus { color: #00cc00; }
            x-outer::part(btn)::before { content: "["; }
            x-outer::part(forwarded-btn badge) { color: #aa5500; }
            x-outer::part(secret) { color: #ff0000; }
            "#,
        )
        .expect("page sheet should parse");

        let mut state = StyleState::default();
        page_sheet.populate_custom_properties(&doc, &mut state);

        // outer ::part() normal beats shadow internal normal; shadow !important beats outer !important
        let btn_style = page_sheet.style_for(document_context(&doc, btn, &state));
        assert_eq!(btn_style.color, Color::opaque(0x77, 0x88, 0x99));
        assert_eq!(btn_style.background, Color::opaque(0x22, 0x22, 0x22));
        assert_eq!(
            page_sheet.generated_content_pair(&doc, btn, &state),
            [Some("[".to_string()), None]
        );

        // host :hover and part :focus evaluate on host and part element respectively
        state.hovered = Some(outer_host);
        state.focused = Some(btn);
        assert_eq!(
            page_sheet
                .style_for(document_context(&doc, btn, &state))
                .color,
            Color::opaque(0, 0xcc, 0)
        );

        // forwarded multi-part via exportparts beats outer shadow ::part() and inner normal
        assert_eq!(
            page_sheet
                .style_for(document_context(&doc, inner_btn, &state))
                .color,
            Color::opaque(0xaa, 0x55, 0)
        );

        // unexported nested part is not reachable from outer document
        assert_eq!(
            page_sheet
                .style_for(document_context(&doc, secret, &state))
                .color,
            Color::BLACK
        );

        // specificity per css shadow parts 1: ::part() contributes (0, 0, 1)
        assert_eq!(
            Selector::parse("x-outer::part(btn)").unwrap().specificity(),
            Specificity(0, 0, 2)
        );
        assert_eq!(
            Selector::parse("x-outer::part(btn):hover")
                .unwrap()
                .specificity(),
            Specificity(0, 1, 2)
        );
        assert_eq!(
            Selector::parse(".card::part(btn)").unwrap().specificity(),
            Specificity(0, 1, 1)
        );

        // invalid ::part() forms are rejected
        for invalid in [
            "x-outer::part()",
            "x-outer::part(a, b)",
            "x-outer::part(a)::part(b)",
            "x-outer::part(a) span",
            "x-outer::part(a).cls",
            "x-outer::part(a):first-child",
            "x-outer::part(a):nth-child(2)",
            "x-outer::part(a):has(span)",
        ] {
            assert!(
                Selector::parse(invalid).is_err(),
                "expected invalid selector: {invalid}"
            );
        }
    }

    #[test]
    fn supports_subgrid_and_3d_transform_properties() {
        assert!(supports_declaration("grid-template-columns", "subgrid"));
        assert!(supports_declaration(
            "grid-template-rows",
            "subgrid [head] repeat(auto-fill, [item])"
        ));
        assert!(!supports_declaration(
            "grid-template-columns",
            "subgrid 100px"
        ));
        assert!(!supports_declaration("grid-auto-columns", "subgrid"));
        assert!(!supports_declaration("grid-auto-rows", "subgrid"));

        assert!(supports_declaration("transform-style", "preserve-3d"));
        assert!(supports_declaration("transform-style", "flat"));
        assert!(!supports_declaration("transform-style", "3d"));

        assert!(supports_declaration("backface-visibility", "hidden"));
        assert!(supports_declaration("backface-visibility", "visible"));
        assert!(!supports_declaration("backface-visibility", "auto"));

        assert!(supports_declaration("perspective", "600px"));
        assert!(supports_declaration("perspective", "40rem"));
        assert!(supports_declaration("perspective", "none"));
        assert!(!supports_declaration("perspective", "-50px"));
        assert!(!supports_declaration("perspective", "50%"));

        let mut style = Style::default_for(
            "div",
            16.0,
            Color::BLACK,
            FontWeight::NORMAL,
            InheritedText::default(),
        );
        assert_eq!(style.gap, Length::Auto);
        assert_eq!(style.row_gap, Length::Auto);
        apply_declaration(&mut style, "gap", "0px");
        assert_eq!(style.gap, Length::px(0.0));
        assert_eq!(style.row_gap, Length::px(0.0));
        apply_declaration(&mut style, "column-gap", "normal");
        assert_eq!(style.gap, Length::Auto);
        assert_eq!(style.row_gap, Length::px(0.0));

        apply_declaration(&mut style, "transform-style", "preserve-3d");
        assert!(style.transform_style_3d);
        apply_declaration(&mut style, "transform-style", "bogus");
        assert!(style.transform_style_3d);
        apply_declaration(&mut style, "transform-style", "flat");
        assert!(!style.transform_style_3d);

        apply_declaration(&mut style, "backface-visibility", "hidden");
        assert!(style.backface_hidden);
        apply_declaration(&mut style, "backface-visibility", "bogus");
        assert!(style.backface_hidden);
        apply_declaration(&mut style, "backface-visibility", "visible");
        assert!(!style.backface_hidden);
    }

    #[test]
    fn at_scope_roots_donut_limits_proximity_nesting_and_recheck() {
        let mut doc = Document::parse_markup(
            r#"
            <div class="theme">
                <p id="outside"></p>
                <div class="card" id="card">
                    <p id="in-card"></p>
                    <span id="direct-child"></span>
                    <div><span id="deep-child"></span></div>
                    <div class="slot" id="slot"><p id="in-slot"></p></div>
                    <div class="card" id="nested-card"><p id="in-nested-card"></p></div>
                </div>
                <div class="dark">
                    <div class="light">
                        <p id="prox"></p>
                        <p id="spec-wins" class="hi"></p>
                    </div>
                </div>
                <div class="box"><p id="scoped-vs-unscoped"></p></div>
                <div class="direct" id="direct"></div>
                <div class="outer"><div class="inner"><b id="nested-ok"></b></div></div>
                <div class="inner"><b id="nested-no"></b></div>
            </div>
            "#,
        )
        .expect("doc should parse");

        let (sheet, dropped) = Stylesheet::parse_recovering(
            r#"
            @scope .bad { p { color: #ff00ff; } }
            @scope (.card) to (.slot, .card) {
                :scope { background-color: #112233; }
                p { color: #00aa00; }
                > span { color: #cc5500; }
                .theme p { border-top-color: #7700ff; }
            }
            @scope (.light) { p { color: #111111; } }
            @scope (.dark) {
                p { color: #eeeeee; }
                p.hi { color: #eeeeee; }
            }
            @scope (.box) { p { color: #aa00aa; } }
            p { color: #222222; }
            @scope (.direct) { color: #336699; }
            @scope (.outer) {
                @scope (.inner) {
                    b { color: #009999; }
                }
            }
            "#,
        );
        assert_eq!(dropped.len(), 1);
        let state = StyleState::default();
        let color_of = |doc: &Document, id: &str| {
            let node = doc.find_element_by_id(id).expect(id);
            sheet.style_for(document_context(doc, node, &state)).color
        };
        let bg_of = |doc: &Document, id: &str| {
            let node = doc.find_element_by_id(id).expect(id);
            sheet
                .style_for(document_context(doc, node, &state))
                .background
        };

        // outside card falls back to unscoped p rule
        assert_eq!(color_of(&doc, "outside"), Color::opaque(0x22, 0x22, 0x22));
        // inside card matches @scope; :scope matches both outer and nested card roots
        assert_eq!(color_of(&doc, "in-card"), Color::opaque(0x00, 0xaa, 0x00));
        assert_eq!(bg_of(&doc, "card"), Color::opaque(0x11, 0x22, 0x33));
        assert_eq!(bg_of(&doc, "nested-card"), Color::opaque(0x11, 0x22, 0x33));
        assert_eq!(
            color_of(&doc, "in-nested-card"),
            Color::opaque(0x00, 0xaa, 0x00)
        );
        // donut limit excludes .slot and its descendants
        assert_eq!(color_of(&doc, "in-slot"), Color::opaque(0x22, 0x22, 0x22));
        // relative combinator > matches only direct child of :scope
        assert_eq!(
            color_of(&doc, "direct-child"),
            Color::opaque(0xcc, 0x55, 0x00)
        );
        assert_eq!(color_of(&doc, "deep-child"), Color::BLACK);
        // ancestor outside scope (.theme) still matches full document tree
        let in_card = doc.find_element_by_id("in-card").unwrap();
        assert_eq!(
            sheet
                .style_for(document_context(&doc, in_card, &state))
                .border[0]
                .color,
            Some(Color::opaque(0x77, 0x00, 0xff))
        );
        // closer scoping root (.light, hops=1) beats later outer scope (.dark, hops=2)
        assert_eq!(color_of(&doc, "prox"), Color::opaque(0x11, 0x11, 0x11));
        // higher specificity still beats closer proximity
        assert_eq!(color_of(&doc, "spec-wins"), Color::opaque(0xee, 0xee, 0xee));
        // scoped beats unscoped at equal specificity even when declared earlier
        assert_eq!(
            color_of(&doc, "scoped-vs-unscoped"),
            Color::opaque(0xaa, 0x00, 0xaa)
        );
        // direct declarations inside @scope target :where(:scope)
        assert_eq!(color_of(&doc, "direct"), Color::opaque(0x33, 0x66, 0x99));
        // nested @scope requires both outer and inner roots
        assert_eq!(color_of(&doc, "nested-ok"), Color::opaque(0x00, 0x99, 0x99));
        assert_eq!(color_of(&doc, "nested-no"), Color::BLACK);

        // mutating a scope limit class invalidates kept cascades cleanly
        let _memo = memoize_styles();
        assert_eq!(color_of(&doc, "in-slot"), Color::opaque(0x22, 0x22, 0x22));
        let slot = doc.find_element_by_id("slot").unwrap();
        doc.set_attribute(slot, "class", String::new());
        drop(_memo);
        let _memo2 = memoize_styles();
        assert_eq!(color_of(&doc, "in-slot"), Color::opaque(0x00, 0xaa, 0x00));
    }

    #[test]
    fn scope_specificity_ampersand_in_attr_nested_scope_url_clear_and_shadow_scope() {
        #[cfg_attr(debug_assertions, inline(never))]
        fn check_light_dom_scope() {
            let sheet = Stylesheet::parse(
                r#"
                @scope (.card) {
                    > p { color: #ff0000; }
                    & a[href*="a&b"] { color: #00aa00; }
                }
                p.explicit { color: #0000ff; }
                .host-wrap {
                    @scope (&) to (.stop) {
                        > span { color: #cc6600; }
                    }
                }
                #fx {
                    filter: blur(4px);
                    filter: url(#f);
                    mask: linear-gradient(#000, #fff);
                    mask: url(#m);
                    clip-path: inset(4px);
                    clip-path: url(#c);
                }
                "#,
            )
            .expect("stylesheet should parse");
            let doc = Document::parse_markup(
                r#"<html><body>
                    <div class="card">
                        <p id="p1" class="explicit">x</p>
                        <a id="a1" href="https://example.com/?a&amp;b=1">y</a>
                    </div>
                    <div class="host-wrap">
                        <span id="s1">in</span>
                        <div class="stop"><span id="s2">out</span></div>
                    </div>
                    <div id="fx"></div>
                </body></html>"#,
            )
            .expect("document should parse");
            let state = StyleState::default();
            // > p inside @scope desugars to :where(:scope) > p (0,0,1), so p.explicit (0,1,1) wins
            let p1 = doc.find_element_by_id("p1").unwrap();
            assert_eq!(
                sheet.style_for(document_context(&doc, p1, &state)).color,
                Color::opaque(0, 0, 255)
            );
            // & inside attribute value is preserved while leading & becomes :where(:scope)
            let a1 = doc.find_element_by_id("a1").unwrap();
            assert_eq!(
                sheet.style_for(document_context(&doc, a1, &state)).color,
                Color::opaque(0, 0xaa, 0)
            );
            // nested @scope inside a style rule normalizes > span and respects to (.stop)
            let s1 = doc.find_element_by_id("s1").unwrap();
            let s2 = doc.find_element_by_id("s2").unwrap();
            assert_eq!(
                sheet.style_for(document_context(&doc, s1, &state)).color,
                Color::opaque(0xcc, 0x66, 0)
            );
            assert_eq!(
                sheet.style_for(document_context(&doc, s2, &state)).color,
                Color::BLACK
            );
            // url(#id) clears css filter, mask, and clip-path
            let fx = doc.find_element_by_id("fx").unwrap();
            let fx_style = sheet.style_for(document_context(&doc, fx, &state));
            assert!(fx_style.filter.is_none() && fx_style.svg.filter_url() != 0);
            assert!(fx_style.masks.is_none() && fx_style.svg.mask_url() != 0);
            assert!(fx_style.clip_path.is_none() && fx_style.svg.clip_path_url() != 0);
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn check_shadow_dom_scope() {
            // @scope wrapping ::part and ::slotted restricts matching to scoped hosts and slots
            let mut sdoc = Document::parse_markup(
                r#"<html><body>
                    <div class="zone"><div id="h1"><em id="l1">a</em></div></div>
                    <div id="h2"><em id="l2">b</em></div>
                </body></html>"#,
            )
            .expect("shadow doc");
            let state = StyleState::default();
            let h1 = sdoc.find_element_by_id("h1").unwrap();
            let h2 = sdoc.find_element_by_id("h2").unwrap();
            let sr1 = sdoc.attach_shadow(h1, true).unwrap();
            let sr2 = sdoc.attach_shadow(h2, true).unwrap();
            let populate_shadow = |doc: &mut Document, sr: NodeId, wrapper_class: &str| -> NodeId {
                let style_el = doc.create_element("style");
                let text = doc.create_text("@scope (.in) { ::slotted(em) { color: #00cc44; } }");
                doc.append_child(style_el, text).unwrap();
                doc.append_child(sr, style_el).unwrap();
                let wrap = doc.create_element("div");
                doc.set_attribute(wrap, "class", wrapper_class.to_string());
                let slot = doc.create_element("slot");
                doc.append_child(wrap, slot).unwrap();
                doc.append_child(sr, wrap).unwrap();
                let part = doc.create_element("span");
                doc.set_attribute(part, "part", "p".to_string());
                doc.append_child(sr, part).unwrap();
                part
            };
            let p_in_zone = populate_shadow(&mut sdoc, sr1, "in");
            let p_out_zone = populate_shadow(&mut sdoc, sr2, "other");
            let outer = Stylesheet::parse("@scope (.zone) { ::part(p) { color: #aa0055; } }")
                .expect("outer sheet");
            assert_eq!(
                outer
                    .style_for(document_context(&sdoc, p_in_zone, &state))
                    .color,
                Color::opaque(0xaa, 0, 0x55)
            );
            assert_eq!(
                outer
                    .style_for(document_context(&sdoc, p_out_zone, &state))
                    .color,
                Color::BLACK
            );
            let l1 = sdoc.find_element_by_id("l1").unwrap();
            let l2 = sdoc.find_element_by_id("l2").unwrap();
            assert_eq!(
                outer.style_for(document_context(&sdoc, l1, &state)).color,
                Color::opaque(0, 0xcc, 0x44)
            );
            assert_eq!(
                outer.style_for(document_context(&sdoc, l2, &state)).color,
                Color::BLACK
            );
        }

        check_light_dom_scope();
        check_shadow_dom_scope();
    }

    #[test]
    fn shorthand_longhand_cascade_values_and_transition_longhand_cycling() {
        let sheet = Stylesheet::parse(
            r#"
            #a {
                margin: 10px 20px 30px;
                margin-top: 5px;
                border: thin solid #ff0000;
                border-left-width: thick;
                border-radius: 4px 8px / 2px;
                gap: 6px 12px;
                flex: 2 0 40px;
                background: linear-gradient(90deg, #000, #fff) 10px 20px / 50px 60px #112233;
                transition-property: margin, opacity, box-shadow;
                transition-duration: 100ms, 300ms;
                transition-timing-function: linear;
                transition-delay: 10ms;
            }
            "#,
        )
        .expect("sheet");
        let doc =
            Document::parse_markup(r#"<html><body><div id="a"></div></body></html>"#).expect("doc");
        let a = doc.find_element_by_id("a").unwrap();
        let state = StyleState::default();
        let id = sheet.cascade_identity(document_context(&doc, a, &state));
        assert_eq!(id.value("margin-top", None).as_deref(), Some("5px"));
        assert_eq!(id.value("margin-right", None).as_deref(), Some("20px"));
        assert_eq!(id.value("margin-bottom", None).as_deref(), Some("30px"));
        assert_eq!(id.value("margin-left", None).as_deref(), Some("20px"));
        assert_eq!(id.value("border-top-width", None).as_deref(), Some("1px"));
        assert_eq!(id.value("border-left-width", None).as_deref(), Some("5px"));
        assert_eq!(
            id.value("border-top-color", None).as_deref(),
            Some("#ff0000")
        );
        assert_eq!(
            id.value("border-top-left-radius", None).as_deref(),
            Some("4px 2px")
        );
        assert_eq!(
            id.value("border-top-right-radius", None).as_deref(),
            Some("8px 2px")
        );
        assert_eq!(id.value("row-gap", None).as_deref(), Some("6px"));
        assert_eq!(id.value("column-gap", None).as_deref(), Some("12px"));
        assert_eq!(id.value("flex-grow", None).as_deref(), Some("2"));
        assert_eq!(id.value("flex-shrink", None).as_deref(), Some("0"));
        assert_eq!(id.value("flex-basis", None).as_deref(), Some("40px"));
        assert_eq!(
            id.value("background-color", None).as_deref(),
            Some("#112233")
        );
        assert_eq!(
            id.value("background-position", None).as_deref(),
            Some("10px 20px")
        );
        assert_eq!(
            id.value("background-size", None).as_deref(),
            Some("50px 60px")
        );
        assert_eq!(id.value("box-shadow", None).as_deref(), Some("none"));

        // transitions are reversed so last-match wins; cycled durations are [100, 300, 100]
        let list: Vec<_> = id.transitions(None).into_iter().flatten().collect();
        assert_eq!(list.len(), 3);
        assert_eq!(
            (list[0].property, list[0].duration, list[0].delay),
            (AnimatableProperty::BoxShadow, 100, 10)
        );
        assert_eq!(
            (list[1].property, list[1].duration, list[1].delay),
            (AnimatableProperty::Opacity, 300, 10)
        );
        assert_eq!(
            (list[2].property, list[2].duration, list[2].delay),
            (AnimatableProperty::Margin, 100, 10)
        );
    }

    #[test]
    fn border_none_flex_calc_delay_indexing_and_transition_tail_truncation() {
        #[cfg_attr(debug_assertions, inline(never))]
        fn check_has_transitions(css: &str, expected: bool) {
            let sheet = Stylesheet::parse(css).unwrap();
            assert_eq!(sheet.has_transitions(), expected);
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn check_cascade_and_truncation() {
            let sheet = Stylesheet::parse(
                "
                #none { border: none; border-top: hidden; flex: 1 0 calc(50% - 10px); }
                #delayed { transition-property: width; transition-duration: 0s; transition-delay: 200ms; }
                #zero { transition-property: width; transition-duration: 0s; transition-delay: 0s; }
                #many {
                    transition-property: width, height, margin-top, margin-right, margin-bottom,
                        margin-left, padding-top, padding-right, padding-bottom, padding-left,
                        top, right, bottom, left, opacity;
                    transition-duration: 100ms;
                }
                ",
            )
            .unwrap();
            assert!(sheet.has_transitions());

            let doc = Document::parse_markup(
                "<div id='none'></div><div id='delayed'></div><div id='many'></div>",
            )
            .unwrap();
            let state = StyleState::default();
            let none_el = doc.find_element_by_id("none").unwrap();
            let none_id = sheet.cascade_identity(document_context(&doc, none_el, &state));
            assert_eq!(
                none_id.value("border-bottom-width", None).as_deref(),
                Some("0px")
            );
            assert_eq!(
                none_id.value("border-top-width", None).as_deref(),
                Some("0px")
            );
            assert_eq!(none_id.value("flex-grow", None).as_deref(), Some("1"));
            assert_eq!(none_id.value("flex-shrink", None).as_deref(), Some("0"));
            assert_eq!(
                none_id.value("flex-basis", None).as_deref(),
                Some("calc(50% - 10px)")
            );
            let none_style = sheet.style_for(document_context(&doc, none_el, &state));
            assert_eq!(none_style.flex_grow, 1.0);
            assert_eq!(none_style.flex_shrink, 0.0);
            assert_eq!(none_style.flex_basis.resolve(200.0, 16.0), Some(90.0));

            // 15 properties must reverse before truncating to max transitions so the last 12 win
            let many_el = doc.find_element_by_id("many").unwrap();
            let many_id = sheet.cascade_identity(document_context(&doc, many_el, &state));
            let many_list: Vec<_> = many_id.transitions(None).into_iter().flatten().collect();
            assert_eq!(many_list.len(), MAX_TRANSITIONS);
            assert_eq!(many_list[0].property, AnimatableProperty::Opacity);
            assert_eq!(many_list[1].property, AnimatableProperty::Left);
            assert_eq!(many_list[2].property, AnimatableProperty::Bottom);
        }

        check_has_transitions(
            "#d { transition-property: width; transition-duration: 0s; transition-delay: 150ms; }",
            true,
        );
        check_has_transitions(
            "#z { transition-property: width; transition-duration: 0s; transition-delay: 0s; }",
            false,
        );
        check_cascade_and_truncation();
    }
}
