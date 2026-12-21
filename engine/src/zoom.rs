// the zoom property: a factor on every length an element and its descendants name

use std::borrow::Cow;

use crate::css::split_words;

// a number or percentage above zero, or normal
pub(crate) fn parse_factor(value: &str) -> Option<f32> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("normal") {
        return Some(1.0);
    }
    let factor = match crate::css::parse_number(value) {
        Some(number) => number,
        None => crate::css::math::eval_percentage(value)? / 100.0,
    };
    (factor.is_finite() && factor > 0.0).then_some(factor)
}

// em, ex, ch, lh, percentages and container units already measure something zoomed
fn is_zoomed_unit(unit: &str) -> bool {
    [
        "px", "cm", "mm", "in", "pt", "pc", "q", "rem", "rlh", "rex", "rch", "rcap", "ric", "vw",
        "vh", "vi", "vb", "vmin", "vmax", "svw", "svh", "svi", "svb", "svmin", "svmax", "lvw",
        "lvh", "lvi", "lvb", "lvmin", "lvmax", "dvw", "dvh", "dvi", "dvb", "dvmin", "dvmax",
    ]
    .iter()
    .any(|zoomed| unit.eq_ignore_ascii_case(zoomed))
}

// svg geometry and strokes scale with the drawing they are part of
fn scales_with_drawing(property: &str) -> bool {
    property.starts_with("stroke")
        || matches!(
            property,
            "x" | "y" | "cx" | "cy" | "r" | "rx" | "ry" | "d" | "zoom"
        )
}

fn names_line_width(property: &str) -> bool {
    property.strip_suffix("-width").is_some_and(|name| {
        matches!(name, "outline" | "column-rule" | "-webkit-text-stroke")
            || name.starts_with("border") && name != "border-image"
    }) || property == "-webkit-text-stroke"
}

fn sets_line_width(property: &str) -> bool {
    matches!(
        property,
        "border"
            | "border-top"
            | "border-right"
            | "border-bottom"
            | "border-left"
            | "border-inline"
            | "border-block"
            | "border-inline-start"
            | "border-inline-end"
            | "border-block-start"
            | "border-block-end"
            | "outline"
            | "column-rule"
    )
}

// a declaration's value with its lengths multiplied by the zoom of the element it applies to
pub(crate) fn zoomed<'a>(property: &str, value: &'a str, zoom: f32) -> Cow<'a, str> {
    if zoom == 1.0 || scales_with_drawing(property) {
        return Cow::Borrowed(value);
    }
    let shorthand = sets_line_width(property);
    if !shorthand && !names_line_width(property) {
        return Cow::Owned(scale_lengths(value, zoom));
    }
    let mut has_width = false;
    let mut words = split_words(value)
        .into_iter()
        .map(|word| {
            has_width |= crate::border::parse_width(word).is_some();
            match crate::border::named_width(word) {
                Some(width) => format!("{}px", width * zoom),
                None => scale_lengths(word, zoom),
            }
        })
        .collect::<Vec<_>>();
    if shorthand && !has_width {
        words.push(format!(
            "{}px",
            crate::border::BorderSide::INITIAL.width * zoom
        ));
    }
    Cow::Owned(words.join(" "))
}

