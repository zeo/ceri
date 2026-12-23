// how cssom writes the value a declaration was given: numbers without needless digits, a length
// for a bare zero, legacy colors as rgb(), and shorthands without the parts that repeat
use super::geometry::{color_text, css_number, shortest_sides};
use crate::css::{parse_color, split_top_level, split_words};

struct Function<'a> {
    name: &'a str,
    // where its arguments start in the written text, and the commas read so far
    start: usize,
    commas: usize,
}

pub(super) fn value_text(property: &str, value: &str) -> String {
    let lower = value.to_ascii_lowercase();
    if property.starts_with("--")
        || property == "unicode-range"
        || ["var(", "env(", "attr("]
            .iter()
            .any(|substituted| lower.contains(substituted))
    {
        return value.to_string();
    }
    let text = tokens(property, value);
    match property {
        "flex" => flex(&text).unwrap_or(text),
        "opacity" => match text.strip_suffix('%').map(str::parse::<f64>) {
            Some(Ok(percent)) => number_text(percent / 100.0),
            _ => text,
        },
        "box-shadow" | "text-shadow" => layers(&text, shadow),
        "background-size" | "mask-size" => layers(&text, |layer| match layer {
            "auto" | "cover" | "contain" => layer.to_string(),
            _ if one_word(layer) => format!("{layer} auto"),
            _ => layer.to_string(),
        }),
        "background-position"
        | "mask-position"
        | "object-position"
        | "perspective-origin"
        | "transform-origin" => layers(&text, |layer| match layer {
            "top" | "bottom" => format!("center {layer}"),
            _ if one_word(layer) => format!("{layer} center"),
            _ => layer.to_string(),
        }),
        "border-radius" if text.contains('(') => text,
        "border-radius" => {
            let halves: Vec<String> = text.split(" / ").map(without_repeats).collect();
            match &halves[..] {
                [across, down] if across == down => across.clone(),
                _ => halves.join(" / "),
            }
        }
        _ if repeats(property) => without_repeats(&text),
        _ => text,
    }
}

fn one_word(text: &str) -> bool {
    split_words(text).len() == 1 && crate::css::css_wide_keyword(text).is_none()
}

fn layers(text: &str, write: impl Fn(&str) -> String) -> String {
    let layers: Vec<String> = split_top_level(text)
        .into_iter()
        .map(|layer| write(layer.trim()))
        .collect();
    layers.join(", ")
}

// a shadow's color ahead of its lengths, and the inset keyword after them
fn shadow(text: &str) -> String {
    let mut words = split_words(text);
    words.sort_by_key(|word| match word {
        word if word.eq_ignore_ascii_case("inset") => 2,
        word if is_color(word) => 0,
        _ => 1,
    });
    words.join(" ")
}

fn is_color(word: &str) -> bool {
    word.eq_ignore_ascii_case("currentcolor") || parse_color(word).is_some()
}

fn flex(text: &str) -> Option<String> {
    let number = |word: &str| word.parse::<f64>().is_ok();
    Some(match split_words(text)[..] {
        ["none"] => "0 0 auto".to_string(),
        [grow] if number(grow) => format!("{grow} 1 0%"),
        [basis] if crate::css::css_wide_keyword(basis).is_none() => format!("1 1 {basis}"),
        [grow, shrink] if number(grow) && number(shrink) => format!("{grow} {shrink} 0%"),
        [grow, basis] if number(grow) => format!("{grow} 1 {basis}"),
        [basis, grow] if number(grow) => format!("{grow} 1 {basis}"),
        _ => return None,
    })
}

// properties of up to four sides or two axes, where a side equal to its opposite is left out
fn repeats(property: &str) -> bool {
    let sides = [
        "margin",
        "padding",
        "inset",
        "scroll-margin",
        "scroll-padding",
    ];
    let axis = |name: &str| {
        sides.iter().any(|side| {
            name.strip_prefix(side)
                .is_some_and(|rest| matches!(rest, "" | "-inline" | "-block"))
        })
    };
    axis(property)
        || matches!(
            property,
            "border-width" | "border-style" | "border-color" | "border-spacing" | "gap"
        )
        || (property.starts_with("border-") && property.ends_with("-radius"))
}

fn without_repeats(text: &str) -> String {
    shortest_sides(split_words(text).into_iter().map(str::to_string).collect())
}

// six digits as browsers print them, or all of them where a style read back and laid out again
// would move
fn number_text(value: f64) -> String {
    let short = css_number(value);
    if short.parse() == Ok(value) {
        short
    } else {
        value.to_string()
    }
}

