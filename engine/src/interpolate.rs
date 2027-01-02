// blends two declared values for transitions and keyframes: values with the same shape
// mix number by number and color by color, transform lists fall back to a 2D matrix
// decomposition, and anything else switches halfway as CSS discrete animation does

use crate::css::{Color, split_top_level, split_words};
use crate::transform::{Matrix, TransformOp, parse_transform_list};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Token<'a> {
    Number(f32, &'a str),
    Color(Color),
    Text(&'a str),
}

const LENGTH_UNITS: [&str; 9] = ["px", "em", "rem", "%", "vw", "vh", "vmin", "vmax", "ch"];

fn is_length_unit(unit: &str) -> bool {
    LENGTH_UNITS.contains(&crate::css::viewport_unit(&unit.to_ascii_lowercase()))
}

pub(crate) fn interpolate_value(
    property: &str,
    from: &str,
    to: &str,
    progress: f32,
) -> Option<String> {
    let (from, to) = (from.trim(), to.trim());
    if from == to {
        return Some(from.to_string());
    }
    if property == "display" {
        return Some(interpolate_keyword_around_none(from, to, progress));
    }
    if property == "overlay" {
        return Some(interpolate_keyword_around_none(from, to, progress));
    }
    if property == "visibility" {
        return Some(interpolate_visibility(from, to, progress));
    }
    if property == "content-visibility" {
        return Some(interpolate_keyword_around(from, to, "hidden", progress));
    }
    if let Some(mixed) = crate::css::interpolate_color_strings(from, to, progress) {
        return Some(color_text(mixed));
    }
    if property == "box-shadow" {
        return Some(
            interpolate_shadow_list(from, to, progress, true)
                .unwrap_or_else(|| if progress < 0.5 { from } else { to }.to_string()),
        );
    }
    if property == "text-shadow" {
        return Some(
            interpolate_shadow_list(from, to, progress, false)
                .unwrap_or_else(|| if progress < 0.5 { from } else { to }.to_string()),
        );
    }
    if property == "clip-path" {
        return Some(
            interpolate_clip_path(from, to, progress)
                .unwrap_or_else(|| if progress < 0.5 { from } else { to }.to_string()),
        );
    }
    if property == "translate" {
        return Some(
            interpolate_individual_translate(from, to, progress)
                .unwrap_or_else(|| if progress < 0.5 { from } else { to }.to_string()),
        );
    }
    if property == "scale" {
        return Some(
            interpolate_individual_scale(from, to, progress)
                .unwrap_or_else(|| if progress < 0.5 { from } else { to }.to_string()),
        );
    }
    if property == "rotate" {
        return Some(
            interpolate_individual_rotate(from, to, progress)
                .unwrap_or_else(|| if progress < 0.5 { from } else { to }.to_string()),
        );
    }
    if property == "offset-distance"
        && let Some(blended) = interpolate_offset_distance(from, to, progress)
    {
        return Some(blended);
    }
    if property == "offset-rotate" {
        return Some(
            interpolate_offset_rotate(from, to, progress)
                .unwrap_or_else(|| if progress < 0.5 { from } else { to }.to_string()),
        );
    }
    if property == "offset-anchor" {
        return Some(
            interpolate_offset_anchor(from, to, progress)
                .unwrap_or_else(|| if progress < 0.5 { from } else { to }.to_string()),
        );
    }
    if property == "offset-position" {
        return Some(
            interpolate_offset_position(from, to, progress)
                .unwrap_or_else(|| if progress < 0.5 { from } else { to }.to_string()),
        );
    }
    if property == "offset-path" {
        return Some(
            interpolate_offset_path(from, to, progress)
                .unwrap_or_else(|| if progress < 0.5 { from } else { to }.to_string()),
        );
    }
    if is_corner_radius_property(property)
        && let Some(blended) = interpolate_corner_radius(from, to, progress)
    {
        return Some(blended);
    }
    if property == "border-radius"
        && let Some(blended) = interpolate_border_radius(from, to, progress)
    {
        return Some(blended);
    }
    if is_transform_property(property)
        && let Some(blended) = interpolate_transform(from, to, progress)
    {
        return Some(blended);
    }
    if let Some(blended) = interpolate_tokens(from, to, progress) {
        return Some(if matches!(property, "z-index" | "order") {
            blended
                .parse::<f32>()
                .map_or(blended, |value| format!("{}", (value + 0.5).floor() as i32))
        } else {
            blended
        });
    }
    // a side that is a math function has no tokens to blend, so one around both is the blend
    if (from.ends_with(')') || to.ends_with(')'))
        && let (Some(from), Some(to)) = (length_term(from), length_term(to))
    {
        return Some(format!(
            "calc({from} * {} + {to} * {progress})",
            1.0 - progress
        ));
    }
    Some(if progress < 0.5 { from } else { to }.to_string())
}

// a value added onto the one below it, none for a kind of value that has no sum
pub(crate) fn add_values(property: &str, base: &str, value: &str) -> Option<String> {
    let (base, value) = (base.trim(), value.trim());
    if is_transform_property(property) || matches!(property, "filter" | "backdrop-filter") {
        return Some(match (base, value) {
            ("none", only) | (only, "none") => only.to_string(),
            _ => format!("{base} {value}"),
        });
    }
    match (tokenize(base)?.as_slice(), tokenize(value)?.as_slice()) {
        ([Token::Number(left, left_unit)], [Token::Number(right, right_unit)]) => {
            blend_numbers((left * 2.0, left_unit), (right * 2.0, right_unit), 0.5)
        }
        _ => None,
    }
}

// a length as a term of calc(), where a zero has to have its unit
fn length_term(value: &str) -> Option<&str> {
    let written = value.starts_with(|first: char| first.is_ascii_digit() || "+-.".contains(first));
    ((written || value.ends_with(')')) && crate::css::parse_length(value).is_some())
        .then_some(if value == "0" { "0px" } else { value })
}

fn interpolate_keyword_around_none(from: &str, to: &str, progress: f32) -> String {
    interpolate_keyword_around(from, to, "none", progress)
}

// per css display 4 and css transitions 2, none/hidden stays off during the active phase
fn interpolate_keyword_around(from: &str, to: &str, inactive: &str, progress: f32) -> String {
    let from_inactive = from.eq_ignore_ascii_case(inactive);
    let to_inactive = to.eq_ignore_ascii_case(inactive);
    let chosen = if from_inactive && !to_inactive {
        if progress >= 0.0 { to } else { from }
    } else if !from_inactive && to_inactive {
        if progress < 1.0 { from } else { to }
    } else if progress < 0.5 {
        from
    } else {
        to
    };
    chosen.to_string()
}

fn interpolate_visibility(from: &str, to: &str, progress: f32) -> String {
    let from_visible = from.eq_ignore_ascii_case("visible");
    let to_visible = to.eq_ignore_ascii_case("visible");
    let chosen = if from_visible && !to_visible {
        if progress < 1.0 { from } else { to }
    } else if !from_visible && to_visible {
        if progress > 0.0 { to } else { from }
    } else if progress < 0.5 {
        from
    } else {
        to
    };
    chosen.to_string()
}

fn is_transform_property(property: &str) -> bool {
    property == "transform"
}

fn is_corner_radius_property(property: &str) -> bool {
    matches!(
        property,
        "border-top-left-radius"
            | "border-top-right-radius"
            | "border-bottom-right-radius"
            | "border-bottom-left-radius"
    )
}

fn premul_mix(left: Color, right: Color, progress: f32) -> Color {
    let ratio = progress.clamp(0.0, 1.0);
    if left.alpha == 255 && right.alpha == 255 {
        return left.mix(right, ratio);
    }
    let a0 = f32::from(left.alpha) / 255.0;
    let a1 = f32::from(right.alpha) / 255.0;
    let alpha = a0 + (a1 - a0) * ratio;
    if alpha <= 1e-6 {
        return Color::transparent();
    }
    let inv = 1.0 / alpha;
    let channel = |c0: u8, c1: u8| {
        let premul = f32::from(c0) * a0 * (1.0 - ratio) + f32::from(c1) * a1 * ratio;
        (premul * inv).round().clamp(0.0, 255.0) as u8
    };
    Color::rgba(
        channel(left.red, right.red),
        channel(left.green, right.green),
        channel(left.blue, right.blue),
        (alpha * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

pub(crate) fn color_text(color: Color) -> String {
    format!(
        "#{:02x}{:02x}{:02x}{:02x}",
        color.red, color.green, color.blue, color.alpha
    )
}

fn matching_paren_end(value: &str, open: usize) -> Option<usize> {
    let mut depth = 0_usize;
    for (offset, byte) in value.as_bytes()[open..].iter().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(open + offset + 1);
                }
            }
            _ => {}
        }
    }
    None
}

