// the webvtt file format's cues, as a track element loads them

const MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, PartialEq)]
pub(super) enum Line {
    Auto,
    Lines(f64),
    Percent(f64),
}

#[derive(Debug, PartialEq)]
pub(super) struct Cue {
    pub(super) id: String,
    pub(super) start: f64,
    pub(super) end: f64,
    pub(super) text: String,
    pub(super) line: Line,
    pub(super) position: Option<f64>,
    pub(super) size: f64,
    pub(super) align: &'static str,
    pub(super) vertical: &'static str,
}

// none when the bytes are not a webvtt file
pub(super) fn parse(bytes: &[u8]) -> Option<Vec<Cue>> {
    if bytes.len() > MAX_BYTES {
        return None;
    }
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines = text.split('\n').peekable();
    let signature = lines.next()?;
    let rest = signature.strip_prefix("WEBVTT")?;
    if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    // the header runs to the first blank line
    for line in lines.by_ref() {
        if line.is_empty() {
            break;
        }
    }
    let mut cues = Vec::new();
    while lines.peek().is_some() {
        let mut block = Vec::new();
        while let Some(line) = lines.peek() {
            if line.is_empty() {
                break;
            }
            // a timing line after the block's text starts the next cue
            if block.len() > 1 && line.contains("-->") {
                break;
            }
            block.push(lines.next().unwrap_or_default());
        }
        while lines.peek().is_some_and(|line| line.is_empty()) {
            lines.next();
        }
        let (id, timing, text) = match block.as_slice() {
            [] => continue,
            [first, rest @ ..] if first.contains("-->") => ("", *first, rest),
            [id, timing, rest @ ..] if timing.contains("-->") => (*id, *timing, rest),
            _ => continue,
        };
        if let Some(cue) = cue(id, timing, &text.join("\n")) {
            cues.push(cue);
        }
    }
    Some(cues)
}

fn cue(id: &str, timing: &str, text: &str) -> Option<Cue> {
    let (start, rest) = timestamp(timing.trim_start_matches([' ', '\t']))?;
    let rest = rest
        .trim_start_matches([' ', '\t'])
        .strip_prefix("-->")?
        .trim_start_matches([' ', '\t']);
    let (end, settings) = timestamp(rest)?;
    if !settings.is_empty() && !settings.starts_with([' ', '\t']) {
        return None;
    }
    let mut cue = Cue {
        id: id.to_owned(),
        start,
        end,
        text: text.to_owned(),
        line: Line::Auto,
        position: None,
        size: 100.0,
        align: "center",
        vertical: "",
    };
    for setting in settings.split([' ', '\t']).filter(|s| !s.is_empty()) {
        let Some((name, value)) = setting.split_once(':') else {
            continue;
        };
        match name {
            "vertical" => match value {
                "rl" => cue.vertical = "rl",
                "lr" => cue.vertical = "lr",
                _ => {}
            },
            "line" => {
                let number = value.split_once(',').map_or(value, |(number, _)| number);
                if let Some(percent) = percentage(number) {
                    cue.line = Line::Percent(percent);
                } else if !number.is_empty()
                    && number
                        .strip_prefix('-')
                        .unwrap_or(number)
                        .bytes()
                        .all(|b| b.is_ascii_digit())
                    && let Ok(lines) = number.parse::<f64>()
                {
                    cue.line = Line::Lines(lines);
                }
            }
            "position" => {
                let number = value.split_once(',').map_or(value, |(number, _)| number);
                if let Some(percent) = percentage(number) {
                    cue.position = Some(percent);
                }
            }
            "size" => {
                if let Some(percent) = percentage(value) {
                    cue.size = percent;
                }
            }
            "align" => {
                if let Some(align) = ["start", "center", "end", "left", "right"]
                    .into_iter()
                    .find(|&align| align == value)
                {
                    cue.align = align;
                }
            }
            _ => {}
        }
    }
    Some(cue)
}

