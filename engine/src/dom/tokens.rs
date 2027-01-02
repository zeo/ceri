use std::borrow::Cow;

use super::Attributes;

macro_rules! tags {
    ($($tag:ident $name:literal,)*) => {
        // the html elements the parsing rules tell apart; any other is Other
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u8)]
        pub(super) enum Tag { Other, $($tag,)* }
        const TAGS: &[Tag] = &[Tag::Other, $(Tag::$tag,)*];
        const NAMES: &[&str] = &["", $($name,)*];
    };
}

tags! {
    A "a", Address "address", Applet "applet", Area "area", Article "article", Aside "aside",
    B "b", Base "base", Basefont "basefont", Bgsound "bgsound", Big "big",
    Blockquote "blockquote", Body "body", Br "br", Button "button", Caption "caption",
    Center "center", Code "code", Col "col", Colgroup "colgroup", Dd "dd", Details "details",
    Dialog "dialog", Dir "dir", Div "div", Dl "dl", Dt "dt", Em "em", Embed "embed",
    Fieldset "fieldset", Figcaption "figcaption", Figure "figure", Font "font",
    Footer "footer", Form "form", Frame "frame", Frameset "frameset", H1 "h1", H2 "h2",
    H3 "h3", H4 "h4", H5 "h5", H6 "h6", Head "head", Header "header", Hgroup "hgroup",
    Hr "hr", Html "html", I "i", Iframe "iframe", Image "image", Img "img", Input "input",
    Keygen "keygen", Li "li", Link "link", Listing "listing", Main "main", Marquee "marquee",
    Math "math", Menu "menu", Meta "meta", Nav "nav", Nobr "nobr", Noembed "noembed",
    Noframes "noframes", Noscript "noscript", Object "object", Ol "ol", Optgroup "optgroup",
    Option "option", P "p", Param "param", Plaintext "plaintext", Pre "pre", Rb "rb",
    Rp "rp", Rt "rt", Rtc "rtc", Ruby "ruby", S "s", Script "script", Search "search",
    Section "section", Select "select", Small "small", Source "source", Span "span",
    Strike "strike", Strong "strong", Style "style", Sub "sub", Summary "summary", Sup "sup",
    Svg "svg", Table "table", Tbody "tbody", Td "td", Template "template",
    Textarea "textarea", Tfoot "tfoot", Th "th", Thead "thead", Title "title", Tr "tr",
    Track "track", Tt "tt", U "u", Ul "ul", Var "var", Wbr "wbr", Xmp "xmp",
}

pub(super) const TAG_COUNT: usize = TAGS.len();
const SLOTS: usize = 512;

const fn tag_slot(name: &[u8]) -> usize {
    let mut hash = 0u32;
    let mut index = 0;
    while index < name.len() {
        hash = hash
            .wrapping_mul(31)
            .wrapping_add((name[index] | 0x20) as u32);
        index += 1;
    }
    (hash ^ (hash >> 9)) as usize % SLOTS
}

const TAG_SLOTS: [u8; SLOTS] = {
    let mut slots = [0u8; SLOTS];
    let mut tag = 1;
    while tag < TAGS.len() {
        let mut slot = tag_slot(NAMES[tag].as_bytes());
        while slots[slot] != 0 {
            slot = (slot + 1) % SLOTS;
        }
        slots[slot] = tag as u8;
        tag += 1;
    }
    slots
};

impl Tag {
    // the tag a name in any case stands for
    pub(super) fn of(name: &str) -> Self {
        // the longest name above has ten letters
        if name.len() <= 10 {
            let mut slot = tag_slot(name.as_bytes());
            while TAG_SLOTS[slot] != 0 {
                let tag = TAG_SLOTS[slot] as usize;
                if NAMES[tag].eq_ignore_ascii_case(name) {
                    return TAGS[tag];
                }
                slot = (slot + 1) % SLOTS;
            }
        }
        Self::Other
    }

    pub(super) fn name(self) -> &'static str {
        NAMES[self as usize]
    }
}