fn tokenize(value: &str) -> Option<Vec<Token<'_>>> {
    let bytes = value.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let start = index;
        if byte.is_ascii_whitespace() {
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            tokens.push(Token::Text(" "));
            continue;
        }
        let starts_number = byte.is_ascii_digit()
            || (byte == b'.' && bytes.get(index + 1).is_some_and(u8::is_ascii_digit))
            || ((byte == b'-' || byte == b'+')
                && bytes
                    .get(index + 1)
                    .is_some_and(|next| next.is_ascii_digit() || *next == b'.'));
        if starts_number {
            index += 1;
            while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'.') {
                index += 1;
            }
            // an exponent only when digits follow, so units such as em stay units
            if index + 1 < bytes.len()
                && (bytes[index] == b'e' || bytes[index] == b'E')
                && (bytes[index + 1].is_ascii_digit()
                    || ((bytes[index + 1] == b'-' || bytes[index + 1] == b'+')
                        && bytes.get(index + 2).is_some_and(u8::is_ascii_digit)))
            {
                index += 2;
                while index < bytes.len() && bytes[index].is_ascii_digit() {
                    index += 1;
                }
            }
            let number = value[start..index].parse::<f32>().ok()?;
            let unit_start = index;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphabetic() || bytes[index] == b'%')
            {
                index += 1;
            }
            tokens.push(Token::Number(number, &value[unit_start..index]));
            continue;
        }
        if byte == b'#' {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_hexdigit() {
                index += 1;
            }
            tokens.push(Token::Color(Color::parse(&value[start..index])?));
            continue;
        }
        if byte.is_ascii_alphabetic() || byte == b'-' || byte == b'_' {
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric()
                    || bytes[index] == b'-'
                    || bytes[index] == b'_')
            {
                index += 1;
            }
            let word = &value[start..index];
            let lowered = word.to_ascii_lowercase();
            if bytes.get(index) == Some(&b'(')
                && matches!(
                    lowered.as_str(),
                    "rgb"
                        | "rgba"
                        | "hsl"
                        | "hsla"
                        | "hwb"
                        | "oklab"
                        | "oklch"
                        | "lab"
                        | "lch"
                        | "color"
                        | "color-mix"
                )
            {
                let close = matching_paren_end(value, index)?;
                tokens.push(Token::Color(Color::parse(&value[start..close])?));
                index = close;
                continue;
            }
            match Color::parse(word) {
                Some(color) if bytes.get(index) != Some(&b'(') => tokens.push(Token::Color(color)),
                _ => tokens.push(Token::Text(word)),
            }
            continue;
        }
        index += value[index..].chars().next()?.len_utf8();
        tokens.push(Token::Text(&value[start..index]));
    }
    Some(tokens)
}

fn interpolate_tokens(from: &str, to: &str, progress: f32) -> Option<String> {
    let start = tokenize(from)?;
    let end = tokenize(to)?;
    if start.len() != end.len() {
        return None;
    }
    let mut output = String::new();
    for (left, right) in start.into_iter().zip(end) {
        match (left, right) {
            (Token::Text(left), Token::Text(right)) if left.eq_ignore_ascii_case(right) => {
                output.push_str(left);
            }
            (Token::Color(left), Token::Color(right)) => {
                output.push_str(&color_text(premul_mix(left, right, progress)));
            }
            (Token::Number(left, left_unit), Token::Number(right, right_unit)) => {
                output.push_str(&blend_numbers(
                    (left, left_unit),
                    (right, right_unit),
                    progress,
                )?);
            }
            _ => return None,
        }
    }
    Some(output)
}

#[derive(Clone, Copy, Debug)]
enum ShadowColor {
    Explicit(Color),
    Current,
}

#[derive(Clone, Copy, Debug)]
struct ShadowItem<'a> {
    inset: bool,
    offset_x: (f32, &'a str),
    offset_y: (f32, &'a str),
    blur: (f32, &'a str),
    has_blur: bool,
    spread: (f32, &'a str),
    has_spread: bool,
    color: ShadowColor,
}

impl<'a> ShadowItem<'a> {
    fn ghost(inset: bool, has_blur: bool, has_spread: bool) -> Self {
        Self {
            inset,
            offset_x: (0.0, ""),
            offset_y: (0.0, ""),
            blur: (0.0, ""),
            has_blur,
            spread: (0.0, ""),
            has_spread,
            color: ShadowColor::Explicit(Color::transparent()),
        }
    }
}

fn parse_length_token(token: &str) -> Option<(f32, &str)> {
    let tokens = tokenize(token.trim())?;
    match tokens.as_slice() {
        [Token::Number(value, unit)]
            if unit.is_empty() && *value == 0.0 || is_length_unit(unit) =>
        {
            Some((*value, *unit))
        }
        _ => None,
    }
}

fn parse_shadow_item<'a>(item: &'a str, allow_inset_and_spread: bool) -> Option<ShadowItem<'a>> {
    let mut inset = false;
    let mut lengths = [(0.0_f32, ""); 4];
    let mut length_count = 0;
    let mut color = None;
    let max_lengths = if allow_inset_and_spread { 4 } else { 3 };
    for word in split_words(item) {
        if allow_inset_and_spread && word.eq_ignore_ascii_case("inset") && !inset {
            inset = true;
        } else if let Some(length) = parse_length_token(word) {
            if length_count >= max_lengths
                || length.1 == "%"
                || (length_count == 2 && length.0 < 0.0)
            {
                return None;
            }
            lengths[length_count] = length;
            length_count += 1;
        } else if color.is_none() {
            if word.eq_ignore_ascii_case("currentcolor") {
                color = Some(ShadowColor::Current);
            } else {
                color = Some(ShadowColor::Explicit(Color::parse(word)?));
            }
        } else {
            return None;
        }
    }
    if length_count < 2 {
        return None;
    }
    Some(ShadowItem {
        inset,
        offset_x: lengths[0],
        offset_y: lengths[1],
        blur: if length_count >= 3 {
            lengths[2]
        } else {
            (0.0, "")
        },
        has_blur: length_count >= 3,
        spread: if length_count >= 4 {
            lengths[3]
        } else {
            (0.0, "")
        },
        has_spread: length_count >= 4,
        color: color.unwrap_or(ShadowColor::Current),
    })
}

fn parse_shadow_list(value: &str, allow_inset_and_spread: bool) -> Option<Vec<ShadowItem<'_>>> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    split_top_level(trimmed)
        .into_iter()
        .map(|part| parse_shadow_item(part, allow_inset_and_spread))
        .collect()
}

fn blend_non_negative_length(
    (left, left_unit): (f32, &str),
    (right, right_unit): (f32, &str),
    progress: f32,
) -> Option<String> {
    let mix = |a: f32, b: f32| (a + (b - a) * progress).max(0.0);
    if left_unit.eq_ignore_ascii_case(right_unit) {
        return Some(format!("{}{left_unit}", mix(left, right)));
    }
    if left == 0.0 && left_unit.is_empty() {
        return Some(format!("{}{right_unit}", mix(0.0, right)));
    }
    if right == 0.0 && right_unit.is_empty() {
        return Some(format!("{}{left_unit}", mix(left, 0.0)));
    }
    blend_numbers((left, left_unit), (right, right_unit), progress)
}

fn blend_shadow_color(left: ShadowColor, right: ShadowColor, progress: f32) -> Option<String> {
    let ratio = progress.clamp(0.0, 1.0);
    match (left, right) {
        (ShadowColor::Explicit(a), ShadowColor::Explicit(b)) => {
            Some(color_text(premul_mix(a, b, ratio)))
        }
        (ShadowColor::Current, ShadowColor::Current) => None,
        (ShadowColor::Current, ShadowColor::Explicit(b)) => Some(format!(
            "color-mix(in srgb, currentcolor {}%, {} {}%)",
            (1.0 - ratio) * 100.0,
            color_text(b),
            ratio * 100.0
        )),
        (ShadowColor::Explicit(a), ShadowColor::Current) => Some(format!(
            "color-mix(in srgb, {} {}%, currentcolor {}%)",
            color_text(a),
            (1.0 - ratio) * 100.0,
            ratio * 100.0
        )),
    }
}