// [hh:]mm:ss.ttt and what follows it
fn timestamp(text: &str) -> Option<(f64, &str)> {
    let end = text
        .find(|c: char| !(c.is_ascii_digit() || c == ':' || c == '.'))
        .unwrap_or(text.len());
    let (stamp, rest) = text.split_at(end);
    let (clock, millis) = stamp.split_once('.')?;
    let parts = clock.split(':').collect::<Vec<_>>();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [minutes, seconds] if minutes.len() == 2 => ("0", *minutes, *seconds),
        [hours, minutes, seconds] if hours.len() >= 2 && minutes.len() == 2 => {
            (*hours, *minutes, *seconds)
        }
        _ => return None,
    };
    if seconds.len() != 2 || millis.len() != 3 {
        return None;
    }
    let [hours, minutes, seconds, millis] =
        [hours, minutes, seconds, millis].map(|part| part.parse::<u64>().ok());
    let (hours, minutes, seconds, millis) = (hours?, minutes?, seconds?, millis?);
    if minutes > 59 || seconds > 59 {
        return None;
    }
    let total = hours as f64 * 3600.0 + minutes as f64 * 60.0 + seconds as f64;
    Some((total + millis as f64 / 1000.0, rest))
}

fn percentage(text: &str) -> Option<f64> {
    let number = text.strip_suffix('%')?;
    let (whole, fraction) = number.split_once('.').unwrap_or((number, "0"));
    if whole.is_empty()
        || fraction.is_empty()
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    number
        .parse::<f64>()
        .ok()
        .filter(|p| (0.0..=100.0).contains(p))
}

// a cue's text as getCueAsHTML builds it: html elements, with c, v and lang as spans
#[derive(Debug, PartialEq)]
pub(super) enum Markup {
    Text(String),
    Element {
        name: &'static str,
        class: String,
        title: Option<String>,
        lang: Option<String>,
        children: Vec<Markup>,
    },
}