#[derive(Debug)]
pub(super) struct Name<'a> {
    pub(super) tag: Tag,
    // in lower case; empty where the tag says it
    other: Cow<'a, str>,
}

impl<'a> Name<'a> {
    fn new(written: &'a str) -> Self {
        let tag = Tag::of(written);
        Self {
            tag,
            other: match tag {
                Tag::Other => lowercase(written),
                _ => Cow::Borrowed(""),
            },
        }
    }

    pub(super) fn tagged(tag: Tag) -> Self {
        Self {
            tag,
            other: Cow::Borrowed(""),
        }
    }

    pub(super) fn as_str(&self) -> &str {
        match self.tag {
            Tag::Other => &self.other,
            tag => tag.name(),
        }
    }

    pub(super) fn into_string(self) -> String {
        match self.tag {
            Tag::Other => self.other.into_owned(),
            tag => tag.name().to_string(),
        }
    }
}

pub(super) struct StartTag<'a> {
    pub(super) name: Name<'a>,
    pub(super) attrs: Attributes,
    pub(super) self_closing: bool,
}

pub(super) enum Token<'a> {
    Start(StartTag<'a>),
    End(Name<'a>),
    // text whose references are still to be decoded, unless it came from a cdata section
    Text {
        source: &'a str,
        cdata: bool,
    },
    Comment(String),
    Doctype {
        doctype: super::Doctype,
        quirks: super::Quirks,
    },
}

// how the contents of an element that holds text alone are read
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RawText {
    Plain,
    WithReferences,
    Script,
    // nothing ends it
    Rest,
}

// names and values are stored with the replacement character for nul
fn lowercase(text: &str) -> Cow<'_, str> {
    if text
        .bytes()
        .any(|byte| byte.is_ascii_uppercase() || byte == 0)
    {
        Cow::Owned(text.to_ascii_lowercase().replace('\0', "\u{fffd}"))
    } else {
        Cow::Borrowed(text)
    }
}

pub(super) fn is_space(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

// reads markup as the html standard's tokenizer does. it borrows from the source and never
// fails: what is broken is read the way the standard recovers from it
pub(super) struct Tokenizer<'a> {
    source: &'a str,
    at: usize,
    // whether the source ended inside a tag, a comment or the like
    pub(super) cut_short: bool,
}

impl<'a> Tokenizer<'a> {
    pub(super) fn new(source: &'a str) -> Self {
        Self {
            source,
            at: 0,
            cut_short: false,
        }
    }

    fn byte(&self, at: usize) -> Option<u8> {
        self.source.as_bytes().get(at).copied()
    }

    // where the needle is at or after an offset, or the end of the source
    fn find(&self, from: usize, needle: u8) -> usize {
        self.source.as_bytes()[from..]
            .iter()
            .position(|&byte| byte == needle)
            .map_or(self.source.len(), |found| from + found)
    }