// per css transitions, shorter shadow lists pad with transparent zero shadows matching inset,
// while an inset mismatch between paired items makes the whole list animate discretely
fn interpolate_shadow_list(
    from: &str,
    to: &str,
    progress: f32,
    allow_inset_and_spread: bool,
) -> Option<String> {
    let start = parse_shadow_list(from, allow_inset_and_spread)?;
    let end = parse_shadow_list(to, allow_inset_and_spread)?;
    let count = start.len().max(end.len());
    if count == 0 {
        return Some("none".to_string());
    }
    let mut rendered = Vec::with_capacity(count);
    for index in 0..count {
        let (left, right) = match (start.get(index).copied(), end.get(index).copied()) {
            (Some(a), Some(b)) => {
                if a.inset != b.inset {
                    return None;
                }
                (a, b)
            }
            (Some(a), None) => (a, ShadowItem::ghost(a.inset, a.has_blur, a.has_spread)),
            (None, Some(b)) => (ShadowItem::ghost(b.inset, b.has_blur, b.has_spread), b),
            (None, None) => unreachable!(),
        };
        let x = blend_numbers(left.offset_x, right.offset_x, progress)?;
        let y = blend_numbers(left.offset_y, right.offset_y, progress)?;
        let emit_spread = allow_inset_and_spread && (left.has_spread || right.has_spread);
        let emit_blur = emit_spread || left.has_blur || right.has_blur;
        let mut parts = Vec::with_capacity(6);
        if left.inset {
            parts.push("inset".to_string());
        }
        parts.push(x);
        parts.push(y);
        if emit_blur {
            parts.push(blend_non_negative_length(left.blur, right.blur, progress)?);
        }
        if emit_spread {
            parts.push(blend_numbers(left.spread, right.spread, progress)?);
        }
        if let Some(color) = blend_shadow_color(left.color, right.color, progress) {
            parts.push(color);
        }
        rendered.push(parts.join(" "));
    }
    Some(rendered.join(", "))
}

fn interpolate_corner_radius(from: &str, to: &str, progress: f32) -> Option<String> {
    fn parse_pair(value: &str) -> Option<[(f32, &str); 2]> {
        let words = split_words(value);
        match words.as_slice() {
            [both] => {
                let len = parse_length_token(both)?;
                Some([len, len])
            }
            [h, v] => Some([parse_length_token(h)?, parse_length_token(v)?]),
            _ => None,
        }
    }
    let left = parse_pair(from)?;
    let right = parse_pair(to)?;
    let h = blend_non_negative_length(left[0], right[0], progress)?;
    let v = blend_non_negative_length(left[1], right[1], progress)?;
    Some(if h == v { h } else { format!("{h} {v}") })
}

fn expand_four_tokens<'a>(words: &[&'a str]) -> Option<[(f32, &'a str); 4]> {
    let parsed = words
        .iter()
        .map(|word| parse_length_token(word))
        .collect::<Option<Vec<_>>>()?;
    crate::border::expand(&parsed)
}

fn interpolate_border_radius(from: &str, to: &str, progress: f32) -> Option<String> {
    type RadiusAxes<'a> = ([(f32, &'a str); 4], [(f32, &'a str); 4]);
    fn parse_axes(value: &str) -> Option<RadiusAxes<'_>> {
        let (h_raw, v_raw) = match crate::grid::split_top_level_slash(value) {
            Some((h, v)) => (h, Some(v)),
            None => (value, None),
        };
        let h = expand_four_tokens(&split_words(h_raw))?;
        let v = match v_raw {
            Some(v) => expand_four_tokens(&split_words(v))?,
            None => h,
        };
        Some((h, v))
    }
    let (lh, lv) = parse_axes(from)?;
    let (rh, rv) = parse_axes(to)?;
    let mut h_out = Vec::with_capacity(4);
    let mut v_out = Vec::with_capacity(4);
    for i in 0..4 {
        h_out.push(blend_non_negative_length(lh[i], rh[i], progress)?);
        v_out.push(blend_non_negative_length(lv[i], rv[i], progress)?);
    }
    if h_out == v_out {
        Some(h_out.join(" "))
    } else {
        Some(format!("{} / {}", h_out.join(" "), v_out.join(" ")))
    }
}

fn angle_to_deg(value: f32, unit: &str) -> Option<f32> {
    match unit.to_ascii_lowercase().as_str() {
        "deg" => Some(value),
        "rad" => Some(value.to_degrees()),
        "grad" => Some(value * 0.9),
        "turn" => Some(value * 360.0),
        "" if value == 0.0 => Some(0.0),
        _ => None,
    }
}

fn clean_zero(v: f32) -> f32 {
    if v == 0.0 { 0.0 } else { v }
}

fn blend_numbers(
    (left, left_unit): (f32, &str),
    (right, right_unit): (f32, &str),
    progress: f32,
) -> Option<String> {
    let mix = |left: f32, right: f32| clean_zero(left + (right - left) * progress);
    if left_unit.eq_ignore_ascii_case(right_unit) {
        return Some(format!("{}{left_unit}", mix(left, right)));
    }
    // a bare zero takes the other side's unit
    if left == 0.0 && left_unit.is_empty() {
        return Some(format!("{}{right_unit}", mix(0.0, right)));
    }
    if right == 0.0 && right_unit.is_empty() {
        return Some(format!("{}{left_unit}", mix(left, 0.0)));
    }
    if let (Some(a), Some(b)) = (
        angle_to_deg(left, left_unit),
        angle_to_deg(right, right_unit),
    ) {
        return Some(format!("{}deg", mix(a, b)));
    }
    if is_length_unit(left_unit) && is_length_unit(right_unit) {
        let first = left * (1.0 - progress);
        let second = right * progress;
        let (sign, second) = if second < 0.0 {
            ('-', -second)
        } else {
            ('+', second)
        };
        return Some(format!(
            "calc({first}{left_unit} {sign} {second}{right_unit})"
        ));
    }
    None
}

fn interpolate_transform(from: &str, to: &str, progress: f32) -> Option<String> {
    let none = |value: &str| value.eq_ignore_ascii_case("none");
    let (from, to) = match (none(from), none(to)) {
        (true, false) => (identity_list(to)?, to.to_string()),
        (false, true) => (from.to_string(), identity_list(from)?),
        _ => (from.to_string(), to.to_string()),
    };
    if let Some(blended) = interpolate_tokens(&from, &to, progress) {
        return Some(blended);
    }
    let start = decompose(&affine_of(&from)?)?;
    let end = decompose(&affine_of(&to)?)?;
    Some(recompose(&start.blend(&end, progress)))
}

// the same functions as a list, each with arguments that leave the element unchanged
fn identity_list(list: &str) -> Option<String> {
    parse_transform_list(list)?;
    let mut output = Vec::new();
    for (name, arguments) in crate::transform::functions(list)? {
        let lowered = name.to_ascii_lowercase();
        let identity = match lowered.as_str() {
            "translate" | "translatex" | "translatey" | "translatez" | "translate3d" => {
                vec!["0px"; arguments.len()]
            }
            "scale" | "scalex" | "scaley" | "scalez" | "scale3d" => vec!["1"; arguments.len()],
            "rotate" | "rotatex" | "rotatey" | "rotatez" | "skew" | "skewx" | "skewy" => {
                vec!["0deg"; arguments.len()]
            }
            "rotate3d" => {
                let mut axis = arguments[..3].to_vec();
                axis.push("0deg");
                axis
            }
            "matrix" => vec!["1", "0", "0", "1", "0", "0"],
            "matrix3d" => vec![
                "1", "0", "0", "0", "0", "1", "0", "0", "0", "0", "1", "0", "0", "0", "0", "1",
            ],
            _ => return None,
        };
        output.push(format!("{name}({})", identity.join(", ")));
    }
    Some(output.join(" "))
}