// timestamp tags are dropped where the spec makes processing instructions
pub(super) fn markup(text: &str) -> Vec<Markup> {
    let mut stack: Vec<(&'static str, Markup)> = Vec::new();
    let mut root = Vec::new();
    let push =
        |stack: &mut Vec<(&'static str, Markup)>, root: &mut Vec<Markup>, node: Markup| match stack
            .last_mut()
        {
            Some((_, Markup::Element { children, .. })) => children.push(node),
            _ => root.push(node),
        };
    let mut rest = text;
    while !rest.is_empty() {
        let Some(open) = rest.strip_prefix('<') else {
            let end = rest.find('<').unwrap_or(rest.len());
            push(&mut stack, &mut root, Markup::Text(unescape(&rest[..end])));
            rest = &rest[end..];
            continue;
        };
        let end = open.find('>').unwrap_or(open.len());
        let tag = &open[..end];
        rest = open.get(end + 1..).unwrap_or("");
        if let Some(closing) = tag.strip_prefix('/') {
            let name = closing.split(['.', ' ', '\t', '\n']).next().unwrap_or("");
            let depth = match stack.last() {
                Some(("rt", _)) if name == "ruby" => 2,
                Some((top, _)) if *top == name => 1,
                _ => 0,
            };
            for _ in 0..depth {
                let (_, element) = stack.pop().expect("open elements");
                push(&mut stack, &mut root, element);
            }
            continue;
        }
        let (head, annotation) = tag
            .split_once([' ', '\t', '\n'])
            .map_or((tag, ""), |(head, rest)| (head, rest.trim()));
        let mut parts = head.split('.');
        let name = parts.next().unwrap_or("");
        let class = parts
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let in_ruby = matches!(stack.last(), Some(("ruby", _)));
        let (tag_name, element) = match name {
            "c" => ("c", "span"),
            "v" => ("v", "span"),
            "lang" => ("lang", "span"),
            "b" => ("b", "b"),
            "i" => ("i", "i"),
            "u" => ("u", "u"),
            "ruby" => ("ruby", "ruby"),
            "rt" if in_ruby => ("rt", "rt"),
            _ => continue,
        };
        let annotation = (!annotation.is_empty()).then(|| unescape(annotation));
        stack.push((
            tag_name,
            Markup::Element {
                name: element,
                class,
                title: annotation.clone().filter(|_| tag_name == "v"),
                lang: annotation.filter(|_| tag_name == "lang"),
                children: Vec::new(),
            },
        ));
    }
    while let Some((_, element)) = stack.pop() {
        push(&mut stack, &mut root, element);
    }
    root
}

fn unescape(text: &str) -> String {
    const NAMED: [(&str, &str); 8] = [
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&lrm;", "\u{200e}"),
        ("&rlm;", "\u{200f}"),
        ("&nbsp;", "\u{a0}"),
        ("&quot;", "\""),
        ("&apos;", "'"),
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let numeric = rest.strip_prefix("&#").and_then(|digits| {
            let end = digits.find(';')?;
            let code = match digits[..end].strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => digits[..end].parse().ok()?,
            };
            Some((char::from_u32(code)?, end + 3))
        });
        if let Some((entity, value)) = NAMED.iter().find(|(entity, _)| rest.starts_with(entity)) {
            out.push_str(value);
            rest = &rest[entity.len()..];
        } else if let Some((character, length)) = numeric {
            out.push(character);
            rest = &rest[length..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cues_keep_ids_settings_and_raw_text_and_skip_notes_and_bad_timings() {
        let file = "\u{feff}WEBVTT - a title\r\nKind: captions\r\n\r\nNOTE a comment\r\nspanning lines\r\n\r\nSTYLE\r\n::cue { color: red }\r\n\r\nintro\r\n00:00.500 --> 00:02.000 line:80% position:20% align:start size:50%\r\n<v Bob>Hello <b>there</b>\r\nsecond line\r\n\r\n01:00:01.000 --> 01:00:02.250 line:-2 vertical:rl\rlate &amp; done\n00:00:03.000 --> 00:00:01.000\nbackwards\n\nbad --> cue\nskipped\n\n00:00:61.000 --> 00:01:02.000\nseconds out of range\n";
        let cues = parse(file.as_bytes()).unwrap();
        assert_eq!(cues.len(), 3);
        assert_eq!(
            cues[0],
            Cue {
                id: "intro".into(),
                start: 0.5,
                end: 2.0,
                text: "<v Bob>Hello <b>there</b>\nsecond line".into(),
                line: Line::Percent(80.0),
                position: Some(20.0),
                size: 50.0,
                align: "start",
                vertical: "",
            }
        );
        assert_eq!((cues[1].start, cues[1].end), (3601.0, 3602.25));
        assert_eq!(cues[1].text, "late &amp; done");
        assert_eq!(
            (&cues[1].line, cues[1].vertical),
            (&Line::Lines(-2.0), "rl")
        );
        assert_eq!(
            (cues[2].start, cues[2].end, cues[2].text.as_str()),
            (3.0, 1.0, "backwards")
        );
        assert!(parse(b"WEBVTTX\n\n00:00.000 --> 00:01.000\nno").is_none());
        assert!(parse(b"1\n00:00:00,000 --> 00:00:01,000\nsrt").is_none());
        assert_eq!(parse(b"WEBVTT").unwrap(), []);
    }

    #[test]
    fn cue_text_becomes_spans_and_html_elements_with_entities_unescaped() {
        let element = |name, class: &str, title: Option<&str>, lang: Option<&str>, children| {
            Markup::Element {
                name,
                class: class.into(),
                title: title.map(Into::into),
                lang: lang.map(Into::into),
                children,
            }
        };
        let text = |s: &str| Markup::Text(s.into());
        assert_eq!(
            markup(
                "<v.loud Bob &amp; co>Hi <b>there</i></b>\n<00:01.000><lang en>a &lt; b</lang><x>x</x><ruby>k<rt>r</ruby> &#65;&#x42;&bogus;"
            ),
            [element(
                "span",
                "loud",
                Some("Bob & co"),
                None,
                vec![
                    text("Hi "),
                    element("b", "", None, None, vec![text("there")]),
                    text("\n"),
                    element("span", "", None, Some("en"), vec![text("a < b")]),
                    text("x"),
                    element(
                        "ruby",
                        "",
                        None,
                        None,
                        vec![text("k"), element("rt", "", None, None, vec![text("r")])],
                    ),
                    text(" AB&bogus;"),
                ],
            )]
        );
    }
}
