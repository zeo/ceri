// conditions that decide whether rules apply: media queries, container queries and @supports

use crate::css::{ColorScheme, StyleState};
use crate::dom::{Document, NodeId};

// a boolean combination of leaf tests, as media, container and supports conditions share it
#[derive(Clone, Debug)]
enum Condition<T> {
    Leaf(T),
    Not(Box<Condition<T>>),
    And(Vec<Condition<T>>),
    Or(Vec<Condition<T>>),
    // a test this engine does not know, whose negation is not known either
    Unknown,
}

impl<T> Condition<T> {
    // none when the answer hangs on a test this engine does not know
    fn evaluate(&self, test: &dyn Fn(&T) -> bool) -> Option<bool> {
        // one deciding part settles the whole, whatever the unknown ones are
        let settle = |parts: &[Self], deciding: bool| {
            let mut answer = Some(!deciding);
            for part in parts {
                match part.evaluate(test) {
                    Some(result) if result == deciding => return Some(deciding),
                    Some(_) => {}
                    None => answer = None,
                }
            }
            answer
        };
        match self {
            Self::Leaf(leaf) => Some(test(leaf)),
            Self::Not(inner) => inner.evaluate(test).map(|result| !result),
            Self::And(parts) => settle(parts, false),
            Self::Or(parts) => settle(parts, true),
            Self::Unknown => None,
        }
    }
}

// splits on a keyword outside parentheses, such as and, or and commas
fn split_top_level<'a>(text: &'a str, separator: &str) -> Vec<&'a str> {
    let lower = text.to_ascii_lowercase().into_bytes();
    let mut parts = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0;
    let mut index = 0;
    let bytes = text.as_bytes();
    while index < bytes.len() {
        match bytes[index] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ if depth == 0 && lower[index..].starts_with(separator.as_bytes()) => {
                parts.push(&text[start..index]);
                index += separator.len();
                start = index;
                continue;
            }
            _ => {}
        }
        index += 1;
    }
    parts.push(&text[start..]);
    parts
}

fn split_top_level_keyword<'a>(text: &'a str, keyword: &str) -> Vec<&'a str> {
    let lower = text.to_ascii_lowercase().into_bytes();
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ if depth == 0 && lower[index..].starts_with(keyword.as_bytes()) => {
                let prev_ok = index > 0
                    && (bytes[index - 1].is_ascii_whitespace() || bytes[index - 1] == b')');
                let next_ok = bytes
                    .get(index + keyword.len())
                    .is_some_and(|next| next.is_ascii_whitespace() || *next == b'(');
                if prev_ok && next_ok {
                    parts.push(&text[start..index]);
                    index += keyword.len();
                    start = index;
                    continue;
                }
            }
            _ => {}
        }
        index += 1;
    }
    parts.push(&text[start..]);
    parts
}

fn parse_condition<T>(text: &str, leaf: &dyn Fn(&str) -> Option<T>) -> Condition<T> {
    let text = text.trim();
    if let Some(rest) = strip_keyword(text, "not") {
        return Condition::Not(Box::new(parse_in_parens(rest, leaf)));
    }
    let ands = split_top_level_keyword(text, "and");
    if ands.len() > 1 {
        return Condition::And(
            ands.into_iter()
                .map(|part| parse_in_parens(part, leaf))
                .collect(),
        );
    }
    let ors = split_top_level_keyword(text, "or");
    if ors.len() > 1 {
        return Condition::Or(
            ors.into_iter()
                .map(|part| parse_in_parens(part, leaf))
                .collect(),
        );
    }
    parse_in_parens(text, leaf)
}

fn parse_in_parens<T>(text: &str, leaf: &dyn Fn(&str) -> Option<T>) -> Condition<T> {
    if crate::stack::is_low() {
        return Condition::Unknown;
    }
    let text = text.trim();
    if !is_wrapped(text) {
        return leaf(text).map_or(Condition::Unknown, Condition::Leaf);
    }
    let inner = text[1..text.len() - 1].trim();
    if inner.starts_with('(') || strip_keyword(inner, "not").is_some() {
        return parse_condition(inner, leaf);
    }
    leaf(inner).map_or(Condition::Unknown, Condition::Leaf)
}

// whether the opening parenthesis is matched by the final character
fn is_wrapped(text: &str) -> bool {
    if !text.starts_with('(') {
        return false;
    }
    let mut depth = 0_usize;
    for (index, byte) in text.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return index == text.len() - 1;
                }
            }
            _ => {}
        }
    }
    false
}