// a 2D affine matrix [a, b, c, d, e, f], when every function is planar and in pixels
fn affine_of(list: &str) -> Option<[f32; 6]> {
    let ops = parse_transform_list(list)?;
    let mut matrix = Matrix::IDENTITY;
    for op in &ops {
        match op {
            TransformOp::Translate(x, y, z) => {
                if z.resolve(0.0, 16.0).unwrap_or(1.0) != 0.0 || !is_pixels(*x) || !is_pixels(*y) {
                    return None;
                }
            }
            TransformOp::Scale(_, _, z) if *z != 1.0 => return None,
            TransformOp::Rotate(x, y, _, _) if *x != 0.0 || *y != 0.0 => return None,
            TransformOp::Perspective(_) => return None,
            _ => {}
        }
        matrix = matrix.multiply(&op.matrix(0.0, 0.0, 16.0));
    }
    let m = matrix.0;
    let planar = [2, 3, 6, 7, 8, 9, 11, 14]
        .iter()
        .all(|&index| m[index].abs() < 1e-6)
        && (m[10] - 1.0).abs() < 1e-6
        && (m[15] - 1.0).abs() < 1e-6;
    planar.then_some([m[0], m[1], m[4], m[5], m[12], m[13]])
}

fn is_pixels(length: crate::css::Length) -> bool {
    matches!(length, crate::css::Length::Px(_))
}

// rotation, then a shear, then scale, the factoring CSS uses to blend 2D matrices
#[derive(Clone, Copy, Debug)]
struct Decomposed {
    translate: (f32, f32),
    angle: f32,
    shear: f32,
    scale: (f32, f32),
}

impl Decomposed {
    fn blend(&self, other: &Self, progress: f32) -> Self {
        let mix = |left: f32, right: f32| left + (right - left) * progress;
        // the shorter way round
        let mut end_angle = other.angle;
        while end_angle - self.angle > std::f32::consts::PI {
            end_angle -= std::f32::consts::TAU;
        }
        while self.angle - end_angle > std::f32::consts::PI {
            end_angle += std::f32::consts::TAU;
        }
        Self {
            translate: (
                mix(self.translate.0, other.translate.0),
                mix(self.translate.1, other.translate.1),
            ),
            angle: mix(self.angle, end_angle),
            shear: mix(self.shear, other.shear),
            scale: (
                mix(self.scale.0, other.scale.0),
                mix(self.scale.1, other.scale.1),
            ),
        }
    }
}

fn decompose([a, b, c, d, e, f]: &[f32; 6]) -> Option<Decomposed> {
    let scale_x = (a * a + b * b).sqrt();
    if scale_x < 1e-9 {
        return None;
    }
    let angle = b.atan2(*a);
    let (sine, cosine) = angle.sin_cos();
    let scale_y = -sine * c + cosine * d;
    let shear = if scale_y.abs() < 1e-9 {
        0.0
    } else {
        (cosine * c + sine * d) / scale_y
    };
    Some(Decomposed {
        translate: (*e, *f),
        angle,
        shear,
        scale: (scale_x, scale_y),
    })
}

fn recompose(parts: &Decomposed) -> String {
    // a pure translation stays a translate, which keeps the cheap visual offset path
    if parts.angle.abs() < 1e-6
        && parts.shear.abs() < 1e-6
        && (parts.scale.0 - 1.0).abs() < 1e-6
        && (parts.scale.1 - 1.0).abs() < 1e-6
    {
        return format!(
            "translate({}px, {}px)",
            parts.translate.0, parts.translate.1
        );
    }
    let (sine, cosine) = parts.angle.sin_cos();
    let (scale_x, scale_y) = parts.scale;
    let shear = parts.shear * scale_y;
    let a = cosine * scale_x;
    let b = sine * scale_x;
    let c = cosine * shear - sine * scale_y;
    let d = sine * shear + cosine * scale_y;
    format!(
        "matrix({a}, {b}, {c}, {d}, {}, {})",
        parts.translate.0, parts.translate.1
    )
}

fn split_clip_shape(value: &str) -> Option<(Option<&str>, &str, &str)> {
    let mut rbox = None;
    let mut shape = None;
    for word in crate::css::split_words(value.trim()) {
        let lower = word.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "border-box"
                | "padding-box"
                | "content-box"
                | "margin-box"
                | "fill-box"
                | "stroke-box"
                | "view-box"
        ) {
            if rbox.is_some() {
                return None;
            }
            rbox = Some(word);
            continue;
        }
        let (name, rest) = word.split_once('(')?;
        let args = rest.strip_suffix(')')?;
        if shape.is_some() {
            return None;
        }
        shape = Some((name, args));
    }
    let (name, args) = shape?;
    Some((rbox, name, args))
}

type ClipLen<'a> = (f32, &'a str);
type ClipInset<'a> = (Vec<ClipLen<'a>>, Option<Vec<&'a str>>);
type ClipRadiiPos<'a> = (Vec<ClipLen<'a>>, [ClipLen<'a>; 2]);
type ClipPolygon<'a> = (bool, Vec<[ClipLen<'a>; 2]>);

fn parse_clip_len(word: &str) -> Option<ClipLen<'_>> {
    match tokenize(word)?.as_slice() {
        [Token::Number(n, u)] => Some((*n, *u)),
        _ => None,
    }
}

fn split_clip_inset(s: &str) -> Option<ClipInset<'_>> {
    let words = crate::css::split_words(s);
    let round = words.iter().position(|w| w.eq_ignore_ascii_case("round"));
    let (e, r) = words.split_at(round.unwrap_or(words.len()));
    let edges = e
        .iter()
        .map(|w| parse_clip_len(w))
        .collect::<Option<Vec<_>>>()?;
    let radii = match r {
        [] => None,
        [_, rest @ ..] if !rest.is_empty() => Some(rest.to_vec()),
        _ => return None,
    };
    Some((edges, radii))
}

fn expand_four_lens<'a>(v: &[ClipLen<'a>]) -> Option<[ClipLen<'a>; 4]> {
    match v {
        [a] => Some([*a, *a, *a, *a]),
        [a, b] => Some([*a, *b, *a, *b]),
        [a, b, c] => Some([*a, *b, *c, *b]),
        [a, b, c, d] => Some([*a, *b, *c, *d]),
        _ => None,
    }
}

fn split_clip_circle_ellipse(s: &str, count: usize) -> Option<ClipRadiiPos<'_>> {
    let words = crate::css::split_words(s);
    let at = words.iter().position(|w| w.eq_ignore_ascii_case("at"));
    let (r_words, pos_words) = words.split_at(at.unwrap_or(words.len()));
    if r_words.len() != count {
        return None;
    }
    let radii = r_words
        .iter()
        .map(|w| parse_clip_len(w))
        .collect::<Option<Vec<_>>>()?;
    let pos = match pos_words {
        [] => [(50.0, "%"), (50.0, "%")],
        [_, p] => [parse_pos_word(p, true)?, (50.0, "%")],
        [_, px, py] => [parse_pos_word(px, true)?, parse_pos_word(py, false)?],
        _ => return None,
    };
    Some((radii, pos))
}

fn split_clip_polygon(s: &str) -> Option<ClipPolygon<'_>> {
    let mut parts = crate::css::split_top_level(s);
    let first = parts.first()?.trim().to_ascii_lowercase();
    let even_odd = first == "evenodd";
    if even_odd || first == "nonzero" {
        parts.remove(0);
    }
    let pts = parts
        .into_iter()
        .map(|p| {
            let w = crate::css::split_words(p);
            if w.len() != 2 {
                return None;
            }
            Some([parse_clip_len(w[0])?, parse_clip_len(w[1])?])
        })
        .collect::<Option<Vec<_>>>()?;
    (!pts.is_empty()).then_some((even_odd, pts))
}