fn scale_lengths(value: &str, zoom: f32) -> String {
    let bytes = value.as_bytes();
    let is_name =
        |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') || byte > 127;
    let starts_number = |at: usize| {
        let digit = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_digit);
        let at = at + usize::from(matches!(bytes.get(at), Some(b'+' | b'-')));
        digit(at) || bytes.get(at) == Some(&b'.') && digit(at + 1)
    };
    let mut out = String::with_capacity(value.len() + 8);
    let mut at = 0;
    while at < bytes.len() {
        let start = at;
        if matches!(bytes[at], b'"' | b'\'') {
            at += 1;
            while at < bytes.len() && bytes[at] != bytes[start] {
                at += 1 + usize::from(bytes[at] == b'\\');
            }
            at = (at + 1).min(bytes.len());
        } else if starts_number(at) {
            at += 1;
            while at < bytes.len() && (bytes[at].is_ascii_digit() || bytes[at] == b'.') {
                at += 1;
            }
            if bytes
                .get(at)
                .is_some_and(|byte| byte.eq_ignore_ascii_case(&b'e'))
                && starts_number(at + 1)
                && bytes.get(at + 1) != Some(&b'.')
            {
                at += 2;
                while at < bytes.len() && bytes[at].is_ascii_digit() {
                    at += 1;
                }
            }
            let number = &value[start..at];
            let unit = at;
            while at < bytes.len() && is_name(bytes[at]) {
                at += 1;
            }
            if is_zoomed_unit(&value[unit..at])
                && let Ok(number) = number.parse::<f64>()
            {
                out.push_str(&format!("{}{}", number * f64::from(zoom), &value[unit..at]));
                continue;
            }
        } else if bytes[at] == b'#' || is_name(bytes[at]) {
            at += 1;
            while at < bytes.len() && is_name(bytes[at]) {
                at += 1;
            }
            let name = &value[start..at];
            let arguments = |at: usize| {
                let length = value[at + 1..].find(')')?;
                Some((&value[at + 1..at + 1 + length], at + 1 + length))
            };
            if bytes.get(at) != Some(&b'(') {
            } else if name.eq_ignore_ascii_case("url") {
                // a quoted address may hold a parenthesis, and the string branch passes over it
                let quoted = value[at + 1..].trim_start().starts_with(['"', '\'']);
                if !quoted {
                    at = arguments(at).map_or(bytes.len(), |(_, end)| end);
                }
            } else if (name.eq_ignore_ascii_case("matrix") || name.eq_ignore_ascii_case("matrix3d"))
                && let Some((inner, end)) = arguments(at)
            {
                out.push_str(name);
                out.push('(');
                out.push_str(&scale_matrix(inner, zoom));
                at = end;
                continue;
            }
        } else {
            at += 1;
        }
        // a multibyte character is a name, and an escape in a string may end inside one
        while !value.is_char_boundary(at) {
            at += 1;
        }
        out.push_str(&value[start..at]);
    }
    out
}

// a matrix moves by pixels it writes as bare numbers, and its perspective divides by them
fn scale_matrix(arguments: &str, zoom: f32) -> String {
    let parts = arguments.split(',').collect::<Vec<_>>();
    let three_dimensional = parts.len() == 16;
    let scaled = parts.iter().enumerate().map(|(index, part)| {
        let factor = match index {
            4 | 5 if parts.len() == 6 => zoom,
            12..=14 if three_dimensional => zoom,
            3 | 7 | 11 if three_dimensional => 1.0 / zoom,
            _ => return part.to_string(),
        };
        part.trim()
            .parse::<f32>()
            .map_or_else(|_| part.to_string(), |number| (number * factor).to_string())
    });
    scaled.collect::<Vec<_>>().join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_factor_is_a_positive_number_or_percentage() {
        for (value, factor) in [
            ("2", Some(2.0)),
            ("50%", Some(0.5)),
            ("normal", Some(1.0)),
            ("0", None),
            ("-1", None),
            ("2px", None),
        ] {
            assert_eq!(parse_factor(value), factor, "{value}");
        }
    }

    #[test]
    fn lengths_scale_and_everything_else_stands() {
        for (property, value, scaled) in [
            ("margin", "10px -1.5rem 5% 2em", "20px -3rem 5% 2em"),
            ("width", "calc(100% - 10px * 2)", "calc(100% - 20px * 2)"),
            ("width", "1e1px", "20px"),
            ("width", "50cqw", "50cqw"),
            (
                "background",
                "url(a-10px.png) 3px #10px4a",
                "url(a-10px.png) 6px #10px4a",
            ),
            (
                "background",
                "url( \"a)10px\") 3px 4px",
                "url( \"a)10px\") 6px 8px",
            ),
            (
                "font",
                "12px/1.5 \"\u{e9} 3px\", x-3px",
                "24px/1.5 \"\u{e9} 3px\", x-3px",
            ),
            (
                "transform",
                "matrix(1, 0, 0, 1, 7, 3) rotate(9deg)",
                "matrix(1, 0, 0, 1,14,6) rotate(9deg)",
            ),
            ("border", "solid red", "solid red 6px"),
            ("border", "thin solid", "2px solid"),
            ("border-style", "solid", "solid"),
            ("outline-width", "thick", "10px"),
            ("stroke-width", "3px", "3px"),
            ("transition", "width 2s", "width 2s"),
        ] {
            assert_eq!(zoomed(property, value, 2.0), scaled, "{property}: {value}");
        }
        assert_eq!(zoomed("width", "10px", 1.0), "10px");
        assert_eq!(zoomed("content", "\"\\\u{e9}", 2.0), "\"\\\u{e9}");
    }
}
