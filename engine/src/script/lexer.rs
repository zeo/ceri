// an on-demand ECMAScript scanner: the parser decides whether a slash starts a regular
// expression and when a closing brace continues a template, so both are rescanned on request

use super::ScriptError;
use crate::hashing::HashMap;
use crate::unicode_tables::{ID_CONTINUE, ID_START};

#[derive(Clone, Debug, PartialEq)]
pub(super) enum TokenKind {
    Eof,
    Identifier(super::JsStr),
    // an identifier written with a unicode escape, which can never be a keyword
    EscapedIdentifier(super::JsStr),
    PrivateName(super::JsStr),
    Punct(&'static str),
    Number(f64),
    // a BigInt literal, as its decimal digits
    BigInt(super::JsStr),
    String(super::JsStr),
    // cooked text is None when a tagged template holds an invalid escape
    Template {
        cooked: Option<super::JsStr>,
        raw: String,
        tail: bool,
    },
    Regex {
        pattern: super::JsStr,
        flags: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Token {
    pub(super) kind: TokenKind,
    pub(super) start: usize,
    pub(super) end: usize,
    // a line terminator sits between this token and the previous one
    pub(super) newline_before: bool,
    // strict mode rejects legacy octal literals and escapes even though sloppy mode allows them
    pub(super) strict_error: Option<&'static str>,
}

pub(super) struct Lexer<'a> {
    source: &'a str,
    position: usize,
    allow_html_comments: bool,
    surrogates: Option<Vec<(usize, u16)>>,
    // the names scanned so far, which most scripts repeat many times
    names: HashMap<&'a str, super::JsStr>,
}

impl<'a> Lexer<'a> {
    pub(super) fn set_position(&mut self, position: usize) {
        self.position = position;
    }
}

#[inline(always)]
fn is_ascii_id_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'$' || b == b'_'
}

#[inline(always)]
fn is_ascii_id_part(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'$' || b == b'_'
}

fn is_line_terminator(character: char) -> bool {
    matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

pub(super) fn is_identifier_start(character: char) -> bool {
    if character.is_ascii() {
        return character.is_ascii_alphabetic() || character == '$' || character == '_';
    }
    in_ranges(ID_START, character as u32)
}

pub(super) fn is_identifier_part(character: char) -> bool {
    if character.is_ascii() {
        return character.is_ascii_alphanumeric() || character == '$' || character == '_';
    }
    in_ranges(ID_CONTINUE, character as u32)
}

fn in_ranges(ranges: &[(u32, u32)], point: u32) -> bool {
    ranges
        .binary_search_by(|&(first, last)| {
            if last < point {
                std::cmp::Ordering::Less
            } else if first > point {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

enum EscapedUnit {
    Char(char),
    Surrogate(u16),
}

// builds utf-8 fast and spills to utf-16 units only when a lone surrogate escape appears
struct LiteralBuf {
    utf8: String,
    units: Option<Vec<u16>>,
}

impl LiteralBuf {
    fn new() -> Self {
        Self {
            utf8: String::new(),
            units: None,
        }
    }

    fn push_char(&mut self, ch: char) {
        if let Some(units) = &mut self.units {
            let mut buf = [0u16; 2];
            units.extend_from_slice(ch.encode_utf16(&mut buf));
        } else {
            self.utf8.push(ch);
        }
    }

    fn push_unit(&mut self, escaped: EscapedUnit) {
        match escaped {
            EscapedUnit::Char(ch) => self.push_char(ch),
            EscapedUnit::Surrogate(unit) => {
                let units = self
                    .units
                    .get_or_insert_with(|| self.utf8.encode_utf16().collect());
                units.push(unit);
            }
        }
    }

    fn finish(self) -> super::JsStr {
        match self.units {
            Some(units) => super::JsStr::from_utf16(&units),
            None => super::JsStr::new(&self.utf8),
        }
    }
}

impl<'a> Lexer<'a> {
    pub(super) fn new(source: &'a str) -> Self {
        Self::with_goal(source, true, None)
    }

    pub(super) fn new_with_surrogates(
        source: &'a str,
        surrogates: Option<Vec<(usize, u16)>>,
    ) -> Self {
        Self::with_goal(source, true, surrogates)
    }

    pub(super) fn new_module(source: &'a str) -> Self {
        Self::with_goal(source, false, None)
    }

    fn with_goal(
        source: &'a str,
        allow_html_comments: bool,
        surrogates: Option<Vec<(usize, u16)>>,
    ) -> Self {
        // a hashbang comment is only allowed as the very first characters
        let position = if source.starts_with("#!") {
            source.find(is_line_terminator).unwrap_or(source.len())
        } else {
            0
        };
        Self {
            source,
            position,
            allow_html_comments,
            surrogates,
            names: HashMap::default(),
        }
    }

    #[inline]
    fn surrogate_at(&self, byte_pos: usize) -> Option<u16> {
        let map = self.surrogates.as_deref()?;
        map.binary_search_by_key(&byte_pos, |&(pos, _)| pos)
            .ok()
            .map(|idx| map[idx].1)
    }

    pub(super) fn source(&self) -> &'a str {
        self.source
    }

    fn error(&self, offset: usize, message: impl Into<String>) -> ScriptError {
        ScriptError {
            offset,
            message: message.into(),
            name: "SyntaxError".to_string(),
        }
    }

    fn peek_char(&self) -> Option<char> {
        self.source[self.position..].chars().next()
    }

    fn peek_char_at(&self, offset: usize) -> Option<char> {
        self.source.get(self.position + offset..)?.chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let character = self.peek_char()?;
        self.position += character.len_utf8();
        Some(character)
    }

    // skips whitespace and comments, reporting whether a line terminator was crossed
    fn skip_trivia(&mut self) -> Result<bool, ScriptError> {
        let bytes = self.source.as_bytes();
        let len = bytes.len();
        let mut pos = self.position;
        let mut newline = false;
        while pos < len {
            match bytes[pos] {
                b' ' | b'\t' | 0x0b | 0x0c => pos += 1,
                b'\n' | b'\r' => {
                    newline = true;
                    pos += 1;
                }
                b'/' if pos + 1 < len && bytes[pos + 1] == b'/' => {
                    pos += 2;
                    while pos < len {
                        let b = bytes[pos];
                        if b == b'\n' || b == b'\r' {
                            break;
                        }
                        if b >= 0x80 {
                            self.position = pos;
                            if let Some(ch) = self.peek_char() {
                                if is_line_terminator(ch) {
                                    break;
                                }
                                pos += ch.len_utf8();
                                continue;
                            }
                            break;
                        }
                        pos += 1;
                    }
                }
                b'/' if pos + 1 < len && bytes[pos + 1] == b'*' => {
                    let start = pos;
                    let Some(end) = self.source[pos + 2..].find("*/") else {
                        self.position = start;
                        return Err(self.error(start, "unterminated comment"));
                    };
                    if !newline {
                        let body = &self.source[pos + 2..pos + 2 + end];
                        newline = body.contains(is_line_terminator);
                    }
                    pos += 2 + end + 2;
                }
                b'<' if self.allow_html_comments && self.source[pos..].starts_with("<!--") => {
                    pos += 4;
                    while pos < len {
                        let b = bytes[pos];
                        if b == b'\n' || b == b'\r' {
                            break;
                        }
                        if b >= 0x80 {
                            self.position = pos;
                            if let Some(ch) = self.peek_char() {
                                if is_line_terminator(ch) {
                                    break;
                                }
                                pos += ch.len_utf8();
                                continue;
                            }
                            break;
                        }
                        pos += 1;
                    }
                }
                b'-' if self.allow_html_comments
                    && (newline || pos == 0)
                    && self.source[pos..].starts_with("-->") =>
                {
                    pos += 3;
                    while pos < len {
                        let b = bytes[pos];
                        if b == b'\n' || b == b'\r' {
                            break;
                        }
                        if b >= 0x80 {
                            self.position = pos;
                            if let Some(ch) = self.peek_char() {
                                if is_line_terminator(ch) {
                                    break;
                                }
                                pos += ch.len_utf8();
                                continue;
                            }
                            break;
                        }
                        pos += 1;
                    }
                }
                b if b >= 0x80 => {
                    self.position = pos;
                    let Some(character) = self.peek_char() else {
                        break;
                    };
                    if is_line_terminator(character) {
                        newline = true;
                        pos += character.len_utf8();
                    } else if character.is_whitespace() || character == '\u{feff}' {
                        pos += character.len_utf8();
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
        self.position = pos;
        Ok(newline)
    }

    pub(super) fn next_token(&mut self) -> Result<Token, ScriptError> {
        let newline_before = self.skip_trivia()?;
        let start = self.position;
        let bytes = self.source.as_bytes();
        if start >= bytes.len() {
            return Ok(Token {
                kind: TokenKind::Eof,
                start,
                end: start,
                newline_before,
                strict_error: None,
            });
        }
        let b = bytes[start];
        let mut strict_error = None;
        let kind = if b < 0x80 {
            if is_ascii_id_start(b) || b == b'\\' {
                let (name, escaped) = self.scan_identifier_name()?;
                if escaped {
                    TokenKind::EscapedIdentifier(name)
                } else {
                    TokenKind::Identifier(name)
                }
            } else if b.is_ascii_digit()
                || (b == b'.' && bytes.get(start + 1).is_some_and(u8::is_ascii_digit))
            {
                let (kind, err) = self.scan_number()?;
                strict_error = err;
                kind
            } else if b == b'"' || b == b'\'' {
                let (text, err) = self.scan_string(b as char)?;
                strict_error = err;
                TokenKind::String(text)
            } else if b == b'`' {
                self.position += 1;
                self.scan_template_part(start)?
            } else if b == b'#'
                && self
                    .peek_char_at(1)
                    .is_some_and(|next| is_identifier_start(next) || next == '\\')
            {
                self.position += 1;
                TokenKind::PrivateName(self.scan_identifier_name()?.0)
            } else {
                self.scan_punctuator(start)?
            }
        } else {
            let character = self.peek_char().expect("not at end");
            if is_identifier_start(character) {
                let (name, escaped) = self.scan_identifier_name()?;
                if escaped {
                    TokenKind::EscapedIdentifier(name)
                } else {
                    TokenKind::Identifier(name)
                }
            } else {
                self.scan_punctuator(start)?
            }
        };
        Ok(Token {
            kind,
            start,
            end: self.position,
            newline_before,
            strict_error,
        })
    }

    // rescans from a token start as a regular expression literal
    pub(super) fn rescan_regex(&mut self, start: usize) -> Result<Token, ScriptError> {
        self.position = start + 1;
        let mut pattern = LiteralBuf::new();
        let mut in_class = false;
        loop {
            let char_pos = self.position;
            let Some(character) = self.bump() else {
                return Err(self.error(start, "unterminated regular expression"));
            };
            if is_line_terminator(character) {
                return Err(self.error(start, "unterminated regular expression"));
            }
            match character {
                '\\' => {
                    pattern.push_char(character);
                    let next_pos = self.position;
                    match self.bump() {
                        Some(next) if !is_line_terminator(next) => {
                            if next == '\u{FFFD}'
                                && let Some(unit) = self.surrogate_at(next_pos)
                            {
                                pattern.push_unit(EscapedUnit::Surrogate(unit));
                            } else {
                                pattern.push_char(next);
                            }
                        }
                        _ => return Err(self.error(start, "unterminated regular expression")),
                    }
                    continue;
                }
                '[' => in_class = true,
                ']' => in_class = false,
                '/' if !in_class => break,
                _ => {}
            }
            if character == '\u{FFFD}'
                && let Some(unit) = self.surrogate_at(char_pos)
            {
                pattern.push_unit(EscapedUnit::Surrogate(unit));
            } else {
                pattern.push_char(character);
            }
        }
        let flags_start = self.position;
        while self.peek_char().is_some_and(is_identifier_part) {
            self.bump();
        }
        Ok(Token {
            kind: TokenKind::Regex {
                pattern: pattern.finish(),
                flags: self.source[flags_start..self.position].to_string(),
            },
            start,
            end: self.position,
            newline_before: false,
            strict_error: None,
        })
    }

    // rescans from a closing brace as the middle or tail of a template literal
    pub(super) fn rescan_template_continuation(
        &mut self,
        start: usize,
    ) -> Result<Token, ScriptError> {
        self.position = start + 1;
        let kind = self.scan_template_part(start)?;
        Ok(Token {
            kind,
            start,
            end: self.position,
            newline_before: false,
            strict_error: None,
        })
    }

    fn scan_identifier_name(&mut self) -> Result<(super::JsStr, bool), ScriptError> {
        let bytes = self.source.as_bytes();
        let start = self.position;
        if start < bytes.len() && is_ascii_id_start(bytes[start]) {
            let mut pos = start + 1;
            while pos < bytes.len() && is_ascii_id_part(bytes[pos]) {
                pos += 1;
            }
            if pos == bytes.len() || (bytes[pos] < 0x80 && bytes[pos] != b'\\') {
                self.position = pos;
                let source = self.source;
                let name = &source[start..pos];
                let name = self.names.entry(name).or_insert_with(|| name.into());
                return Ok((name.clone(), false));
            }
        }
        let mut name = String::new();
        let mut escaped = false;
        loop {
            match self.peek_char() {
                Some('\\') => {
                    self.bump();
                    if self.bump() != Some('u') {
                        return Err(self.error(start, "invalid identifier escape"));
                    }
                    let EscapedUnit::Char(character) = self.scan_unicode_escape(start)? else {
                        return Err(self.error(start, "invalid identifier escape"));
                    };
                    if !(if name.is_empty() {
                        is_identifier_start(character)
                    } else {
                        is_identifier_part(character)
                    }) {
                        return Err(self.error(start, "invalid identifier escape"));
                    }
                    name.push(character);
                    escaped = true;
                }
                Some(character)
                    if if name.is_empty() {
                        is_identifier_start(character)
                    } else {
                        is_identifier_part(character)
                    } =>
                {
                    self.bump();
                    name.push(character);
                }
                _ => break,
            }
        }
        if name.is_empty() {
            return Err(self.error(start, "expected identifier"));
        }
        Ok((name.into(), escaped))
    }

    // after "\u": either four hex digits or a braced code point; surrogate pairs combine
    fn scan_unicode_escape(&mut self, start: usize) -> Result<EscapedUnit, ScriptError> {
        let unit = self.scan_unicode_unit(start)?;
        if (0xd800..0xdc00).contains(&unit) && self.source[self.position..].starts_with("\\u") {
            let saved = self.position;
            self.position += 2;
            if let Ok(low) = self.scan_unicode_unit(start)
                && (0xdc00..0xe000).contains(&low)
            {
                let combined = 0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00);
                return Ok(EscapedUnit::Char(
                    char::from_u32(combined).unwrap_or('\u{fffd}'),
                ));
            }
            self.position = saved;
        }
        if (0xd800..0xe000).contains(&unit) {
            return Ok(EscapedUnit::Surrogate(unit as u16));
        }
        Ok(EscapedUnit::Char(
            char::from_u32(unit).unwrap_or('\u{fffd}'),
        ))
    }

    fn scan_unicode_unit(&mut self, start: usize) -> Result<u32, ScriptError> {
        if self.peek_char() == Some('{') {
            self.bump();
            let digits_start = self.position;
            while self
                .peek_char()
                .is_some_and(|character| character.is_ascii_hexdigit())
            {
                self.bump();
            }
            let digits = &self.source[digits_start..self.position];
            if self.peek_char() != Some('}') || digits.is_empty() {
                return Err(self.error(start, "invalid unicode escape"));
            }
            self.bump();
            let value = u32::from_str_radix(digits, 16)
                .ok()
                .filter(|value| *value <= 0x10ffff)
                .ok_or_else(|| self.error(start, "unicode escape is out of range"))?;
            return Ok(value);
        }
        let digits = self
            .source
            .get(self.position..self.position + 4)
            .filter(|digits| {
                digits
                    .chars()
                    .all(|character| character.is_ascii_hexdigit())
            })
            .ok_or_else(|| self.error(start, "invalid unicode escape"))?;
        self.position += 4;
        Ok(u32::from_str_radix(digits, 16).expect("four hex digits"))
    }

    fn scan_digits(&mut self, radix: u32, start: usize) -> Result<String, ScriptError> {
        let mut digits = String::new();
        let mut previous_separator = true;
        while let Some(character) = self.peek_char() {
            if character == '_' {
                if previous_separator {
                    return Err(self.error(start, "invalid numeric separator"));
                }
                previous_separator = true;
                self.bump();
                continue;
            }
            if !character.is_digit(radix) {
                break;
            }
            digits.push(character);
            previous_separator = false;
            self.bump();
        }
        if previous_separator && !digits.is_empty() {
            return Err(self.error(start, "invalid numeric separator"));
        }
        Ok(digits)
    }

    fn scan_number(&mut self) -> Result<(TokenKind, Option<&'static str>), ScriptError> {
        let start = self.position;
        let bytes = self.source.as_bytes();
        if start < bytes.len() && bytes[start].is_ascii_digit() {
            if bytes[start] == b'0' {
                if !matches!(
                    bytes.get(start + 1).copied(),
                    Some(
                        b'0'..=b'9'
                        | b'x'
                        | b'X'
                        | b'o'
                        | b'O'
                        | b'b'
                        | b'B'
                        | b'.'
                        | b'e'
                        | b'E'
                        | b'_'
                        | b'n'
                        | b'a'..=b'z'
                        | b'A'..=b'Z'
                        | b'$'
                        | b'\\'
                        | 0x80..=0xff,
                    )
                ) {
                    self.position = start + 1;
                    return Ok((TokenKind::Number(0.0), None));
                }
            } else {
                let mut pos = start;
                let mut val = 0u64;
                while pos < bytes.len() && bytes[pos].is_ascii_digit() && pos - start < 15 {
                    val = val * 10 + u64::from(bytes[pos] - b'0');
                    pos += 1;
                }
                if !matches!(
                    bytes.get(pos).copied(),
                    Some(
                        b'0'..=b'9'
                        | b'.'
                        | b'e'
                        | b'E'
                        | b'_'
                        | b'n'
                        | b'a'..=b'z'
                        | b'A'..=b'Z'
                        | b'$'
                        | b'\\'
                        | 0x80..=0xff,
                    )
                ) {
                    self.position = pos;
                    return Ok((TokenKind::Number(val as f64), None));
                }
            }
        }
        let prefix = self.source[self.position..]
            .get(..2)
            .map(str::to_ascii_lowercase);
        let radix = match prefix.as_deref() {
            Some("0x") => Some(16),
            Some("0o") => Some(8),
            Some("0b") => Some(2),
            _ => None,
        };
        let mut integer_digits: Option<(String, u32)> = None;
        let mut strict_error = None;
        let value = if let Some(radix) = radix {
            self.position += 2;
            let digits = self.scan_digits(radix, start)?;
            if digits.is_empty() {
                return Err(self.error(start, "missing digits after a radix prefix"));
            }
            integer_digits = Some((digits.clone(), radix));
            digits.chars().fold(0.0_f64, |value, digit| {
                value * f64::from(radix) + f64::from(digit.to_digit(radix).expect("digit"))
            })
        } else if self.peek_char() == Some('0')
            && self
                .peek_char_at(1)
                .is_some_and(|next| next.is_ascii_digit())
        {
            // legacy octal, or decimal when an 8 or 9 appears; numeric separators are forbidden
            self.bump();
            let mut digits = String::new();
            while let Some(character) = self.peek_char() {
                if character == '_' {
                    return Err(self.error(start, "invalid numeric separator"));
                }
                if !character.is_ascii_digit() {
                    break;
                }
                digits.push(character);
                self.bump();
            }
            strict_error = Some("octal literals are not allowed in strict mode");
            if digits.chars().all(|digit| digit < '8') {
                digits.chars().fold(0.0_f64, |value, digit| {
                    value * 8.0 + f64::from(digit as u8 - b'0')
                })
            } else {
                digits.parse::<f64>().unwrap_or(f64::NAN)
            }
        } else {
            if self.peek_char() == Some('0') && self.peek_char_at(1) == Some('_') {
                return Err(self.error(start, "invalid numeric separator"));
            }
            let mut text = self.scan_digits(10, start)?;
            if !matches!(self.peek_char(), Some('.' | 'e' | 'E')) {
                integer_digits = Some((text.clone(), 10));
            }
            if self.peek_char() == Some('.') {
                self.bump();
                text.push('.');
                text.push_str(&self.scan_digits(10, start)?);
            }
            if matches!(self.peek_char(), Some('e' | 'E')) {
                let sign = self.peek_char_at(1);
                let has_sign = matches!(sign, Some('+' | '-'));
                let digit_at = if has_sign { 2 } else { 1 };
                if self
                    .peek_char_at(digit_at)
                    .is_some_and(|character| character.is_ascii_digit())
                {
                    self.bump();
                    text.push('e');
                    if has_sign {
                        text.push(self.bump().expect("sign"));
                    }
                    text.push_str(&self.scan_digits(10, start)?);
                }
            }
            if text.starts_with('.') {
                text.insert(0, '0');
            }
            text.parse::<f64>()
                .map_err(|_| self.error(start, "invalid number"))?
        };
        if self.peek_char() == Some('n') {
            let Some((digits, radix)) = integer_digits else {
                return Err(self.error(start, "invalid BigInt literal"));
            };
            self.bump();
            if self.peek_char().is_some_and(is_identifier_start) {
                return Err(self.error(start, "identifier starts right after a number"));
            }
            let value = super::bigint::BigInt::parse_radix(&digits, radix)
                .ok_or_else(|| self.error(start, "invalid BigInt literal"))?;
            return Ok((TokenKind::BigInt(value.to_string_radix(10).into()), None));
        }
        if self.peek_char().is_some_and(is_identifier_start) {
            return Err(self.error(start, "identifier starts right after a number"));
        }
        Ok((TokenKind::Number(value), strict_error))
    }

    // the escape after a backslash; None for a line continuation, Err for a bad escape
    fn scan_escape(
        &mut self,
        start: usize,
        template: bool,
    ) -> Result<(Option<EscapedUnit>, bool), ScriptError> {
        let Some(character) = self.bump() else {
            return Err(self.error(start, "unterminated escape"));
        };
        let mut legacy = false;
        let decoded = match character {
            'n' => EscapedUnit::Char('\n'),
            'r' => EscapedUnit::Char('\r'),
            't' => EscapedUnit::Char('\t'),
            'b' => EscapedUnit::Char('\u{8}'),
            'f' => EscapedUnit::Char('\u{c}'),
            'v' => EscapedUnit::Char('\u{b}'),
            '0' if !self.peek_char().is_some_and(|next| next.is_ascii_digit()) => {
                EscapedUnit::Char('\0')
            }
            '0'..='7' => {
                if template {
                    return Err(self.error(start, "octal escapes are not allowed in templates"));
                }
                legacy = true;
                let mut value = character.to_digit(8).expect("octal digit");
                let limit = if character <= '3' { 2 } else { 1 };
                for _ in 0..limit {
                    match self.peek_char().and_then(|next| next.to_digit(8)) {
                        Some(digit) => {
                            value = value * 8 + digit;
                            self.bump();
                        }
                        None => break,
                    }
                }
                EscapedUnit::Char(char::from_u32(value).unwrap_or('\u{fffd}'))
            }
            '8' | '9' => {
                if template {
                    return Err(self.error(start, "invalid escape in template"));
                }
                legacy = true;
                EscapedUnit::Char(character)
            }
            'x' => {
                let digits = self
                    .source
                    .get(self.position..self.position + 2)
                    .filter(|digits| {
                        digits
                            .chars()
                            .all(|character| character.is_ascii_hexdigit())
                    })
                    .ok_or_else(|| self.error(start, "invalid hexadecimal escape"))?;
                self.position += 2;
                EscapedUnit::Char(
                    char::from_u32(u32::from_str_radix(digits, 16).expect("hex")).expect("byte"),
                )
            }
            'u' => self.scan_unicode_escape(start)?,
            '\r' => {
                if self.peek_char() == Some('\n') {
                    self.bump();
                }
                return Ok((None, false));
            }
            '\n' | '\u{2028}' | '\u{2029}' => return Ok((None, false)),
            other => EscapedUnit::Char(other),
        };
        Ok((Some(decoded), legacy))
    }

    fn scan_string(
        &mut self,
        quote: char,
    ) -> Result<(super::JsStr, Option<&'static str>), ScriptError> {
        let start = self.position;
        let bytes = self.source.as_bytes();
        let q = quote as u8;
        if self.surrogates.is_none() {
            let mut pos = start + 1;
            while pos < bytes.len() {
                let b = bytes[pos];
                if b == q {
                    self.position = pos + 1;
                    let raw = &self.source[start + 1..pos];
                    let text = if raw.len() <= 64 {
                        if let Some(existing) = self.names.get(raw) {
                            existing.clone()
                        } else if self.names.len() < 512 {
                            let interned = super::JsStr::new(raw);
                            self.names.insert(raw, interned.clone());
                            interned
                        } else {
                            super::JsStr::new(raw)
                        }
                    } else {
                        super::JsStr::new(raw)
                    };
                    return Ok((text, None));
                }
                if b == b'\\' || b == b'\n' || b == b'\r' {
                    break;
                }
                pos += 1;
            }
        }
        self.bump();
        let mut value = LiteralBuf::new();
        let mut strict_error = None;
        loop {
            let char_pos = self.position;
            let Some(character) = self.bump() else {
                return Err(self.error(start, "unterminated string"));
            };
            if character == quote {
                return Ok((value.finish(), strict_error));
            }
            match character {
                '\\' => {
                    let (escaped, legacy) = self.scan_escape(start, false)?;
                    if legacy {
                        strict_error =
                            Some("octal escape sequences are not allowed in strict mode");
                    }
                    if let Some(escaped) = escaped {
                        value.push_unit(escaped);
                    }
                }
                '\n' | '\r' => return Err(self.error(start, "unterminated string")),
                other => {
                    if other == '\u{FFFD}'
                        && let Some(unit) = self.surrogate_at(char_pos)
                    {
                        value.push_unit(EscapedUnit::Surrogate(unit));
                    } else {
                        value.push_char(other);
                    }
                }
            }
        }
    }

    // reads template text up to "${" or the closing backtick
    fn scan_template_part(&mut self, start: usize) -> Result<TokenKind, ScriptError> {
        let mut cooked = Some(LiteralBuf::new());
        let mut raw = String::new();
        loop {
            let char_pos = self.position;
            let Some(character) = self.bump() else {
                return Err(self.error(start, "unterminated template literal"));
            };
            match character {
                '`' => {
                    return Ok(TokenKind::Template {
                        cooked: cooked.map(LiteralBuf::finish),
                        raw,
                        tail: true,
                    });
                }
                '$' if self.peek_char() == Some('{') => {
                    self.bump();
                    return Ok(TokenKind::Template {
                        cooked: cooked.map(LiteralBuf::finish),
                        raw,
                        tail: false,
                    });
                }
                '\\' => {
                    let escape_start = self.position;
                    match self.scan_escape(start, true) {
                        Ok((escaped, _)) => {
                            if let (Some(text), Some(escaped)) = (cooked.as_mut(), escaped) {
                                text.push_unit(escaped);
                            }
                        }
                        // tagged templates keep going with an undefined cooked string
                        Err(_) => cooked = None,
                    }
                    raw.push('\\');
                    raw.push_str(
                        &self.source[escape_start..self.position]
                            .replace("\r\n", "\n")
                            .replace('\r', "\n"),
                    );
                }
                '\r' => {
                    if self.peek_char() == Some('\n') {
                        self.bump();
                    }
                    if let Some(text) = cooked.as_mut() {
                        text.push_char('\n');
                    }
                    raw.push('\n');
                }
                other => {
                    if let Some(text) = cooked.as_mut() {
                        if other == '\u{FFFD}'
                            && let Some(unit) = self.surrogate_at(char_pos)
                        {
                            text.push_unit(EscapedUnit::Surrogate(unit));
                        } else {
                            text.push_char(other);
                        }
                    }
                    raw.push(other);
                }
            }
        }
    }

    fn scan_punctuator(&mut self, start: usize) -> Result<TokenKind, ScriptError> {
        let bytes = self.source.as_bytes();
        let pos = self.position;
        let b0 = bytes[pos];
        let b1 = bytes.get(pos + 1).copied().unwrap_or(0);
        let b2 = bytes.get(pos + 2).copied().unwrap_or(0);
        let b3 = bytes.get(pos + 3).copied().unwrap_or(0);
        let punct: Option<&'static str> = match b0 {
            b'{' => Some("{"),
            b'}' => Some("}"),
            b'(' => Some("("),
            b')' => Some(")"),
            b'[' => Some("["),
            b']' => Some("]"),
            b';' => Some(";"),
            b',' => Some(","),
            b':' => Some(":"),
            b'~' => Some("~"),
            b'@' => Some("@"),
            b'.' => Some(if b1 == b'.' && b2 == b'.' { "..." } else { "." }),
            b'=' => Some(match b1 {
                b'=' => {
                    if b2 == b'=' {
                        "==="
                    } else {
                        "=="
                    }
                }
                b'>' => "=>",
                _ => "=",
            }),
            b'!' => Some(if b1 == b'=' {
                if b2 == b'=' { "!==" } else { "!=" }
            } else {
                "!"
            }),
            b'<' => Some(match b1 {
                b'<' => {
                    if b2 == b'=' {
                        "<<="
                    } else {
                        "<<"
                    }
                }
                b'=' => "<=",
                _ => "<",
            }),
            b'>' => Some(match b1 {
                b'>' => match b2 {
                    b'>' => {
                        if b3 == b'=' {
                            ">>>="
                        } else {
                            ">>>"
                        }
                    }
                    b'=' => ">>=",
                    _ => ">>",
                },
                b'=' => ">=",
                _ => ">",
            }),
            b'+' => Some(match b1 {
                b'+' => "++",
                b'=' => "+=",
                _ => "+",
            }),
            b'-' => Some(match b1 {
                b'-' => "--",
                b'=' => "-=",
                _ => "-",
            }),
            b'*' => Some(match b1 {
                b'*' => {
                    if b2 == b'=' {
                        "**="
                    } else {
                        "**"
                    }
                }
                b'=' => "*=",
                _ => "*",
            }),
            b'%' => Some(if b1 == b'=' { "%=" } else { "%" }),
            b'&' => Some(match b1 {
                b'&' => {
                    if b2 == b'=' {
                        "&&="
                    } else {
                        "&&"
                    }
                }
                b'=' => "&=",
                _ => "&",
            }),
            b'|' => Some(match b1 {
                b'|' => {
                    if b2 == b'=' {
                        "||="
                    } else {
                        "||"
                    }
                }
                b'=' => "|=",
                _ => "|",
            }),
            b'^' => Some(if b1 == b'=' { "^=" } else { "^" }),
            b'/' => Some(if b1 == b'=' { "/=" } else { "/" }),
            b'?' => Some(match b1 {
                b'?' => {
                    if b2 == b'=' {
                        "??="
                    } else {
                        "??"
                    }
                }
                // "?." followed by a digit is a conditional with a decimal number
                b'.' if !b2.is_ascii_digit() => "?.",
                _ => "?",
            }),
            _ => None,
        };
        if let Some(punctuator) = punct {
            self.position += punctuator.len();
            return Ok(TokenKind::Punct(punctuator));
        }
        let character = self.source[pos..].chars().next().expect("not at end");
        Err(self.error(start, format!("unexpected character {character:?}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_identifier_characters_agree_with_the_tables() {
        for character in (0u8..128).map(char::from) {
            let point = character as u32;
            let special = character == '$' || character == '_';
            assert_eq!(
                is_identifier_start(character),
                special || in_ranges(ID_START, point),
                "{character:?}"
            );
            assert_eq!(
                is_identifier_part(character),
                special || in_ranges(ID_CONTINUE, point),
                "{character:?}"
            );
        }
    }

    fn kinds(source: &str) -> Vec<TokenKind> {
        let mut lexer = Lexer::new(source);
        let mut output = Vec::new();
        loop {
            let token = lexer.next_token().expect("source should scan");
            if token.kind == TokenKind::Eof {
                return output;
            }
            output.push(token.kind);
        }
    }

    #[test]
    fn numbers_cover_every_literal_form() {
        assert_eq!(
            kinds("0x1F 0o17 0b101 1_000 .5 2e3 1.5E-2 017 019"),
            [31.0, 15.0, 5.0, 1000.0, 0.5, 2000.0, 0.015, 15.0, 19.0]
                .map(TokenKind::Number)
                .to_vec()
        );
        assert_eq!(
            kinds("10n 0xffn 0b11n"),
            ["10", "255", "3"]
                .map(|digits| TokenKind::BigInt(digits.into()))
                .to_vec()
        );
        assert!(Lexer::new("1.5n").next_token().is_err());
        assert!(Lexer::new("1__0").next_token().is_err());
        assert!(Lexer::new("3in").next_token().is_err());
    }

    #[test]
    fn strings_decode_every_escape() {
        assert_eq!(
            kinds(
                r#"'a\x41B\u{1F600}😀\n\0' "q\
r""#
            ),
            vec![
                TokenKind::String("aAB\u{1F600}\u{1F600}\n\0".into()),
                TokenKind::String("qr".into()),
            ]
        );
    }

    #[test]
    fn punctuators_take_the_longest_match_and_track_newlines() {
        assert_eq!(
            kinds("a >>>= b ?? c?.d ?.5"),
            vec![
                TokenKind::Identifier("a".into()),
                TokenKind::Punct(">>>="),
                TokenKind::Identifier("b".into()),
                TokenKind::Punct("??"),
                TokenKind::Identifier("c".into()),
                TokenKind::Punct("?."),
                TokenKind::Identifier("d".into()),
                TokenKind::Punct("?"),
                TokenKind::Number(0.5),
            ]
        );
        let mut lexer = Lexer::new("a /* x\n */ b");
        assert!(!lexer.next_token().unwrap().newline_before);
        assert!(lexer.next_token().unwrap().newline_before);
    }

    #[test]
    fn regex_and_template_rescans_follow_the_parser() {
        let mut lexer = Lexer::new("/[/]\\//gi");
        let slash = lexer.next_token().unwrap();
        assert_eq!(slash.kind, TokenKind::Punct("/"));
        let regex = lexer.rescan_regex(slash.start).unwrap();
        assert_eq!(
            regex.kind,
            TokenKind::Regex {
                pattern: "[/]\\/".into(),
                flags: "gi".to_string()
            }
        );
        let mut lexer = Lexer::new("`a${b}c\\u{41}`");
        assert_eq!(
            lexer.next_token().unwrap().kind,
            TokenKind::Template {
                cooked: Some("a".into()),
                raw: "a".to_string(),
                tail: false
            }
        );
        lexer.next_token().unwrap();
        let close = lexer.next_token().unwrap();
        assert_eq!(close.kind, TokenKind::Punct("}"));
        assert_eq!(
            lexer
                .rescan_template_continuation(close.start)
                .unwrap()
                .kind,
            TokenKind::Template {
                cooked: Some("cA".into()),
                raw: "c\\u{41}".to_string(),
                tail: true
            }
        );
    }

    #[test]
    fn identifiers_take_unicode_escapes_and_private_names() {
        assert_eq!(
            kinds("caf\u{e9} \\u0061b #secret $_"),
            vec![
                TokenKind::Identifier("café".into()),
                TokenKind::EscapedIdentifier("ab".into()),
                TokenKind::PrivateName("secret".into()),
                TokenKind::Identifier("$_".into()),
            ]
        );
    }

    #[test]
    fn string_literals_intern_short_unescaped_and_bound_table() {
        let mut lexer = Lexer::new(r#"'hello' "hello" 'a\x42' 'a\x42'"#);
        let first = match lexer.next_token().unwrap().kind {
            TokenKind::String(s) => s,
            other => panic!("expected string, got {other:?}"),
        };
        let second = match lexer.next_token().unwrap().kind {
            TokenKind::String(s) => s,
            other => panic!("expected string, got {other:?}"),
        };
        assert_eq!(first.as_raw_ptr(), second.as_raw_ptr());
        let esc1 = match lexer.next_token().unwrap().kind {
            TokenKind::String(s) => s,
            other => panic!("expected string, got {other:?}"),
        };
        let esc2 = match lexer.next_token().unwrap().kind {
            TokenKind::String(s) => s,
            other => panic!("expected string, got {other:?}"),
        };
        assert_ne!(esc1.as_raw_ptr(), esc2.as_raw_ptr());

        let long_lit = "x".repeat(65);
        let long_src = format!("'{long_lit}' '{long_lit}'");
        let mut lexer = Lexer::new(&long_src);
        let l1 = match lexer.next_token().unwrap().kind {
            TokenKind::String(s) => s,
            other => panic!("expected string, got {other:?}"),
        };
        let l2 = match lexer.next_token().unwrap().kind {
            TokenKind::String(s) => s,
            other => panic!("expected string, got {other:?}"),
        };
        assert_ne!(l1.as_raw_ptr(), l2.as_raw_ptr());

        // identifiers share the same 512-entry intern table
        let mut src = String::from("sharedId ");
        for i in 0..512 {
            src.push_str(&format!("'k{i}' "));
        }
        src.push_str("'k511' 'k511' 'sharedId'");
        let mut lexer = Lexer::new(&src);
        let id = match lexer.next_token().unwrap().kind {
            TokenKind::Identifier(s) => s,
            other => panic!("expected identifier, got {other:?}"),
        };
        for _ in 0..512 {
            lexer.next_token().unwrap();
        }
        let extra1 = match lexer.next_token().unwrap().kind {
            TokenKind::String(s) => s,
            other => panic!("expected string, got {other:?}"),
        };
        let extra2 = match lexer.next_token().unwrap().kind {
            TokenKind::String(s) => s,
            other => panic!("expected string, got {other:?}"),
        };
        let shared = match lexer.next_token().unwrap().kind {
            TokenKind::String(s) => s,
            other => panic!("expected string, got {other:?}"),
        };
        assert_eq!(lexer.names.len(), 512);
        assert_ne!(extra1.as_raw_ptr(), extra2.as_raw_ptr());
        assert_eq!(id.as_raw_ptr(), shared.as_raw_ptr());
    }
}