fn interpolate_clip_path(from: &str, to: &str, progress: f32) -> Option<String> {
    let (rbox_a, name_a, args_a) = split_clip_shape(from)?;
    let (rbox_b, name_b, args_b) = split_clip_shape(to)?;
    if !name_a.eq_ignore_ascii_case(name_b) {
        return None;
    }
    let box_eq = match (rbox_a, rbox_b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (Some(a), None) | (None, Some(a)) => a.eq_ignore_ascii_case("border-box"),
    };
    if !box_eq {
        return None;
    }
    let prefix = rbox_a.or(rbox_b);
    let kind = name_a.to_ascii_lowercase();
    let blend_len = |a: (f32, &str), b: (f32, &str), non_neg: bool| -> Option<String> {
        if a.1.eq_ignore_ascii_case(b.1)
            || (a.0 == 0.0 && a.1.is_empty())
            || (b.0 == 0.0 && b.1.is_empty())
        {
            let unit = if a.1.is_empty() { b.1 } else { a.1 };
            let mut v = a.0 + (b.0 - a.0) * progress;
            if non_neg {
                v = v.max(0.0);
            }
            return Some(format!("{v}{unit}"));
        }
        blend_numbers(a, b, progress)
    };
    let body = match kind.as_str() {
        "inset" => {
            let (ea, ra) = split_clip_inset(args_a)?;
            let (eb, rb) = split_clip_inset(args_b)?;
            let fa = expand_four_lens(&ea)?;
            let fb = expand_four_lens(&eb)?;
            let mut out = (0..4)
                .map(|i| blend_len(fa[i], fb[i], false))
                .collect::<Option<Vec<_>>>()?
                .join(" ");
            if ra.is_some() || rb.is_some() {
                let rs_a = ra.map_or_else(|| "0px".to_string(), |r| r.join(" "));
                let rs_b = rb.map_or_else(|| "0px".to_string(), |r| r.join(" "));
                let blended_r = interpolate_border_radius(&rs_a, &rs_b, progress)?;
                out.push_str(" round ");
                out.push_str(&blended_r);
            }
            format!("inset({out})")
        }
        "circle" | "ellipse" => {
            let rcount = if kind == "circle" { 1 } else { 2 };
            let (ra, pa) = split_clip_circle_ellipse(args_a, rcount)?;
            let (rb, pb) = split_clip_circle_ellipse(args_b, rcount)?;
            let radii = (0..rcount)
                .map(|i| blend_len(ra[i], rb[i], true))
                .collect::<Option<Vec<_>>>()?
                .join(" ");
            let cx = blend_len(pa[0], pb[0], false)?;
            let cy = blend_len(pa[1], pb[1], false)?;
            format!("{kind}({radii} at {cx} {cy})")
        }
        "polygon" => {
            let (eo_a, pa) = split_clip_polygon(args_a)?;
            let (eo_b, pb) = split_clip_polygon(args_b)?;
            if eo_a != eo_b || pa.len() != pb.len() {
                return None;
            }
            let pts = pa
                .iter()
                .zip(pb.iter())
                .map(|(a, b)| {
                    Some(format!(
                        "{} {}",
                        blend_len(a[0], b[0], false)?,
                        blend_len(a[1], b[1], false)?
                    ))
                })
                .collect::<Option<Vec<_>>>()?
                .join(", ");
            if eo_a {
                format!("polygon(evenodd, {pts})")
            } else {
                format!("polygon({pts})")
            }
        }
        "xywh" => {
            let (ea, ra) = split_clip_inset(args_a)?;
            let (eb, rb) = split_clip_inset(args_b)?;
            if ea.len() != 4 || eb.len() != 4 {
                return None;
            }
            let mut out = (0..4)
                .map(|i| blend_len(ea[i], eb[i], i >= 2))
                .collect::<Option<Vec<_>>>()?
                .join(" ");
            if ra.is_some() || rb.is_some() {
                let rs_a = ra.map_or_else(|| "0px".to_string(), |r| r.join(" "));
                let rs_b = rb.map_or_else(|| "0px".to_string(), |r| r.join(" "));
                let blended_r = interpolate_border_radius(&rs_a, &rs_b, progress)?;
                out.push_str(" round ");
                out.push_str(&blended_r);
            }
            format!("xywh({out})")
        }
        "rect" => {
            let (ea, ra) = split_clip_rect(args_a)?;
            let (eb, rb) = split_clip_rect(args_b)?;
            let mut out = (0..4)
                .map(|i| blend_len(ea[i], eb[i], false))
                .collect::<Option<Vec<_>>>()?
                .join(" ");
            if ra.is_some() || rb.is_some() {
                let rs_a = ra.map_or_else(|| "0px".to_string(), |r| r.join(" "));
                let rs_b = rb.map_or_else(|| "0px".to_string(), |r| r.join(" "));
                let blended_r = interpolate_border_radius(&rs_a, &rs_b, progress)?;
                out.push_str(" round ");
                out.push_str(&blended_r);
            }
            format!("rect({out})")
        }
        _ => interpolate_tokens(from, to, progress)?,
    };
    Some(match prefix {
        Some(b) if !body.starts_with(b) => format!("{body} {b}"),
        _ => body,
    })
}

fn split_clip_rect(s: &str) -> Option<([ClipLen<'_>; 4], Option<Vec<&'_ str>>)> {
    let words = crate::css::split_words(s);
    let round = words.iter().position(|w| w.eq_ignore_ascii_case("round"));
    let (e, r) = words.split_at(round.unwrap_or(words.len()));
    if e.len() != 4 {
        return None;
    }
    let defaults = [(0.0, "%"), (100.0, "%"), (100.0, "%"), (0.0, "%")];
    let mut out = [(0.0, "px"); 4];
    for i in 0..4 {
        out[i] = if e[i].eq_ignore_ascii_case("auto") {
            defaults[i]
        } else {
            parse_clip_len(e[i])?
        };
    }
    let radii = match r {
        [] => None,
        [_, rest @ ..] if !rest.is_empty() => Some(rest.to_vec()),
        _ => return None,
    };
    Some((out, radii))
}

fn parse_length_or_calc(word: &str) -> Option<(f32, f32)> {
    parse_length_pct_terms(word)
}

fn blend_length_strings(a: &str, b: &str, progress: f32) -> Option<String> {
    if let (Some((ax, ap)), Some((bx, bp))) = (parse_length_or_calc(a), parse_length_or_calc(b)) {
        return Some(format_length_pct_terms(
            ax + (bx - ax) * progress,
            ap + (bp - ap) * progress,
        ));
    }
    interpolate_tokens(a, b, progress)
}

fn interpolate_individual_translate(from: &str, to: &str, progress: f32) -> Option<String> {
    fn components(value: &str) -> Option<[&str; 3]> {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("none") {
            return Some(["0px", "0px", "0px"]);
        }
        let words = split_words(trimmed);
        match words.as_slice() {
            [x] => Some([x, "0px", "0px"]),
            [x, y] => Some([x, y, "0px"]),
            [x, y, z] => {
                crate::transform::parse_z_length(z)?;
                Some([x, y, z])
            }
            _ => None,
        }
    }
    let [ax, ay, az] = components(from)?;
    let [bx, by, bz] = components(to)?;
    let x = blend_length_strings(ax, bx, progress)?;
    let y = blend_length_strings(ay, by, progress)?;
    let z = blend_length_strings(az, bz, progress)?;
    if z == "0px" || z == "0" {
        if y == "0px" || y == "0" {
            Some(x)
        } else {
            Some(format!("{x} {y}"))
        }
    } else {
        Some(format!("{x} {y} {z}"))
    }
}

fn interpolate_individual_scale(from: &str, to: &str, progress: f32) -> Option<String> {
    fn factor(word: &str) -> Option<f32> {
        crate::css::math::eval_number(word)
            .or_else(|| crate::css::math::eval_percentage(word).map(|p| p / 100.0))
            .filter(|v| v.is_finite())
    }
    fn components(value: &str) -> Option<[f32; 3]> {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("none") {
            return Some([1.0, 1.0, 1.0]);
        }
        let words = split_words(trimmed);
        match words.as_slice() {
            [both] => {
                let s = factor(both)?;
                Some([s, s, 1.0])
            }
            [x, y] => Some([factor(x)?, factor(y)?, 1.0]),
            [x, y, z] => Some([factor(x)?, factor(y)?, factor(z)?]),
            _ => None,
        }
    }
    let a = components(from)?;
    let b = components(to)?;
    let sx = clean_zero(a[0] + (b[0] - a[0]) * progress);
    let sy = clean_zero(a[1] + (b[1] - a[1]) * progress);
    let sz = clean_zero(a[2] + (b[2] - a[2]) * progress);
    if (sz - 1.0).abs() < 1e-6 {
        if (sx - sy).abs() < 1e-6 {
            Some(format!("{sx}"))
        } else {
            Some(format!("{sx} {sy}"))
        }
    } else {
        Some(format!("{sx} {sy} {sz}"))
    }
}

fn parse_rotate_axis_angle(value: &str) -> Option<((f32, f32, f32), f32, bool)> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(((0.0, 0.0, 1.0), 0.0, true));
    }
    let words = split_words(trimmed);
    let axis_word = |w: &str| match w.to_ascii_lowercase().as_str() {
        "x" => Some((1.0, 0.0, 0.0)),
        "y" => Some((0.0, 1.0, 0.0)),
        "z" => Some((0.0, 0.0, 1.0)),
        _ => None,
    };
    let num = |w: &str| crate::css::math::eval_number(w).filter(|v| v.is_finite());
    let (axis, rad) = match words.as_slice() {
        [a] => ((0.0, 0.0, 1.0), crate::transform::parse_angle(a)?),
        [a, b] => {
            if let Some(ax) = axis_word(a) {
                (ax, crate::transform::parse_angle(b)?)
            } else {
                let ax = axis_word(b)?;
                (ax, crate::transform::parse_angle(a)?)
            }
        }
        [a, b, c, d] => {
            if let Some(ang) = crate::transform::parse_angle(d)
                && let (Some(x), Some(y), Some(z)) = (num(a), num(b), num(c))
            {
                ((x, y, z), ang)
            } else if let Some(ang) = crate::transform::parse_angle(a)
                && let (Some(x), Some(y), Some(z)) = (num(b), num(c), num(d))
            {
                ((x, y, z), ang)
            } else {
                return None;
            }
        }
        _ => return None,
    };
    let len = (axis.0 * axis.0 + axis.1 * axis.1 + axis.2 * axis.2).sqrt();
    if len <= 1e-7 {
        return Some(((0.0, 0.0, 1.0), 0.0, true));
    }
    Some(((axis.0 / len, axis.1 / len, axis.2 / len), rad, false))
}