fn tokens(property: &str, text: &str) -> String {
    let bytes = text.as_bytes();
    let is_name = |byte: u8| byte.is_ascii_alphanumeric() || b"-_\\".contains(&byte) || byte >= 128;
    let name_end = |mut at: usize| {
        while at < bytes.len() && is_name(bytes[at]) {
            at += if bytes[at] == b'\\' { 2 } else { 1 };
        }
        while !text.is_char_boundary(at.min(text.len())) {
            at += 1;
        }
        at.min(text.len())
    };
    let mut out = String::with_capacity(text.len() + 8);
    let mut functions: Vec<Function> = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let start = at;
        match bytes[at] {
            quote @ (b'"' | b'\'') => {
                at += 1;
                while at < bytes.len() && bytes[at] != quote {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                at = (at + 1).min(text.len());
                while !text.is_char_boundary(at) {
                    at += 1;
                }
                out.push_str(&text[start..at]);
            }
            b'#' => {
                at = name_end(at + 1);
                push_color(&mut out, &text[start..at]);
            }
            _ if number_end(&bytes[at..]) > 0 => {
                at += number_end(&bytes[at..]);
                let number = &text[start..at];
                let unit_start = at;
                at = if bytes.get(at) == Some(&b'%') {
                    at + 1
                } else {
                    name_end(at)
                };
                let unit = text[unit_start..at].to_ascii_lowercase();
                let value = number.parse::<f64>().unwrap_or_default();
                let whole = !number.contains(['.', 'e', 'E']) && unit.is_empty();
                match number.parse::<i64>() {
                    Ok(value) if whole => out.push_str(&value.to_string()),
                    _ => out.push_str(&number_text(value)),
                }
                out.push_str(if unit.is_empty() && value == 0.0 {
                    zero_unit(property, functions.last(), &out)
                } else {
                    &unit
                });
            }
            byte if is_name(byte) => {
                at = name_end(at);
                let name = &text[start..at];
                if bytes.get(at) != Some(&b'(') {
                    if colored(property) && parse_color(name).is_some() {
                        out.push_str(&name.to_ascii_lowercase());
                    } else {
                        out.push_str(name);
                    }
                    continue;
                }
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "rgb" | "rgba" | "hsl" | "hsla" | "hwb"
                ) && let Some(length) = text[at..].find(')')
                {
                    let end = at + length + 1;
                    let body = text[at + 1..end - 1].to_ascii_lowercase();
                    if !body.contains(['(', '#'])
                        && !body.contains("from")
                        && !body.contains("none")
                    {
                        push_color(&mut out, &text[start..end]);
                        at = end;
                        continue;
                    }
                }
                at += 1;
                out.push_str(&text[start..at]);
                functions.push(Function {
                    name,
                    start: out.len(),
                    commas: 0,
                });
            }
            b')' => {
                at += 1;
                if let Some(function) = functions.pop()
                    && function.name.eq_ignore_ascii_case("drop-shadow")
                {
                    let written = shadow(&out[function.start..]);
                    out.truncate(function.start);
                    out.push_str(&written);
                }
                out.push(')');
            }
            b'(' => {
                at += 1;
                out.push('(');
                functions.push(Function {
                    name: "",
                    start: out.len(),
                    commas: 0,
                });
            }
            b'/' => {
                at += 1;
                if !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push('/');
                if bytes.get(at).is_some_and(|next| *next != b' ') {
                    out.push(' ');
                }
            }
            byte => {
                at += 1;
                if byte == b','
                    && let Some(function) = functions.last_mut()
                {
                    function.commas += 1;
                }
                out.push(char::from(byte));
            }
        }
    }
    out
}

// how many bytes a text's leading number takes, none where it starts with something else
fn number_end(bytes: &[u8]) -> usize {
    let digits = |from: usize| {
        let rest = bytes.get(from..).unwrap_or_default();
        rest.iter().take_while(|byte| byte.is_ascii_digit()).count()
    };
    let sign = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let mut end = sign + digits(sign);
    if bytes.get(end) == Some(&b'.') && digits(end + 1) > 0 {
        end += 1 + digits(end + 1);
    }
    if end == sign {
        return 0;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let signed = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let power = digits(end + 1 + signed);
        if power > 0 {
            end += 1 + signed + power;
        }
    }
    end
}

fn push_color(out: &mut String, text: &str) {
    match parse_color(text) {
        Some(color) => out.push_str(&color_text(color)),
        None => out.push_str(text),
    }
}

// properties with colors in them and no names of an author's own
fn colored(property: &str) -> bool {
    property.ends_with("color")
        || property.ends_with("shadow")
        || ["background", "border", "outline", "column-rule", "filter"]
            .iter()
            .any(|start| property.starts_with(start))
        || property == "text-decoration"
}