    // cdata sections are read as such only inside svg and mathml
    pub(super) fn next(&mut self, cdata: bool) -> Option<Token<'a>> {
        loop {
            let start = self.at;
            let mut open = self.find(start, b'<');
            // a < that starts nothing is text
            while open < self.source.len() && !self.starts_markup(open) {
                open = self.find(open + 1, b'<');
            }
            if open > start {
                self.at = open;
                return Some(Token::Text {
                    source: &self.source[start..open],
                    cdata: false,
                });
            }
            match self.byte(open + 1)? {
                b'!' => return Some(self.declaration(open, cdata)),
                b'?' => {
                    let comment = self.bogus_comment(open + 1);
                    // one that is not ended is dropped, as an unfinished tag is
                    let named = self
                        .byte(open + 2)
                        .is_none_or(|byte| byte.is_ascii_alphabetic());
                    return (!(named && self.cut_short)).then_some(comment);
                }
                b'/' => match self.byte(open + 2) {
                    Some(byte) if byte.is_ascii_alphabetic() => {
                        let (name, _, _) = self.tag(open + 2)?;
                        return Some(Token::End(name));
                    }
                    Some(b'>') => self.at = open + 3,
                    _ => return Some(self.bogus_comment(open + 2)),
                },
                _ => {
                    let (name, attrs, self_closing) = self.tag(open + 1)?;
                    return Some(Token::Start(StartTag {
                        name,
                        attrs,
                        self_closing,
                    }));
                }
            }
        }
    }

    fn starts_markup(&mut self, open: usize) -> bool {
        match self.byte(open + 1) {
            Some(b'/') if open + 2 == self.source.len() => {
                self.cut_short = true;
                false
            }
            Some(byte) => byte.is_ascii_alphabetic() || matches!(byte, b'!' | b'?' | b'/'),
            None => {
                self.cut_short = true;
                false
            }
        }
    }

    // a comment of everything up to the next >
    fn bogus_comment(&mut self, from: usize) -> Token<'a> {
        let close = self.find(from, b'>');
        self.at = close + 1;
        self.end_at_most(close);
        Token::Comment(without_nul(&self.source[from..close]).into_owned())
    }

    // moves back to the end when a construct ran past it, and notes that it did
    fn end_at_most(&mut self, close: usize) {
        if close >= self.source.len() {
            self.at = self.source.len();
            self.cut_short = true;
        }
    }

    fn declaration(&mut self, open: usize, cdata: bool) -> Token<'a> {
        let body = &self.source[open + 2..];
        if body.starts_with("--") {
            return self.comment(open + 4);
        }
        if body
            .get(..7)
            .is_some_and(|word| word.eq_ignore_ascii_case("doctype"))
        {
            return self.doctype(open + 9);
        }
        if cdata && body.starts_with("[CDATA[") {
            let from = open + 9;
            let close = self.source[from..]
                .find("]]>")
                .map_or(self.source.len(), |found| from + found);
            self.at = close + 3;
            self.end_at_most(close);
            return Token::Text {
                source: &self.source[from..close],
                cdata: true,
            };
        }
        self.bogus_comment(open + 2)
    }

    // a comment ends at --> or --!>, and at once at a > that nothing but dashes precede
    fn comment(&mut self, from: usize) -> Token<'a> {
        let rest = &self.source[from..];
        for early in [">", "->"] {
            if rest.starts_with(early) {
                self.at = from + early.len();
                return Token::Comment(String::new());
            }
        }
        let mut cursor = from;
        let (close, end) = loop {
            let Some(dashes) = self.source[cursor..].find("--") else {
                self.cut_short = true;
                // a dash that could have been the start of the end is not in the comment
                let text = rest.strip_suffix('-').unwrap_or(rest);
                break (from + text.len(), self.source.len());
            };
            let dashes = cursor + dashes;
            match &self.source.as_bytes()[dashes + 2..] {
                [b'>', ..] => break (dashes, dashes + 3),
                [b'!', b'>', ..] => break (dashes, dashes + 4),
                [] | [b'!'] => {
                    self.cut_short = true;
                    break (dashes, self.source.len());
                }
                _ => cursor = dashes + 1,
            }
        };
        self.at = end;
        Token::Comment(without_nul(&self.source[from..close]).into_owned())
    }

    fn doctype(&mut self, from: usize) -> Token<'a> {
        let mut cursor = from;
        self.skip_space(&mut cursor);
        let name_start = cursor;
        while self
            .byte(cursor)
            .is_some_and(|byte| !is_space(byte) && byte != b'>')
        {
            cursor += 1;
        }
        let name = &self.source[name_start..cursor];
        self.skip_space(&mut cursor);
        let keyword = self.source.as_bytes()[cursor..]
            .get(..6)
            .map(<[u8]>::to_ascii_lowercase);
        let mut public = None;
        let mut system = None;
        // an identifier that breaks off, or that is not there, makes for quirks
        let mut broken = false;
        match keyword.as_deref() {
            Some(b"public") => {
                cursor += 6;
                public = self.identifier(&mut cursor, &mut broken);
                broken |= public.is_none();
                system = self.identifier(&mut cursor, &mut broken);
                self.skip_space(&mut cursor);
                broken |= system.is_none() && self.byte(cursor) != Some(b'>');
            }
            Some(b"system") => {
                cursor += 6;
                system = self.identifier(&mut cursor, &mut broken);
                broken |= system.is_none();
            }
            _ => broken = self.byte(cursor) != Some(b'>'),
        }
        let close = self.find(cursor.min(self.source.len()), b'>');
        self.at = close + 1;
        self.end_at_most(close);
        let text = |text: Option<&str>| without_nul(text.unwrap_or_default()).into_owned();
        Token::Doctype {
            doctype: super::Doctype {
                name: lowercase(name).into_owned(),
                public: text(public),
                system: text(system),
            },
            quirks: if broken || close == self.source.len() || !name.eq_ignore_ascii_case("html") {
                super::Quirks::Full
            } else {
                quirks_of_identifiers(public, system)
            },
        }
    }

    // a quoted identifier of a doctype, where the next thing is one
    fn identifier(&self, cursor: &mut usize, broken: &mut bool) -> Option<&'a str> {
        self.skip_space(cursor);
        let quote = self
            .byte(*cursor)
            .filter(|byte| matches!(byte, b'"' | b'\''))?;
        let start = *cursor + 1;
        let end = self.source[start..]
            .find([quote as char, '>'])
            .map_or(self.source.len(), |found| start + found);
        *broken |= self.byte(end) != Some(quote);
        *cursor = if *broken { end } else { end + 1 };
        Some(&self.source[start..end])
    }

    fn skip_space(&self, cursor: &mut usize) {
        while self.byte(*cursor).is_some_and(is_space) {
            *cursor += 1;
        }
    }

    // the name and attributes of a tag, or None when the source ends inside it, which drops it
    fn tag(&mut self, from: usize) -> Option<(Name<'a>, Attributes, bool)> {
        let mut cursor = from;
        while self
            .byte(cursor)
            .is_some_and(|byte| !is_space(byte) && !matches!(byte, b'/' | b'>'))
        {
            cursor += 1;
        }
        let name = &self.source[from..cursor];
        let mut attrs = Attributes::new();
        let self_closing = loop {
            self.skip_space(&mut cursor);
            match self.byte(cursor) {
                None => {
                    self.at = self.source.len();
                    self.cut_short = true;
                    return None;
                }
                Some(b'>') => break false,
                Some(b'/') => {
                    cursor += 1;
                    if self.byte(cursor) == Some(b'>') {
                        break true;
                    }
                }
                Some(_) => self.attribute(&mut cursor, &mut attrs),
            }
        };
        self.at = cursor + 1;
        Some((Name::new(name), attrs, self_closing))
    }

    fn attribute(&self, cursor: &mut usize, attrs: &mut Attributes) {
        let start = *cursor;
        let bytes = self.source.as_bytes();
        let len = bytes.len();
        // an = that a name starts with is part of it
        let mut pos = start + 1;
        let mut needs_lower = bytes[start].is_ascii_uppercase() || bytes[start] == 0;
        while pos < len {
            let byte = bytes[pos];
            if is_space(byte) || matches!(byte, b'/' | b'>' | b'=') {
                break;
            }
            needs_lower |= byte.is_ascii_uppercase() || byte == 0;
            pos += 1;
        }
        let raw_name = &self.source[start..pos];
        let name = if needs_lower {
            Cow::Owned(raw_name.to_ascii_lowercase().replace('\0', "\u{fffd}"))
        } else {
            Cow::Borrowed(raw_name)
        };
        let mut after = pos;
        self.skip_space(&mut after);
        let mut value = "";
        if bytes.get(after) == Some(&b'=') {
            after += 1;
            self.skip_space(&mut after);
            match bytes.get(after) {
                Some(&quote @ (b'"' | b'\'')) => {
                    let close = self.find(after + 1, quote);
                    value = &self.source[after + 1..close];
                    after = close + 1;
                }
                _ => {
                    let start = after;
                    while bytes
                        .get(after)
                        .is_some_and(|&byte| !is_space(byte) && byte != b'>')
                    {
                        after += 1;
                    }
                    value = &self.source[start..after];
                }
            }
        }
        *cursor = after;
        if !attrs.contains_key(&name) {
            attrs.insert_new(name.into_owned(), decode_attribute(value));
        }
    }

    // all that is left, as the text of an element that holds nothing else
    pub(super) fn rest(&mut self, kind: RawText) -> Cow<'a, str> {
        let text = &self.source[self.at..];
        self.at = self.source.len();
        match kind {
            RawText::WithReferences => decode_text(text, Nul::Replaced),
            _ => without_nul(text),
        }
    }

    // the text of an element that holds nothing else, and whether its end tag followed
    pub(super) fn raw_text(&mut self, kind: RawText, name: &str) -> (Cow<'a, str>, bool) {
        let start = self.at;
        let end = match kind {
            RawText::Rest => None,
            RawText::Script => self.script_end(start),
            _ => {
                let mut cursor = start;
                loop {
                    let open = self.find(cursor, b'<');
                    if open == self.source.len() {
                        break None;
                    }
                    if self.closes(open, name) {
                        break Some(open);
                    }
                    cursor = open + 1;
                }
            }
        };
        let text = &self.source[start..end.unwrap_or(self.source.len())];
        let text = match kind {
            RawText::WithReferences => decode_text(text, Nul::Replaced),
            _ => without_nul(text),
        };
        match end {
            Some(end) => {
                // a tag that the source ends in is dropped and closes nothing
                let closed = self.tag(end + 2).is_some();
                (text, closed)
            }
            None => {
                self.at = self.source.len();
                self.cut_short = true;
                (text, false)
            }
        }
    }

    // whether the end tag of the element that holds raw text is at an offset
    fn closes(&self, open: usize, name: &str) -> bool {
        self.byte(open + 1) == Some(b'/') && self.names(open + 2, name)
    }

    fn names(&self, at: usize, name: &str) -> bool {
        self.source.as_bytes()[at..]
            .get(..name.len())
            .is_some_and(|word| word.eq_ignore_ascii_case(name.as_bytes()))
            && self
                .byte(at + name.len())
                .is_some_and(|byte| is_space(byte) || matches!(byte, b'/' | b'>'))
    }

    // a script that hides itself in a comment may hold a whole script element inside it
    fn script_end(&self, start: usize) -> Option<usize> {
        let mut cursor = start;
        loop {
            let open = self.find(cursor, b'<');
            if self.closes(open, "script") {
                return Some(open);
            }
            if open == self.source.len() {
                return None;
            }
            if !self.source[open..].starts_with("<!--") {
                cursor = open + 1;
                continue;
            }
            // the opening dashes may be the closing ones too, as in <!-->
            let comment_end = self.source[open + 2..]
                .find("-->")
                .map_or(self.source.len(), |found| open + 2 + found);
            let mut inside = open + 4;
            let mut nested = false;
            while inside < comment_end {
                let tag = self.find(inside, b'<').min(comment_end);
                if tag == comment_end {
                    break;
                }
                if self.closes(tag, "script") {
                    if !nested {
                        return Some(tag);
                    }
                    nested = false;
                } else if self.names(tag + 1, "script") {
                    nested = true;
                }
                inside = tag + 1;
            }
            if comment_end == self.source.len() {
                return None;
            }
            cursor = comment_end + 3;
        }
    }
}