fn axis_angle_to_quat(axis: (f32, f32, f32), rad: f32) -> [f32; 4] {
    let (s, c) = (rad * 0.5).sin_cos();
    [axis.0 * s, axis.1 * s, axis.2 * s, c]
}

fn interpolate_individual_rotate(from: &str, to: &str, progress: f32) -> Option<String> {
    let (mut ax_a, ang_a, a_none) = parse_rotate_axis_angle(from)?;
    let (mut ax_b, mut ang_b, b_none) = parse_rotate_axis_angle(to)?;
    if a_none && b_none {
        return Some("0deg".to_string());
    }
    if a_none {
        ax_a = ax_b;
    } else if b_none {
        ax_b = ax_a;
    }
    let dot = ax_a.0 * ax_b.0 + ax_a.1 * ax_b.1 + ax_a.2 * ax_b.2;
    let format_axis_deg = |ax: (f32, f32, f32), deg: f32| -> String {
        let deg = clean_zero(deg);
        if ax.0.abs() < 1e-5 && ax.1.abs() < 1e-5 && (ax.2 - 1.0).abs() < 1e-5 {
            format!("{deg}deg")
        } else {
            format!(
                "{} {} {} {deg}deg",
                clean_zero(ax.0),
                clean_zero(ax.1),
                clean_zero(ax.2)
            )
        }
    };
    if dot > 0.9999 {
        let rad = ang_a + (ang_b - ang_a) * progress;
        return Some(format_axis_deg(ax_a, rad.to_degrees()));
    }
    if dot < -0.9999 {
        ang_b = -ang_b;
        let rad = ang_a + (ang_b - ang_a) * progress;
        return Some(format_axis_deg(ax_a, rad.to_degrees()));
    }
    // different 3d axes interpolate via unit quaternion slerp per css transforms 2
    let qa = axis_angle_to_quat(ax_a, ang_a);
    let mut qb = axis_angle_to_quat(ax_b, ang_b);
    let mut qdot = qa[0] * qb[0] + qa[1] * qb[1] + qa[2] * qb[2] + qa[3] * qb[3];
    if qdot < 0.0 {
        for c in &mut qb {
            *c = -*c;
        }
        qdot = -qdot;
    }
    let q = if qdot > 0.9995 {
        let mut r = [
            qa[0] + (qb[0] - qa[0]) * progress,
            qa[1] + (qb[1] - qa[1]) * progress,
            qa[2] + (qb[2] - qa[2]) * progress,
            qa[3] + (qb[3] - qa[3]) * progress,
        ];
        let n = (r[0] * r[0] + r[1] * r[1] + r[2] * r[2] + r[3] * r[3]).sqrt();
        if n > 1e-7 {
            for c in &mut r {
                *c /= n;
            }
        }
        r
    } else {
        let theta = qdot.clamp(-1.0, 1.0).acos();
        let sin_t = theta.sin();
        let w0 = ((1.0 - progress) * theta).sin() / sin_t;
        let w1 = (progress * theta).sin() / sin_t;
        [
            qa[0] * w0 + qb[0] * w1,
            qa[1] * w0 + qb[1] * w1,
            qa[2] * w0 + qb[2] * w1,
            qa[3] * w0 + qb[3] * w1,
        ]
    };
    let sin_half = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2]).sqrt();
    if sin_half < 1e-6 {
        return Some("0deg".to_string());
    }
    let angle = 2.0 * sin_half.atan2(q[3]);
    let axis = (q[0] / sin_half, q[1] / sin_half, q[2] / sin_half);
    Some(format_axis_deg(axis, angle.to_degrees()))
}

fn interpolate_offset_distance(from: &str, to: &str, progress: f32) -> Option<String> {
    crate::transform::parse_offset_distance(from)?;
    crate::transform::parse_offset_distance(to)?;
    blend_length_strings(from, to, progress)
}

fn interpolate_offset_rotate(from: &str, to: &str, progress: f32) -> Option<String> {
    use crate::transform::OffsetRotate;
    let a = crate::transform::parse_offset_rotate(from)?;
    let b = crate::transform::parse_offset_rotate(to)?;
    match (a, b) {
        (OffsetRotate::Auto(ra), OffsetRotate::Auto(rb)) => {
            let deg = clean_zero((ra + (rb - ra) * progress).to_degrees());
            if deg.abs() < 1e-6 {
                Some("auto".to_string())
            } else {
                Some(format!("auto {deg}deg"))
            }
        }
        (OffsetRotate::Fixed(ra), OffsetRotate::Fixed(rb)) => {
            let deg = clean_zero((ra + (rb - ra) * progress).to_degrees());
            Some(format!("{deg}deg"))
        }
        _ => None,
    }
}

fn blend_position_lengths(
    a: (crate::css::Length, crate::css::Length),
    b: (crate::css::Length, crate::css::Length),
    progress: f32,
) -> Option<String> {
    let blend_one = |la: crate::css::Length, lb: crate::css::Length| -> Option<String> {
        let ta = la.as_terms()?;
        let tb = lb.as_terms()?;
        if ta.relative() || tb.relative() {
            return None;
        }
        Some(format_length_pct_terms(
            ta.px + (tb.px - ta.px) * progress,
            ta.percent + (tb.percent - ta.percent) * progress,
        ))
    };
    Some(format!("{} {}", blend_one(a.0, b.0)?, blend_one(a.1, b.1)?))
}

fn interpolate_offset_anchor(from: &str, to: &str, progress: f32) -> Option<String> {
    use crate::transform::OffsetAnchor;
    match (
        crate::transform::parse_offset_anchor(from)?,
        crate::transform::parse_offset_anchor(to)?,
    ) {
        (OffsetAnchor::Position(ax, ay), OffsetAnchor::Position(bx, by)) => {
            blend_position_lengths((ax, ay), (bx, by), progress)
        }
        _ => None,
    }
}

fn interpolate_offset_position(from: &str, to: &str, progress: f32) -> Option<String> {
    use crate::transform::OffsetPosition;
    match (
        crate::transform::parse_offset_position(from)?,
        crate::transform::parse_offset_position(to)?,
    ) {
        (OffsetPosition::Position(ax, ay), OffsetPosition::Position(bx, by)) => {
            blend_position_lengths((ax, ay), (bx, by), progress)
        }
        _ => None,
    }
}

fn ray_size_name(size: crate::transform::RaySize) -> &'static str {
    use crate::transform::RaySize;
    match size {
        RaySize::ClosestSide => "closest-side",
        RaySize::ClosestCorner => "closest-corner",
        RaySize::FarthestSide => "farthest-side",
        RaySize::FarthestCorner => "farthest-corner",
        RaySize::Sides => "sides",
    }
}