fn strip_keyword<'a>(text: &'a str, keyword: &str) -> Option<&'a str> {
    let head = text.get(..keyword.len())?;
    let rest = &text[keyword.len()..];
    (head.eq_ignore_ascii_case(keyword) && rest.starts_with([' ', '('])).then_some(rest)
}

// a closed or open bound on a size
#[derive(Clone, Copy, Debug, Default)]
struct Range {
    min: Option<(f32, bool)>,
    max: Option<(f32, bool)>,
}

impl Range {
    fn contains(&self, value: f32) -> bool {
        self.min.is_none_or(|(bound, inclusive)| {
            if inclusive {
                value >= bound
            } else {
                value > bound
            }
        }) && self.max.is_none_or(|(bound, inclusive)| {
            if inclusive {
                value <= bound
            } else {
                value < bound
            }
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Contrast {
    NoPreference,
    More,
    Less,
    Custom,
}

#[derive(Clone, Copy, Debug)]
enum Feature {
    Width(Range),
    Height(Range),
    AspectRatio(Range),
    DeviceWidth(Range),
    DeviceHeight(Range),
    DeviceAspectRatio(Range),
    // in device pixels per css pixel
    Resolution(Range),
    Portrait(bool),
    ColorScheme(ColorScheme),
    ReducedMotion(bool),
    ForcedColors(bool),
    Contrast(Contrast),
    // as a page in a browser, or as an app in a window of its own
    InBrowser(bool),
    Always(bool),
}

// a length in a media feature, with calc(), min(), max() and clamp() too; em and rem take the
// initial font size, and units that need an element or the viewport don't parse
fn parse_dimension(value: &str) -> Option<f32> {
    use crate::css::{Length, LengthTerms};
    let value = value.trim();
    if value.parse::<f32>().is_ok_and(|number| number != 0.0) {
        return None;
    }
    let px = |terms: LengthTerms| {
        let LengthTerms { px, em, rem, .. } = terms;
        (terms
            == LengthTerms {
                px,
                em,
                rem,
                ..LengthTerms::default()
            })
        .then_some(px + (em + rem) * 16.0)
    };
    let size = match crate::css::parse_length(value)? {
        Length::Clamp(list) => match *list.terms() {
            [minimum, preferred, maximum] => px(minimum)?.max(px(preferred)?.min(px(maximum)?)),
            _ => return None,
        },
        Length::Smallest(list) => match *list.terms() {
            [first, second] => px(first)?.min(px(second)?),
            _ => return None,
        },
        Length::Largest(list) => match *list.terms() {
            [first, second] => px(first)?.max(px(second)?),
            _ => return None,
        },
        length => px(length.as_terms()?)?,
    };
    size.is_finite().then_some(size)
}

fn parse_ratio(value: &str) -> Option<f32> {
    let (width, height) = match value.split_once('/') {
        Some((width, height)) => (
            width.trim().parse::<f32>().ok()?,
            height.trim().parse::<f32>().ok()?,
        ),
        None => (value.trim().parse::<f32>().ok()?, 1.0),
    };
    (width >= 0.0 && height >= 0.0).then_some(width / height)
}

// a size feature by name, from min-, max- or plain forms and from range comparisons
fn size_feature(name: &str, range: Range) -> Option<Feature> {
    Some(match name {
        "width" | "inline-size" => Feature::Width(range),
        "height" | "block-size" => Feature::Height(range),
        "aspect-ratio" => Feature::AspectRatio(range),
        "device-width" => Feature::DeviceWidth(range),
        "device-height" => Feature::DeviceHeight(range),
        "device-aspect-ratio" => Feature::DeviceAspectRatio(range),
        "resolution" | "-webkit-device-pixel-ratio" => Feature::Resolution(range),
        // eight bits a channel, with no palette
        "color" => Feature::Always(range.contains(8.0)),
        "color-index" | "monochrome" => Feature::Always(range.contains(0.0)),
        _ => return None,
    })
}

// the value a size feature is compared with, in the unit the feature is measured in
fn parse_bound(name: &str, value: &str) -> Option<f32> {
    let value = value.trim();
    match name {
        "aspect-ratio" | "device-aspect-ratio" => parse_ratio(value),
        "resolution" => crate::css::parse_resolution(
            value
                .strip_prefix("calc(")
                .and_then(|inner| inner.strip_suffix(')'))
                .map_or(value, str::trim),
        ),
        "-webkit-device-pixel-ratio" => value.parse().ok(),
        "color" | "color-index" | "monochrome" => value.parse::<u32>().ok().map(|n| n as f32),
        _ => parse_dimension(value),
    }
}

fn parse_feature(text: &str) -> Option<Feature> {
    let text = text.trim().to_ascii_lowercase();
    if text.contains(['<', '>', '=']) && !text.contains(':') {
        return parse_range_feature(&text);
    }
    let Some((name, value)) = text.split_once(':') else {
        let above_zero = Range {
            min: Some((0.0, false)),
            max: None,
        };
        return size_feature(&text, above_zero).or_else(|| {
            Some(match text.as_str() {
                "hover"
                | "any-hover"
                | "pointer"
                | "any-pointer"
                | "orientation"
                | "update"
                | "overflow-block"
                | "overflow-inline"
                | "color-gamut"
                | "dynamic-range"
                | "prefers-color-scheme"
                | "scripting"
                | "display-mode"
                | "-webkit-transform-3d" => Feature::Always(true),
                "grid" | "inverted-colors" | "prefers-reduced-transparency" => {
                    Feature::Always(false)
                }
                "prefers-reduced-motion" => Feature::ReducedMotion(true),
                "forced-colors" | "prefers-contrast" => Feature::ForcedColors(true),
                _ => return None,
            })
        });
    };
    let (name, value) = (name.trim(), value.trim());
    let unprefixed = name.strip_prefix("-webkit-").unwrap_or(name);
    let (base, lower, upper) = if let Some(base) = unprefixed.strip_prefix("min-") {
        (base, true, false)
    } else if let Some(base) = unprefixed.strip_prefix("max-") {
        (base, false, true)
    } else {
        (unprefixed, true, true)
    };
    let base = match (unprefixed == name, base) {
        (true, base) => base,
        (false, "device-pixel-ratio") => "-webkit-device-pixel-ratio",
        (false, _) => name,
    };
    if size_feature(base, Range::default()).is_some() {
        let bound = Some((parse_bound(base, value)?, true));
        return size_feature(
            base,
            Range {
                min: bound.filter(|_| lower),
                max: bound.filter(|_| upper),
            },
        );
    }
    let keyword = |known: &[&str], held: &str| {
        known
            .contains(&value)
            .then_some(Feature::Always(value == held))
    };
    Some(match name {
        "orientation" => Feature::Portrait(match value {
            "portrait" => true,
            "landscape" => false,
            _ => return None,
        }),
        "prefers-color-scheme" => Feature::ColorScheme(match value {
            "dark" => ColorScheme::Dark,
            "light" => ColorScheme::Light,
            _ => return None,
        }),
        "prefers-reduced-motion" => Feature::ReducedMotion(match value {
            "reduce" => true,
            "no-preference" => false,
            _ => return None,
        }),
        // a desktop window has a mouse
        "hover" | "any-hover" => keyword(&["none", "hover"], "hover")?,
        "pointer" | "any-pointer" => keyword(&["none", "coarse", "fine"], "fine")?,
        "forced-colors" => Feature::ForcedColors(match value {
            "active" => true,
            "none" => false,
            _ => return None,
        }),
        "prefers-contrast" => Feature::Contrast(match value {
            "no-preference" => Contrast::NoPreference,
            "more" => Contrast::More,
            "less" => Contrast::Less,
            "custom" => Contrast::Custom,
            _ => return None,
        }),
        "prefers-reduced-transparency" => keyword(&["no-preference", "reduce"], "no-preference")?,
        "display-mode" => match value {
            "browser" => Feature::InBrowser(true),
            "standalone" => Feature::InBrowser(false),
            "minimal-ui" | "fullscreen" | "window-controls-overlay" | "picture-in-picture" => {
                Feature::Always(false)
            }
            _ => return None,
        },
        "scripting" => keyword(&["none", "initial-only", "enabled"], "enabled")?,
        "update" => keyword(&["none", "slow", "fast"], "fast")?,
        "overflow-block" => keyword(&["none", "scroll", "paged"], "scroll")?,
        "overflow-inline" => keyword(&["none", "scroll"], "scroll")?,
        "color-gamut" => keyword(&["srgb", "p3", "rec2020"], "srgb")?,
        "dynamic-range" => keyword(&["standard", "high"], "standard")?,
        "grid" => keyword(&["0", "1"], "0")?,
        "-webkit-transform-3d" => keyword(&["0", "1"], "1")?,
        _ => return None,
    })
}

// (width >= 600px), (400px <= width < 900px) and the like
fn parse_range_feature(text: &str) -> Option<Feature> {
    let mut tokens = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        let operator = ["<=", ">=", "<", ">", "="]
            .into_iter()
            .map(|operator| (rest.find(operator), operator))
            .filter_map(|(position, operator)| position.map(|position| (position, operator)))
            .min_by_key(|(position, operator)| (*position, std::cmp::Reverse(operator.len())));
        match operator {
            Some((position, operator)) => {
                tokens.push(rest[..position].trim());
                tokens.push(operator);
                rest = rest[position + operator.len()..].trim();
            }
            None => {
                tokens.push(rest);
                rest = "";
            }
        }
    }
    let mut range = Range::default();
    let mut name = None;
    let mut apply = |operator: &str, value: f32| match operator {
        "<" => range.max = Some((value, false)),
        "<=" => range.max = Some((value, true)),
        ">" => range.min = Some((value, false)),
        ">=" => range.min = Some((value, true)),
        _ => {
            range.min = Some((value, true));
            range.max = Some((value, true));
        }
    };
    let is_name = |token: &str| {
        token
            .chars()
            .find(|&character| character != '-')
            .is_some_and(|character| character.is_ascii_alphabetic())
    };
    match tokens.as_slice() {
        [left, operator, right] if is_name(left) => {
            name = Some(*left);
            apply(operator, parse_bound(left, right)?);
        }
        [left, operator, right] if is_name(right) => {
            name = Some(*right);
            apply(flip(operator), parse_bound(right, left)?);
        }
        [low, first, middle, second, high]
            if is_name(middle) && *first != "=" && first[..1] == second[..1] =>
        {
            name = Some(*middle);
            apply(flip(first), parse_bound(middle, low)?);
            apply(second, parse_bound(middle, high)?);
        }
        _ => {}
    }
    size_feature(name?, range)
}

// the same comparison seen from the other side
fn flip(operator: &str) -> &str {
    match operator {
        "<" => ">",
        "<=" => ">=",
        ">" => "<",
        ">=" => "<=",
        other => other,
    }
}

#[derive(Clone, Debug)]
struct MediaQuery {
    negated: bool,
    // whether the media type covers a screen
    screen: bool,
    condition: Option<Condition<Feature>>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct MediaQueryList(Vec<MediaQuery>);

impl MediaQueryList {
    pub(crate) fn parse(text: &str) -> Self {
        let text = text.trim();
        if text.is_empty() {
            return Self(vec![MediaQuery {
                negated: false,
                screen: true,
                condition: None,
            }]);
        }
        Self(
            split_top_level(text, ",")
                .into_iter()
                .map(parse_media_query)
                .collect(),
        )
    }

    pub(crate) fn matches(&self, state: &StyleState) -> bool {
        let viewport = (state.viewport_width, state.viewport_height);
        self.0.iter().any(|query| {
            let condition = query.condition.as_ref().map_or(Some(true), |condition| {
                condition.evaluate(&|feature| media_feature(feature, viewport, state))
            });
            let matched = if query.screen { condition } else { Some(false) };
            matched.is_some_and(|matched| matched != query.negated)
        })
    }
}

fn parse_media_query(text: &str) -> MediaQuery {
    let text = text.trim();
    if text.starts_with('(')
        || strip_keyword(text, "not").is_some_and(|rest| rest.trim_start().starts_with('('))
    {
        return MediaQuery {
            negated: false,
            screen: true,
            condition: Some(parse_condition(text, &parse_feature)),
        };
    }
    let mut words = text.splitn(2, char::is_whitespace);
    let mut first = words.next().unwrap_or("").to_ascii_lowercase();
    let mut rest = words.next().unwrap_or("").trim();
    let mut negated = false;
    if first == "not" || first == "only" {
        negated = first == "not";
        let mut words = rest.splitn(2, char::is_whitespace);
        first = words.next().unwrap_or("").to_ascii_lowercase();
        rest = words.next().unwrap_or("").trim();
    }
    let screen = matches!(first.as_str(), "all" | "screen");
    let condition =
        strip_keyword(rest, "and").map(|condition| parse_condition(condition, &parse_feature));
    let reserved = matches!(first.as_str(), "not" | "only" | "and" | "or" | "layer");
    if reserved || (!rest.is_empty() && condition.is_none()) {
        return MediaQuery {
            negated: false,
            screen: true,
            condition: Some(Condition::Unknown),
        };
    }
    MediaQuery {
        negated,
        screen,
        condition,
    }
}

fn media_feature(feature: &Feature, (width, height): (f32, f32), state: &StyleState) -> bool {
    let screen = state.screen;
    match *feature {
        Feature::Width(range) => range.contains(width),
        Feature::Height(range) => range.contains(height),
        Feature::AspectRatio(range) => height > 0.0 && range.contains(width / height),
        Feature::DeviceWidth(range) => range.contains(screen.0),
        Feature::DeviceHeight(range) => range.contains(screen.1),
        Feature::DeviceAspectRatio(range) => screen.1 > 0.0 && range.contains(screen.0 / screen.1),
        Feature::Resolution(range) => range.contains(state.resolution),
        Feature::Portrait(portrait) => (height >= width) == portrait,
        Feature::ColorScheme(scheme) => scheme == state.color_scheme,
        Feature::ReducedMotion(reduced) => reduced == state.reduced_motion,
        Feature::InBrowser(asked) => asked == state.in_browser,
        Feature::ForcedColors(forced) => forced == state.forced_colors.is_some(),
        // a forced palette of very high or very low contrast asks for more or for less, as
        // chromium reads it, and any other for custom
        Feature::Contrast(asked) => {
            asked
                == match state.forced_colors.map(|colors| colors.contrast()) {
                    None => Contrast::NoPreference,
                    Some(ratio) if ratio >= 7.0 => Contrast::More,
                    Some(ratio) if ratio <= 2.5 => Contrast::Less,
                    Some(_) => Contrast::Custom,
                }
        }
        Feature::Always(result) => result,
    }
}

// a container's size and name, recorded by the layout that sized it
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ContainerSize {
    pub(crate) width: f32,
    pub(crate) height: f32,
    // false for inline-size containers, which answer no height queries
    pub(crate) both_axes: bool,
    pub(crate) name: Option<u32>,
}

#[derive(Clone, Debug)]
pub(crate) struct ContainerQuery {
    name: Option<u32>,
    condition: Condition<Feature>,
}

impl ContainerQuery {
    pub(crate) fn parse(text: &str) -> Self {
        let text = text.trim();
        let (name, condition) = match text.split_once(char::is_whitespace) {
            Some((name, rest)) if !name.starts_with('(') && !name.eq_ignore_ascii_case("not") => {
                (Some(crate::grid::intern_name(name)), rest)
            }
            _ => (None, text),
        };
        Self {
            name,
            condition: parse_condition(condition, &parse_feature),
        }
    }

    // the nearest ancestor container with the name, if any, answers the query
    pub(crate) fn matches(&self, document: &Document, node: NodeId, state: &StyleState) -> bool {
        let Some(container) = document.ancestors(node).find_map(|ancestor| {
            state
                .container_sizes
                .get(&ancestor)
                .filter(|size| self.name.is_none_or(|name| size.name == Some(name)))
        }) else {
            return false;
        };
        self.condition.evaluate(&|feature| match *feature {
            Feature::Width(range) => range.contains(container.width),
            Feature::Height(range) => container.both_axes && range.contains(container.height),
            Feature::AspectRatio(range) => {
                container.both_axes
                    && container.height > 0.0
                    && range.contains(container.width / container.height)
            }
            Feature::Portrait(portrait) => {
                container.both_axes && (container.height >= container.width) == portrait
            }
            _ => false,
        }) == Some(true)
    }
}

// @supports: declarations this engine applies, selectors it parses, and their combinations
pub(crate) fn supports(text: &str) -> bool {
    parse_condition(text, &|leaf: &str| {
        if let Some(selector) = leaf
            .strip_prefix("selector(")
            .and_then(|rest| rest.strip_suffix(')'))
        {
            return Some(crate::css::parses_complex_selector(selector));
        }
        // what is no declaration is not supported, so its negation holds
        Some(leaf.split_once(':').is_some_and(|(property, value)| {
            crate::css::supports_declaration(property.trim(), value.trim())
        }))
    })
    .evaluate(&|supported| *supported)
        == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditions_take_letters_past_ascii_and_endless_parentheses() {
        let state = StyleState::default();
        assert!(!MediaQueryList::parse("a\u{e9}e").matches(&state));
        assert!(MediaQueryList::parse("\u{e9}, all").matches(&state));
        assert!(!supports("in\u{e9}e and (display: grid)"));
        assert!(!supports("\u{20ac} or \u{20ac}"));
        ContainerQuery::parse("in\u{e9}e and (width > 1px)");
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                let deep = format!("{}display: grid{}", "(".repeat(6_000), ")".repeat(6_000));
                assert!(!supports(&deep));
            })
            .expect("a thread")
            .join()
            .expect("the condition is given up on");
    }

    #[test]
    fn media_queries_read_types_ranges_negation_and_lists() {
        let state = StyleState {
            viewport_width: 800.0,
            viewport_height: 600.0,
            screen: (1920.0, 1080.0),
            resolution: 1.5,
            ..StyleState::default()
        };
        let matches = |query: &str| MediaQueryList::parse(query).matches(&state);
        assert!(matches("screen and (min-width: 50em)"));
        assert!(!matches("print"));
        assert!(matches("not print"));
        assert!(matches("print, (orientation: landscape)"));
        assert!(matches("(400px < width <= 800px)"));
        assert!(!matches("(width < 800px)"));
        assert!(matches("(600px >= height)"));
        assert!(matches("(min-aspect-ratio: 4/3)"));
        assert!(!matches("(not (hover)) or (max-width: 10px)"));
        assert!(!matches("(unknown-feature: 1)"));
        assert!(!matches("not (unknown-feature: 1)"));
        assert!(!matches("not (hover: sideways)"));
        assert!(matches("(unknown-feature: 1) or (width)"));
        assert!(matches("not all and (monochrome)"));
        assert!(!matches("not screen or (width)"));
        assert!(matches(
            "(max-device-width: 1920px) and (device-height: 1080px)"
        ));
        assert!(matches("(device-aspect-ratio: 16/9)"));
        assert!(matches("(min-resolution: 144dpi) and (resolution < 2x)"));
        assert!(!matches("(min-resolution: 1.5)"));
        assert!(matches("(-webkit-min-device-pixel-ratio: 1.5)"));
        assert!(matches("(display-mode: standalone)"));
        assert!(!matches("(display-mode: browser)"));
        assert!(!matches("(display-mode: fullscreen)"));
        assert!(!matches("(-webkit-max-device-pixel-ratio: 1)"));
        assert!(matches(
            "(min-color: 8) and (color-index: 0) and (update: fast)"
        ));
        assert!(!matches("(1px < width > 2px)"));
        assert!(matches("(-webkit-device-pixel-ratio >= 1)"));
        assert!(matches("(width >= calc(40rem + 120px))"));
        assert!(!matches("(width < calc(50rem))"));
        assert!(matches("(min-width: min(50em, 2000px))"));
        assert!(matches(
            "(calc(100px * 2) <= width <= clamp(1px, 900px, 2000px))"
        ));
        assert!(!matches("(width >= max(10px, 801px))"));
        assert!(!matches("(min-width: 400)"));
        assert!(!matches("(min-width: 50%)"));
        assert!(matches(
            "only screen and ((prefers-reduced-motion: no-preference) and (pointer: fine))"
        ));
        assert!(supports("(display: flex) and (not (display: run-in))"));
        assert!(supports("(display: contents)"));
        assert!(!supports("(colour: red)"));
        assert!(supports("not (nonsense)"));
        assert!(supports("selector(a > b) or (display: nonsense)"));
        assert!(
            supports("selector(&)") && supports("selector(.a &)") && supports("selector(& .b)")
        );
        assert!(!supports("selector(.a, .b)") && supports("selector(:is(.a, .b))"));
        assert!(
            supports(
                "(word-spacing: 1em) and (text-align-last: end) and (clip: rect(0 1px 1px 0))"
            ) && !supports("(word-spacing: red)")
        );
        assert!(
            supports("(text-rendering: optimizeLegibility) and (-webkit-text-size-adjust: 100%)")
                && supports(
                    "(-webkit-font-smoothing: antialiased) and (print-color-adjust: exact)"
                )
                && supports("(-webkit-tap-highlight-color: transparent)")
                && !supports("(text-size-adjust: -1%)")
                && !supports("(-webkit-font-smoothing: grayscale)")
                && supports("(background-origin: content-box, border-box)")
                && !supports("(background-origin: text)")
        );
        assert!(supports(
            "(font-variant-numeric: tabular-nums slashed-zero) and (font-kerning: none)"
        ));
        assert!(supports("(font-feature-settings: 'ss01' on, 'salt' 2)"));
        assert!(!supports(
            "(font-variant-numeric: tabular-nums proportional-nums)"
        ));
        assert!(!supports("(font-variant-ligatures: fancy)"));
        assert!(!supports("(font-feature-settings: ss01)"));
    }
}