const QUIRKY_PUBLIC: &[&str] = &[
    "+//silmaril//dtd html pro v0r11 19970101//",
    "-//as//dtd html 3.0 aswedit + extensions//",
    "-//advasoft ltd//dtd html 3.0 aswedit + extensions//",
    "-//ietf//dtd html",
    "-//metrius//dtd metrius presentational//",
    "-//microsoft//dtd internet explorer",
    "-//netscape comm. corp.//dtd",
    "-//o'reilly and associates//dtd html",
    "-//sq//dtd html 2.0 hotmetal + extensions//",
    "-//softquad software//dtd hotmetal pro",
    "-//softquad//dtd hotmetal pro",
    "-//spyglass//dtd html 2.0 extended//",
    "-//sun microsystems corp.//dtd hotjava",
    "-//w3c//dtd html 3 1995-03-24//",
    "-//w3c//dtd html 3.2",
    "-//w3c//dtd html 4.0 frameset//",
    "-//w3c//dtd html 4.0 transitional//",
    "-//w3c//dtd html experimental",
    "-//w3c//dtd w3 html",
    "-//w3o//dtd w3 html 3.0//",
    "-//webtechs//dtd mozilla html",
];

// what the identifiers of a doctype say of the browsers a page was written for
fn quirks_of_identifiers(public: Option<&str>, system: Option<&str>) -> super::Quirks {
    use super::Quirks;
    let public = public.map(str::to_ascii_lowercase);
    let starts = |public: &str, version: &str| {
        ["frameset//", "transitional//"]
            .iter()
            .any(|kind| (public.strip_prefix(version)).is_some_and(|rest| rest.starts_with(kind)))
    };
    let framed = |public: &str| starts(public, "-//w3c//dtd html 4.01 ");
    let quirky = system.is_some_and(|system| {
        system.eq_ignore_ascii_case("http://www.ibm.com/data/dtd/v11/ibmxhtml1-transitional.dtd")
    }) || public.as_deref().is_some_and(|public| {
        matches!(
            public,
            "-//w3o//dtd w3 html strict 3.0//en//" | "-/w3c/dtd html 4.0 transitional/en" | "html"
        ) || QUIRKY_PUBLIC.iter().any(|known| public.starts_with(known))
            || system.is_none() && framed(public)
    });
    let limited = public.as_deref().is_some_and(|public| {
        starts(public, "-//w3c//dtd xhtml 1.0 ") || system.is_some() && framed(public)
    });
    match (quirky, limited) {
        (true, _) => Quirks::Full,
        (false, true) => Quirks::Limited,
        (false, false) => Quirks::None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Nul {
    Dropped,
    Replaced,
}

fn without_nul(text: &str) -> Cow<'_, str> {
    match text.contains('\0') {
        true => Cow::Owned(text.replace('\0', "\u{fffd}")),
        false => Cow::Borrowed(text),
    }
}

// text of the page: its references decoded, and any nul dropped or replaced
pub(super) fn decode_text(text: &str, nul: Nul) -> Cow<'_, str> {
    if !text.bytes().any(|b| b == b'&' || b == 0) {
        return Cow::Borrowed(text);
    }
    let text = match nul {
        Nul::Dropped if text.contains('\0') => Cow::Owned(text.replace('\0', "")),
        Nul::Dropped => Cow::Borrowed(text),
        Nul::Replaced => without_nul(text),
    };
    match decode_references(&text, false) {
        Some(decoded) => Cow::Owned(decoded),
        None => text,
    }
}