fn interpolate_offset_path(from: &str, to: &str, progress: f32) -> Option<String> {
    use crate::transform::OffsetPath;
    let a = crate::transform::parse_offset_path(from)?;
    let b = crate::transform::parse_offset_path(to)?;
    match (&a, &b) {
        (
            OffsetPath::Ray {
                angle: ang_a,
                size: sz_a,
                contain: c_a,
                position: pos_a,
            },
            OffsetPath::Ray {
                angle: ang_b,
                size: sz_b,
                contain: c_b,
                position: pos_b,
            },
        ) if sz_a == sz_b && c_a == c_b => {
            let deg = clean_zero((ang_a + (ang_b - ang_a) * progress).to_degrees());
            let mut out = format!("ray({deg}deg {}", ray_size_name(*sz_a));
            if *c_a {
                out.push_str(" contain");
            }
            match (pos_a, pos_b) {
                (Some(pa), Some(pb)) => {
                    out.push_str(" at ");
                    out.push_str(&blend_position_lengths(*pa, *pb, progress)?);
                }
                (None, None) => {}
                _ => return None,
            }
            out.push(')');
            Some(out)
        }
        (OffsetPath::Path { segments: sa }, OffsetPath::Path { segments: sb })
            if sa.len() == sb.len() =>
        {
            use crate::svg::Segment;
            let mix = |u: f32, v: f32| clean_zero(u + (v - u) * progress);
            let mut d = String::new();
            for (l, r) in sa.iter().zip(sb.iter()) {
                if !d.is_empty() {
                    d.push(' ');
                }
                match (*l, *r) {
                    (Segment::Move(p0), Segment::Move(p1)) => {
                        d.push_str(&format!("M {} {}", mix(p0.0, p1.0), mix(p0.1, p1.1)));
                    }
                    (Segment::Line(p0), Segment::Line(p1)) => {
                        d.push_str(&format!("L {} {}", mix(p0.0, p1.0), mix(p0.1, p1.1)));
                    }
                    (Segment::Cubic(a1, a2, a3), Segment::Cubic(b1, b2, b3)) => {
                        d.push_str(&format!(
                            "C {} {} {} {} {} {}",
                            mix(a1.0, b1.0),
                            mix(a1.1, b1.1),
                            mix(a2.0, b2.0),
                            mix(a2.1, b2.1),
                            mix(a3.0, b3.0),
                            mix(a3.1, b3.1)
                        ));
                    }
                    (Segment::Close, Segment::Close) => d.push('Z'),
                    _ => return None,
                }
            }
            Some(format!("path(\"{d}\")"))
        }
        (OffsetPath::Shape { .. }, OffsetPath::Shape { .. }) => {
            interpolate_clip_path(from, to, progress)
        }
        _ => None,
    }
}

fn parse_pos_word(word: &str, horizontal: bool) -> Option<(f32, &str)> {
    match word.to_ascii_lowercase().as_str() {
        "left" if horizontal => Some((0.0, "%")),
        "right" if horizontal => Some((100.0, "%")),
        "top" if !horizontal => Some((0.0, "%")),
        "bottom" if !horizontal => Some((100.0, "%")),
        "center" => Some((50.0, "%")),
        _ => match tokenize(word)?.as_slice() {
            [Token::Number(n, u)] => Some((*n, *u)),
            _ => None,
        },
    }
}

fn parse_length_pct_terms(value: &str) -> Option<(f32, f32)> {
    let len = crate::css::parse_length(value.trim())?;
    let terms = len.as_terms()?;
    if terms.relative() {
        return None;
    }
    Some((terms.px, terms.percent))
}

fn format_length_pct_terms(px: f32, pct: f32) -> String {
    let px = clean_zero(px);
    let pct = clean_zero(pct);
    if pct.abs() < 1e-6 {
        format!("{px}px")
    } else if px.abs() < 1e-6 {
        format!("{pct}%")
    } else if px < 0.0 {
        format!("calc({pct}% - {}px)", -px)
    } else {
        format!("calc({pct}% + {px}px)")
    }
}

fn interpolate_syntax_component(
    component: &crate::css::SyntaxComponent,
    from: &str,
    to: &str,
    progress: f32,
) -> Option<String> {
    use crate::css::SyntaxComponent;
    let (from, to) = (from.trim(), to.trim());
    match component {
        SyntaxComponent::Number => {
            let a = crate::css::parse_registered_number(from)?;
            let b = crate::css::parse_registered_number(to)?;
            Some(format!("{}", clean_zero(a + (b - a) * progress)))
        }
        SyntaxComponent::Integer => {
            let a = crate::css::parse_registered_number(from)?;
            let b = crate::css::parse_registered_number(to)?;
            let rounded = (a + (b - a) * progress).round() as i64;
            Some(format!("{rounded}"))
        }
        SyntaxComponent::Percentage => {
            let a = crate::css::parse_registered_percentage(from)?;
            let b = crate::css::parse_registered_percentage(to)?;
            Some(format!("{}%", clean_zero(a + (b - a) * progress)))
        }
        SyntaxComponent::Angle => {
            let a = crate::css::parse_registered_angle_deg(from)?;
            let b = crate::css::parse_registered_angle_deg(to)?;
            Some(format!("{}deg", clean_zero(a + (b - a) * progress)))
        }
        SyntaxComponent::Length => {
            if let (Some((ax, ap)), Some((bx, bp))) =
                (parse_length_pct_terms(from), parse_length_pct_terms(to))
                && ap == 0.0
                && bp == 0.0
            {
                return Some(format!("{}px", clean_zero(ax + (bx - ax) * progress)));
            }
            interpolate_tokens(from, to, progress)
        }
        SyntaxComponent::LengthPercentage => {
            if let (Some((ax, ap)), Some((bx, bp))) =
                (parse_length_pct_terms(from), parse_length_pct_terms(to))
            {
                return Some(format_length_pct_terms(
                    ax + (bx - ax) * progress,
                    ap + (bp - ap) * progress,
                ));
            }
            interpolate_tokens(from, to, progress)
        }
        SyntaxComponent::Color => {
            let start = Color::parse(from)?;
            let end = Color::parse(to)?;
            Some(color_text(premul_mix(start, end, progress)))
        }
        SyntaxComponent::TransformFunction => interpolate_transform(from, to, progress),
        SyntaxComponent::Time => {
            let a = crate::css::parse_registered_time_ms(from)?;
            let b = crate::css::parse_registered_time_ms(to)?;
            Some(format!("{}ms", clean_zero(a + (b - a) * progress)))
        }
        SyntaxComponent::CustomIdent | SyntaxComponent::Ident(_) => None,
    }
}