// what a zero without a unit stands for, given the text before it
fn zero_unit(property: &str, function: Option<&Function>, before: &str) -> &'static str {
    let Some(function) = function else {
        let lengths = if property == "flex" {
            split_words(before).len() == 3
        } else {
            takes_lengths(property)
        };
        return if lengths { "px" } else { "" };
    };
    match (function.name.to_ascii_lowercase().as_str(), function.commas) {
        ("linear-gradient" | "repeating-linear-gradient", 0)
            if before[function.start..].len() == 1 =>
        {
            "deg"
        }
        ("rotate" | "rotatex" | "rotatey" | "rotatez" | "skew" | "skewx" | "skewy", _)
        | ("hue-rotate", _)
        | ("rotate3d", 3)
        | ("conic-gradient" | "repeating-conic-gradient", 1..) => "deg",
        ("inset" | "circle" | "ellipse" | "polygon" | "rect" | "xywh", _)
        | ("translate" | "translatex" | "translatey" | "translatez" | "translate3d", _)
        | ("blur" | "drop-shadow" | "minmax" | "fit-content" | "perspective", _)
        | ("repeat", 1..) => "px",
        (name, _) if name.ends_with("gradient") => "px",
        _ => "",
    }
}

fn takes_lengths(property: &str) -> bool {
    match property {
        "line-height" | "stroke-width" | "tab-size" | "border-image-width"
        | "mask-border-width" | "stroke-dashoffset" => false,
        "top" | "right" | "bottom" | "left" | "border" | "outline" | "column-rule"
        | "background" | "mask" | "columns" | "grid" | "translate" | "perspective"
        | "vertical-align" | "text-indent" | "flex-basis" | "offset-distance" | "cx" | "cy"
        | "r" | "rx" | "ry" | "x" | "y" | "text-decoration" => true,
        _ => {
            [
                "margin",
                "padding",
                "inset",
                "scroll-margin",
                "scroll-padding",
                "grid-template",
                "grid-auto-",
                "contain-intrinsic-",
                "border-top",
                "border-right",
                "border-bottom",
                "border-left",
                "border-block",
                "border-inline",
            ]
            .iter()
            .any(|start| property.starts_with(start))
                || [
                    "width",
                    "height",
                    "size",
                    "radius",
                    "offset",
                    "spacing",
                    "gap",
                    "origin",
                    "position",
                    "shadow",
                    "margin",
                    "thickness",
                ]
                .iter()
                .any(|end| property.ends_with(end))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::value_text;

    #[test]
    fn values_are_written_as_browsers_write_them() {
        for (property, value, text) in [
            ("top", "-0", "0px"),
            ("top", "+5PX", "5px"),
            ("top", "1.50em", "1.5em"),
            ("width", "123456789.50px", "123456789.5px"),
            ("width", "5e6px", "5e+06px"),
            ("border-radius", "calc(1px / 2) 0", "calc(1px / 2) 0px"),
            ("z-index", "2147483647", "2147483647"),
            ("line-height", "0", "0"),
            ("margin", "0 5px 0 5px", "0px 5px"),
            ("margin", "0 var(--x)", "0 var(--x)"),
            ("border-radius", "1px 2px / 1px 2px", "1px 2px"),
            ("flex", "1", "1 1 0%"),
            ("flex", "0 0 0", "0 0 0px"),
            ("flex", "none", "0 0 auto"),
            ("color", "#0E10aB", "rgb(14, 16, 171)"),
            (
                "color",
                "rgb(from red r g b / 0)",
                "rgb(from red r g b / 0)",
            ),
            (
                "box-shadow",
                "inset 0 1px RED, 0 0 #fff",
                "red 0px 1px inset, rgb(255, 255, 255) 0px 0px",
            ),
            (
                "transform",
                "translate(0, 5px) rotate(0) scale(0)",
                "translate(0px, 5px) rotate(0deg) scale(0)",
            ),
            (
                "background-image",
                "linear-gradient(0, red 0, blue)",
                "linear-gradient(0deg, red 0px, blue)",
            ),
            (
                "background-image",
                "linear-gradient(red 0, blue 5PX)",
                "linear-gradient(red 0px, blue 5px)",
            ),
            (
                "grid-template-columns",
                "repeat(2, 0) minmax(0, 1FR)",
                "repeat(2, 0px) minmax(0px, 1fr)",
            ),
            (
                "filter",
                "drop-shadow(0 0 5px red)",
                "drop-shadow(red 0px 0px 5px)",
            ),
            ("aspect-ratio", "16/9", "16 / 9"),
            ("content", "\"0 0.0 5PX\"", "\"0 0.0 5PX\""),
            ("animation-name", "e1", "e1"),
            ("transform-origin", "0", "0px center"),
        ] {
            assert_eq!(value_text(property, value), text, "{property}: {value}");
        }
    }
}