fn decode_attribute(value: &str) -> String {
    if !value.bytes().any(|b| b == b'&' || b == 0) {
        return value.to_string();
    }
    let value = without_nul(value);
    decode_references(&value, true).unwrap_or_else(|| value.into_owned())
}

// None where the text has no reference in it
fn decode_references(text: &str, attribute: bool) -> Option<String> {
    let mut ampersand = text.find('&')?;
    let mut output = String::with_capacity(text.len());
    let mut copied = 0;
    loop {
        if let Some((decoded, length)) = reference(&text[ampersand..], attribute) {
            output.push_str(&text[copied..ampersand]);
            match decoded {
                Reference::Named(named) => output.push_str(named),
                Reference::Number(ch) => output.push(ch),
            }
            copied = ampersand + length;
        }
        let next = copied.max(ampersand + 1);
        match text[next..].find('&') {
            Some(found) => ampersand = next + found,
            None => break,
        }
    }
    output.push_str(&text[copied..]);
    Some(output)
}

enum Reference {
    Named(&'static str),
    Number(char),
}

// the reference some text starts with, and how long it is written
fn reference(text: &str, attribute: bool) -> Option<(Reference, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(1) == Some(&b'#') {
        let hex = matches!(bytes.get(2), Some(b'x' | b'X'));
        let radix = if hex { 16 } else { 10 };
        let start = if hex { 3 } else { 2 };
        let mut end = start;
        let mut number = 0u32;
        while let Some(digit) = bytes
            .get(end)
            .and_then(|&byte| (byte as char).to_digit(radix))
        {
            number = number.saturating_mul(radix).saturating_add(digit);
            end += 1;
        }
        if end == start {
            return None;
        }
        end += usize::from(bytes.get(end) == Some(&b';'));
        return Some((Reference::Number(numbered(number)), end));
    }
    let end = bytes[1..]
        .iter()
        .position(|byte| !byte.is_ascii_alphanumeric())
        .map_or(bytes.len(), |found| found + 1);
    let name = &text[1..end];
    if name.is_empty() {
        return None;
    }
    let named = crate::entities::decode_named_entity;
    if bytes.get(end) == Some(&b';')
        && let Some(decoded) = named(name)
    {
        return Some((Reference::Named(decoded), end + 1));
    }
    // some old names need no semicolon, and may have more letters after them
    let length = (2..=name.len().min(6))
        .rev()
        .find(|&length| BARE_NAMES.contains(&&name[..length]))?;
    let follows = bytes.get(1 + length);
    if attribute && follows.is_some_and(|&byte| byte == b'=' || byte.is_ascii_alphanumeric()) {
        return None;
    }
    Some((Reference::Named(named(&name[..length])?), 1 + length))
}

fn numbered(number: u32) -> char {
    // what windows-1252 has where unicode has control characters
    const CONTROLS: [u32; 32] = [
        0x20ac, 0x81, 0x201a, 0x192, 0x201e, 0x2026, 0x2020, 0x2021, 0x2c6, 0x2030, 0x160, 0x2039,
        0x152, 0x8d, 0x17d, 0x8f, 0x90, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014,
        0x2dc, 0x2122, 0x161, 0x203a, 0x153, 0x9d, 0x17e, 0x178,
    ];
    let number = match number {
        0x80..=0x9f => CONTROLS[number as usize - 0x80],
        number => number,
    };
    char::from_u32(number)
        .filter(|&ch| ch != '\0')
        .unwrap_or('\u{fffd}')
}

// the named references that are read without their semicolon too
#[rustfmt::skip]
const BARE_NAMES: &[&str] = &[
    "AElig", "AMP", "Aacute", "Acirc", "Agrave", "Aring", "Atilde", "Auml", "COPY", "Ccedil",
    "ETH", "Eacute", "Ecirc", "Egrave", "Euml", "GT", "Iacute", "Icirc", "Igrave", "Iuml", "LT",
    "Ntilde", "Oacute", "Ocirc", "Ograve", "Oslash", "Otilde", "Ouml", "QUOT", "REG", "THORN",
    "Uacute", "Ucirc", "Ugrave", "Uuml", "Yacute", "aacute", "acirc", "acute", "aelig", "agrave",
    "amp", "aring", "atilde", "auml", "brvbar", "ccedil", "cedil", "cent", "copy", "curren",
    "deg", "divide", "eacute", "ecirc", "egrave", "eth", "euml", "frac12", "frac14", "frac34",
    "gt", "iacute", "icirc", "iexcl", "igrave", "iquest", "iuml", "laquo", "lt", "macr", "micro",
    "middot", "nbsp", "not", "ntilde", "oacute", "ocirc", "ograve", "ordf", "ordm", "oslash",
    "otilde", "ouml", "para", "plusmn", "pound", "quot", "raquo", "reg", "sect", "shy", "sup1",
    "sup2", "sup3", "szlig", "thorn", "times", "uacute", "ucirc", "ugrave", "uml", "uuml",
    "yacute", "yen", "yuml",
];