pub(crate) fn interpolate_custom_property(
    syntax: Option<&crate::css::PropertySyntax>,
    from: &str,
    to: &str,
    progress: f32,
) -> String {
    let (from, to) = (from.trim(), to.trim());
    if from == to {
        return from.to_string();
    }
    let discrete = || if progress < 0.5 { from } else { to }.to_string();
    let Some(syntax) = syntax else {
        return discrete();
    };
    match syntax {
        crate::css::PropertySyntax::Universal => discrete(),
        crate::css::PropertySyntax::Component(comp) => {
            interpolate_syntax_component(comp, from, to, progress).unwrap_or_else(discrete)
        }
        crate::css::PropertySyntax::Alternation(comps) => comps
            .iter()
            .find_map(|comp| interpolate_syntax_component(comp, from, to, progress))
            .unwrap_or_else(discrete),
        crate::css::PropertySyntax::List(comp, mult) => {
            let (left, right, sep) = match mult {
                crate::css::SyntaxMultiplier::Space => (split_words(from), split_words(to), " "),
                crate::css::SyntaxMultiplier::Comma => {
                    (split_top_level(from), split_top_level(to), ", ")
                }
            };
            if left.len() != right.len() || left.is_empty() {
                return discrete();
            }
            left.into_iter()
                .zip(right)
                .map(|(a, b)| interpolate_syntax_component(comp, a, b, progress))
                .collect::<Option<Vec<_>>>()
                .map_or_else(discrete, |parts| parts.join(sep))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(property: &str, from: &str, to: &str, progress: f32) -> String {
        interpolate_value(property, from, to, progress).expect("a value always comes back")
    }

    #[test]
    fn matching_shapes_blend_number_by_number() {
        assert_eq!(at("width", "10px", "30px", 0.5), "20px");
        assert_eq!(at("opacity", "0", "1", 0.25), "0.25");
        assert_eq!(
            at("box-shadow", "0 2px 4px #000000", "0 6px 12px #ff0000", 0.5),
            "0 4px 8px #800000ff"
        );
        assert_eq!(
            at(
                "background",
                "linear-gradient(90deg, #000000, #ffffff)",
                "linear-gradient(270deg, #ffffff, #000000)",
                0.5
            ),
            "linear-gradient(180deg, #808080ff, #808080ff)"
        );
        assert_eq!(at("margin", "0 0", "10px 20px", 0.5), "5px 10px");
        assert_eq!(at("margin", "0", "10px 20px", 0.5), "10px 20px");
        assert_eq!(at("margin", "0 auto", "10px auto", 0.5), "5px auto");
    }

    #[test]
    fn mixed_units_meet_in_calc_and_mismatches_switch_halfway() {
        assert_eq!(at("left", "10px", "50%", 0.5), "calc(5px + 25%)");
        assert_eq!(at("height", "0px", "100dvh", 0.5), "calc(0px + 50dvh)");
        assert_eq!(at("display", "block", "flex", 0.4), "block");
        assert_eq!(at("display", "block", "flex", 0.6), "flex");
        assert_eq!(at("z-index", "1", "4", 0.5), "3");
        assert_eq!(at("order", "-2", "-1", 0.5), "-1");
    }

    #[test]
    fn transforms_blend_by_function_or_by_decomposed_matrix() {
        assert_eq!(
            at("transform", "rotate(0deg)", "rotate(90deg)", 0.5),
            "rotate(45deg)"
        );
        assert_eq!(at("transform", "none", "scale(2)", 0.5), "scale(1.5)");
        assert_eq!(
            at("transform", "translateX(10px) rotate(0)", "none", 0.5),
            "translateX(5px) rotate(0deg)"
        );
        let blended = at("transform", "rotate(0deg)", "scale(2) rotate(180deg)", 0.5);
        let parsed = affine_of(&blended).expect("a matrix comes back");
        // halfway the element has turned a quarter and grown by half
        assert!(
            parsed[0].abs() < 1e-4 && (parsed[1].abs() - 1.5).abs() < 1e-4,
            "{blended}"
        );
        let start = at(
            "transform",
            "translate(4px, 2px) rotate(30deg)",
            "skewX(20deg) scale(3)",
            0.0,
        );
        let matrix = affine_of(&start).unwrap();
        let expected = affine_of("translate(4px, 2px) rotate(30deg)").unwrap();
        for (left, right) in matrix.iter().zip(expected) {
            assert!((left - right).abs() < 1e-4, "{start}");
        }
    }

    #[test]
    fn box_shadows_interpolate_across_different_lengths_none_order_and_inset() {
        assert_eq!(
            at(
                "box-shadow",
                "0 2px 4px #000000",
                "0 6px 12px 4px #ff0000, inset 2px 4px 8px #00ff00",
                0.5
            ),
            "0 4px 8px 2px #800000ff, inset 1px 2px 4px #00ff0080"
        );
        assert_eq!(
            at("box-shadow", "none", "4px 8px 12px 2px #ff0000", 0.5),
            "2px 4px 6px 1px #ff000080"
        );
        assert_eq!(
            at("box-shadow", "inset 4px 8px #0000ff", "none", 0.5),
            "inset 2px 4px #0000ff80"
        );
        assert_eq!(
            at("box-shadow", "#000000 0px 2px", "4px 6px 8px #ff0000", 0.5),
            "2px 4px 4px #800000ff"
        );
        // inset mismatch falls back to discrete switch at midpoint
        assert_eq!(
            at(
                "box-shadow",
                "0 2px 4px #000000",
                "inset 0 2px 4px #ff0000",
                0.25
            ),
            "0 2px 4px #000000"
        );
        assert_eq!(
            at(
                "box-shadow",
                "0 2px 4px #000000",
                "inset 0 2px 4px #ff0000",
                0.75
            ),
            "inset 0 2px 4px #ff0000"
        );
        // negative overshoot clamps blur to zero
        assert_eq!(
            at(
                "box-shadow",
                "0px 0px 4px #000000",
                "0px 0px 0px #000000",
                1.5
            ),
            "0px 0px 0px #000000ff"
        );
        // currentcolor shadow fades against transparent ghost via color-mix
        let faded = at("box-shadow", "none", "4px 8px 12px", 0.5);
        assert!(
            faded.starts_with("2px 4px 6px color-mix(in srgb,"),
            "{faded}"
        );
    }

    #[test]
    fn text_shadows_and_corner_radii_interpolate_across_shapes() {
        assert_eq!(
            at(
                "text-shadow",
                "2px 4px #000000",
                "6px 8px 4px #ff0000, 0px 2px 6px #0000ff",
                0.5
            ),
            "4px 6px 2px #800000ff, 0px 1px 3px #0000ff80"
        );
        assert_eq!(
            at("border-top-left-radius", "10px", "20px 30px", 0.5),
            "15px 20px"
        );
        assert_eq!(
            at("border-radius", "10px", "20px 30px / 4px 8px", 0.5),
            "15px 20px 15px 20px / 7px 9px 7px 9px"
        );
    }

    #[test]
    fn shadows_reject_percentage_lengths_and_negative_blur() {
        // percentage lengths and negative blur are invalid in css shadows and fall back to discrete
        assert_eq!(
            at("box-shadow", "10% 2px #000000", "20% 4px #ff0000", 0.25),
            "10% 2px #000000"
        );
        assert_eq!(
            at("box-shadow", "10% 2px #000000", "20% 4px #ff0000", 0.75),
            "20% 4px #ff0000"
        );
        assert_eq!(
            at(
                "text-shadow",
                "0px 2px 5% #000000",
                "4px 6px 10% #ff0000",
                0.25
            ),
            "0px 2px 5% #000000"
        );
        assert_eq!(
            at(
                "box-shadow",
                "0px 2px -4px #000000",
                "4px 6px 4px #ff0000",
                0.25
            ),
            "0px 2px -4px #000000"
        );
    }

    #[test]
    fn individual_transforms_interpolate_none_arities_and_3d_axes() {
        assert_eq!(at("translate", "none", "20px 40px", 0.5), "10px 20px");
        assert_eq!(
            at("translate", "10px", "30px 20px 10px", 0.5),
            "20px 10px 5px"
        );
        assert_eq!(at("scale", "none", "3", 0.5), "2");
        assert_eq!(at("scale", "100% 2", "200% 4", 0.5), "1.5 3");
        assert_eq!(at("rotate", "none", "90deg", 0.5), "45deg");
        assert_eq!(at("rotate", "x 0deg", "x 180deg", 0.5), "1 0 0 90deg");
        let slerp = at("rotate", "x 90deg", "y 90deg", 0.5);
        assert!(
            slerp.ends_with("deg") && slerp.split_whitespace().count() == 4,
            "3d axis slerp should emit axis+angle, got {slerp}"
        );
    }

    #[test]
    fn motion_path_properties_interpolate_smoothly() {
        assert_eq!(at("offset-distance", "0%", "100%", 0.25), "25%");
        assert_eq!(at("offset-distance", "10px", "50%", 0.5), "calc(25% + 5px)");
        assert_eq!(at("offset-rotate", "auto", "auto 90deg", 0.5), "auto 45deg");
        assert_eq!(at("offset-rotate", "0deg", "180deg", 0.5), "90deg");
        assert_eq!(at("offset-rotate", "auto", "reverse", 0.5), "auto 90deg");
        assert_eq!(at("offset-anchor", "0% 0%", "100% 50%", 0.5), "50% 25%");
        assert_eq!(
            at("offset-position", "10px 20px", "30px 60px", 0.5),
            "20px 40px"
        );
        assert_eq!(
            at(
                "offset-path",
                "ray(0deg closest-side at 10px 20px)",
                "ray(90deg closest-side at 50px 60px)",
                0.5
            ),
            "ray(45deg closest-side at 30px 40px)"
        );
        assert_eq!(
            at(
                "offset-path",
                r#"path("M 0 0 L 100 0")"#,
                r#"path("M 20 40 L 140 80")"#,
                0.5
            ),
            r#"path("M 10 20 L 120 40")"#
        );
        assert_eq!(
            at(
                "offset-path",
                "circle(20px at 10px 10px)",
                "circle(60px at 50px 90px)",
                0.5
            ),
            "circle(40px at 30px 50px)"
        );
        assert_eq!(
            at(
                "offset-path",
                "xywh(0px 10px 100px 40px)",
                "xywh(20px 30px 140px 80px)",
                0.5
            ),
            "xywh(10px 20px 120px 60px)"
        );
    }
}
