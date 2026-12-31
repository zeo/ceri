use super::{css_wide_keyword, is_color, is_image, is_valid_anchor_expr, math_unit};
use crate::hashing::HashMap;
use std::sync::OnceLock;

// what properties take, in the value definition syntax the specifications write it in. a line
// names the properties, or a type others refer to, and what they take; a plus inside a type's
// brackets leaves negative numbers out
static GRAMMAR: &str = include_str!("grammar.txt");

#[derive(Clone, Copy, Debug, PartialEq)]
enum Type {
    Color,
    Image,
    Url,
    Text,
    Ident,
    // a name that is not none
    Name,
    // the name of a grid line
    LineName,
    // any whole number but zero
    LineNumber,
    // anchor-size(), or anchor() too where that is allowed
    Anchored(bool),
    Integer,
    // from one up
    Count,
    // from zero to one
    Share,
    // from one to a thousand
    Weight,
    Number,
    Quantity(u8),
}

const NUMBER: u8 = 1;
pub(super) const LENGTH: u8 = 2;
pub(super) const PERCENT: u8 = 4;
pub(super) const ANGLE: u8 = 8;
pub(super) const TIME: u8 = 16;
pub(super) const FLEX: u8 = 32;

#[derive(Debug)]
enum Node {
    Word(&'static str),
    Mark(u8),
    Type(Type, bool),
    Rule(usize),
    Function(&'static str, Box<Node>),
    Sequence(Vec<Node>),
    // all of them in any order
    All(Vec<Node>),
    // one or more of them in any order
    Any(Vec<Node>),
    One(Vec<Node>),
    Repeat {
        node: Box<Node>,
        least: usize,
        most: usize,
        commas: bool,
    },
}

struct Grammar {
    properties: HashMap<&'static str, usize>,
    rules: Vec<Node>,
}

fn grammar() -> &'static Grammar {
    static TABLE: OnceLock<Grammar> = OnceLock::new();
    TABLE.get_or_init(|| {
        let lines = || GRAMMAR.lines().filter_map(|line| line.split_once(": "));
        let mut properties = HashMap::default();
        for (index, (names, _)) in lines().enumerate() {
            properties.extend(names.split(' ').map(|name| (name, index)));
        }
        let rules = lines().map(|(_, text)| Reader::read(text, &properties));
        Grammar {
            rules: rules.collect(),
            properties,
        }
    })
}

struct Reader<'a> {
    words: std::iter::Peekable<std::str::SplitAsciiWhitespace<'static>>,
    names: &'a HashMap<&'static str, usize>,
}

impl Reader<'_> {
    fn read(text: &'static str, names: &HashMap<&'static str, usize>) -> Node {
        let words = text.split_ascii_whitespace().peekable();
        Reader { words, names }.combined(0)
    }

    fn combined(&mut self, level: usize) -> Node {
        let Some(sign) = ["|", "||", "&&"].get(level) else {
            return self.sequence();
        };
        let mut parts = vec![self.combined(level + 1)];
        while self.words.next_if_eq(sign).is_some() {
            parts.push(self.combined(level + 1));
        }
        match (parts.len(), level) {
            (1, _) => parts.remove(0),
            (_, 0) => Node::One(parts),
            (_, 1) => Node::Any(parts),
            _ => Node::All(parts),
        }
    }

    fn sequence(&mut self) -> Node {
        let mut parts = Vec::new();
        while let Some(word) = self.words.next_if(|word| {
            !matches!(*word, "|" | "||" | "&&") && !word.starts_with(']') && !word.starts_with(')')
        }) {
            parts.push(self.part(word));
        }
        match parts.len() {
            1 => parts.remove(0),
            _ => Node::Sequence(parts),
        }
    }

    fn part(&mut self, word: &'static str) -> Node {
        if word == "[" {
            let inner = self.combined(0);
            let close = self.words.next().unwrap_or("]");
            return repeated(inner, &close[1..]);
        }
        if let Some(name) = word.strip_suffix('(') {
            let inner = self.combined(0);
            let close = self.words.next().unwrap_or(")");
            return repeated(Node::Function(name, Box::new(inner)), &close[1..]);
        }
        if matches!(word, "," | "/") {
            return Node::Mark(word.as_bytes()[0]);
        }
        if let Some(end) = word.find('>') {
            let (name, times) = word.split_at(end + 1);
            return repeated(self.named(name), times);
        }
        let end = word.find(['?', '+', '*', '#', '{']).unwrap_or(word.len());
        repeated(Node::Word(&word[..end]), &word[end..])
    }

    fn named(&self, name: &'static str) -> Node {
        if let Some(&rule) = self.names.get(name) {
            return Node::Rule(rule);
        }
        let name = name.trim_matches(['<', '>']);
        let positive = name.ends_with('+');
        let kind = match name.trim_end_matches('+') {
            "color" => Type::Color,
            "image" => Type::Image,
            "url" => Type::Url,
            "string" => Type::Text,
            "ident" => Type::Ident,
            "name" => Type::Name,
            "line-name" => Type::LineName,
            "line-number" => Type::LineNumber,
            "anchor-size" => Type::Anchored(false),
            "anchor" => Type::Anchored(true),
            "integer" => Type::Integer,
            "integer1" => Type::Count,
            "unit-number" => Type::Share,
            "weight" => Type::Weight,
            "number" => Type::Number,
            "length" => Type::Quantity(LENGTH),
            "percentage" => Type::Quantity(PERCENT),
            "lp" => Type::Quantity(LENGTH | PERCENT),
            "angle" => Type::Quantity(ANGLE),
            "time" => Type::Quantity(TIME),
            "flex" => Type::Quantity(FLEX),
            other => unreachable!("the grammar has no type called {other}"),
        };
        Node::Type(kind, positive)
    }
}

fn repeated(node: Node, times: &str) -> Node {
    let (least, most, commas) = match times {
        "" => return node,
        "?" => (0, 1, false),
        "*" => (0, usize::MAX, false),
        "+" => (1, usize::MAX, false),
        "#" => (1, usize::MAX, true),
        _ => {
            let inner = times.trim_matches(['{', '}']);
            let (least, most) = inner.split_once(',').unwrap_or((inner, inner));
            let number = |text: &str| text.parse().unwrap_or(usize::MAX);
            (number(least), number(most), false)
        }
    };
    Node::Repeat {
        node: Box::new(node),
        least,
        most,
        commas,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Word,
    Text,
    Number(f64),
    Quantity(u8, f64),
    // the length of its name, none for a pair of brackets
    Function(usize),
    Mark(u8),
}

#[derive(Clone, Copy, Debug)]
struct Token<'a> {
    kind: Kind,
    text: &'a str,
}

impl<'a> Token<'a> {
    fn function(&self) -> Option<(&'a str, &'a str)> {
        match self.kind {
            Kind::Function(name) => {
                let inner = &self.text[name + 1..];
                Some((&self.text[..name], inner.strip_suffix(')').unwrap_or(inner)))
            }
            _ => None,
        }
    }
}

fn number_length(bytes: &[u8]) -> usize {
    let digits = |from: usize| {
        let rest = &bytes[from.min(bytes.len())..];
        rest.iter().take_while(|byte| byte.is_ascii_digit()).count()
    };
    let sign = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let whole = digits(sign);
    let mut end = sign + whole;
    if bytes.get(end) == Some(&b'.') && digits(end + 1) > 0 {
        end += 1 + digits(end + 1);
    } else if whole == 0 {
        return 0;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let power = digits(end + 1 + sign);
        if power > 0 {
            end += 1 + sign + power;
        }
    }
    end
}

fn word_length(bytes: &[u8]) -> usize {
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'\\' => index += 2,
            _ if byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'_')
                || !byte.is_ascii() =>
            {
                index += 1;
            }
            _ => break,
        }
    }
    index.min(bytes.len())
}

fn tokens(text: &str) -> Option<Vec<Token<'_>>> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        if byte.is_ascii_whitespace() {
            at += 1;
            continue;
        }
        let rest = &bytes[at..];
        let number = number_length(rest);
        let (kind, length) = if number > 0 {
            let value = text[at..at + number].parse().ok()?;
            let unit = match rest.get(number) {
                Some(b'%') => 1,
                _ => word_length(&rest[number..]),
            };
            let kind = match unit {
                0 => Kind::Number(value),
                _ => Kind::Quantity(math_unit(&text[at + number..at + number + unit])?, value),
            };
            (kind, number + unit)
        } else if matches!(byte, b'"' | b'\'') {
            (Kind::Text, super::string_length(rest))
        } else {
            let word = match byte {
                b'#' => 1 + word_length(&rest[1..]),
                b'+' | b'-' if rest.get(1).is_none_or(|next| next.is_ascii_whitespace()) => 0,
                _ => word_length(rest),
            };
            if rest.get(word) == Some(&b'(') {
                let close = super::find_matching_paren_quote_aware(bytes, at + word);
                (
                    Kind::Function(word),
                    close.map_or(rest.len(), |close| close + 1 - at),
                )
            } else if word == 0 {
                (Kind::Mark(byte), 1)
            } else {
                (Kind::Word, word)
            }
        };
        let text = text.get(at..at + length)?;
        found.push(Token { kind, text });
        at += length;
    }
    Some(found)
}

// what a math function comes to, as the bits of the kinds it mixes
fn math_kind(name: &str, inner: &str) -> Option<u8> {
    let name = name.to_ascii_lowercase();
    let known = matches!(
        name.as_str(),
        "" | "calc"
            | "min"
            | "max"
            | "clamp"
            | "round"
            | "mod"
            | "rem"
            | "abs"
            | "sign"
            | "sin"
            | "cos"
            | "tan"
            | "asin"
            | "acos"
            | "atan"
            | "atan2"
            | "pow"
            | "sqrt"
            | "hypot"
            | "log"
            | "exp"
    );
    if !known {
        return None;
    }
    let tokens = tokens(inner)?;
    let mut parts = tokens
        .split(|token| token.kind == Kind::Mark(b','))
        .collect::<Vec<_>>();
    if name == "round"
        && let [way] = parts[0]
        && ["nearest", "up", "down", "to-zero"]
            .iter()
            .any(|known| way.text.eq_ignore_ascii_case(known))
    {
        parts.remove(0);
    }
    let count = parts.len();
    let fits = match name.as_str() {
        "min" | "max" | "hypot" => count >= 1,
        "clamp" => count == 3,
        "round" | "log" => count == 1 || count == 2,
        "mod" | "rem" | "pow" | "atan2" => count == 2,
        _ => count == 1,
    };
    if !fits {
        return None;
    }
    let mut kinds = parts
        .into_iter()
        .filter(|part| {
            !(name == "clamp" && matches!(part, [word] if word.text.eq_ignore_ascii_case("none")))
        })
        .map(sum);
    let first = kinds.next()??;
    let all = kinds.try_fold(first, |all, next| mixed(all, next?))?;
    match name.as_str() {
        "sin" | "cos" | "tan" => (all == NUMBER || all == ANGLE).then_some(NUMBER),
        "asin" | "acos" | "atan" => (all == NUMBER).then_some(ANGLE),
        "atan2" => Some(ANGLE),
        "pow" | "sqrt" | "log" | "exp" => (all == NUMBER).then_some(NUMBER),
        "sign" => Some(NUMBER),
        _ => Some(all),
    }
}

fn mixed(one: u8, other: u8) -> Option<u8> {
    let both = one | other;
    (one == other || both == LENGTH | PERCENT).then_some(both)
}

fn sum(tokens: &[Token<'_>]) -> Option<u8> {
    let mut rest = tokens.iter();
    let mut total = None;
    let mut product = factor(rest.next()?)?;
    while let Some(sign) = rest.next() {
        let Kind::Mark(sign) = sign.kind else {
            return None;
        };
        let next = factor(rest.next()?)?;
        match sign {
            b'*' if product == NUMBER => product = next,
            b'*' if next == NUMBER => {}
            b'/' if next == NUMBER => {}
            b'+' | b'-' => {
                total = Some(match total {
                    Some(total) => mixed(total, product)?,
                    None => product,
                });
                product = next;
            }
            _ => return None,
        }
    }
    total.map_or(Some(product), |total| mixed(total, product))
}

fn factor(token: &Token<'_>) -> Option<u8> {
    match token.kind {
        Kind::Number(_) => Some(NUMBER),
        Kind::Quantity(kind, _) => Some(kind),
        Kind::Function(_) => token
            .function()
            .and_then(|(name, inner)| math_kind(name, inner)),
        Kind::Word => ["e", "pi", "infinity", "-infinity", "nan"]
            .iter()
            .any(|known| token.text.eq_ignore_ascii_case(known))
            .then_some(NUMBER),
        _ => None,
    }
}

fn takes(kind: Type, positive: bool, token: &Token<'_>, bare_lengths: bool) -> bool {
    let text = token.text;
    let number = match token.kind {
        Kind::Number(value) => Some((NUMBER, Some(value))),
        Kind::Quantity(kind, value) => Some((kind, Some(value))),
        Kind::Function(_) => factor(token).map(|kind| (kind, None)),
        _ => None,
    };
    let within = |least: f64, most: f64| {
        number.is_some_and(|(kind, value)| {
            kind == NUMBER && value.is_none_or(|value| (least..=most).contains(&value))
        })
    };
    let integer = || {
        let whole = !matches!(token.kind, Kind::Number(_)) || !text.contains(['.', 'e', 'E']);
        whole && within(f64::MIN, f64::MAX)
    };
    let names = |but: &[&str]| {
        token.kind == Kind::Word
            && !text.starts_with('#')
            && css_wide_keyword(text).is_none()
            && !text.eq_ignore_ascii_case("default")
            && !but.iter().any(|word| text.eq_ignore_ascii_case(word))
    };
    match kind {
        Type::Color => is_color(text),
        Type::Image => is_image(text),
        Type::Url => (token.function()).is_some_and(|(name, _)| name.eq_ignore_ascii_case("url")),
        Type::Anchored(offset) => is_valid_anchor_expr(text, offset),
        Type::Text => token.kind == Kind::Text,
        Type::Ident => names(&[]),
        Type::Name => names(&["none"]),
        Type::LineName => names(&["auto", "span"]),
        Type::LineNumber => number.is_some_and(|(_, value)| value != Some(0.0)) && integer(),
        Type::Integer => integer(),
        Type::Count => within(1.0, f64::MAX) && integer(),
        Type::Share => within(0.0, 1.0),
        Type::Weight => within(1.0, 1000.0),
        Type::Number => within(if positive { 0.0 } else { f64::MIN }, f64::MAX),
        Type::Quantity(taken) => number.is_some_and(|(kind, value)| {
            let zero =
                taken & LENGTH != 0 && kind == NUMBER && (value == Some(0.0) || bare_lengths);
            (zero || kind & !taken == 0) && !(positive && value.is_some_and(|value| value < 0.0))
        }),
    }
}

struct Matcher<'a> {
    rules: &'static [Node],
    tokens: &'a [Token<'a>],
    bare_lengths: bool,
}

fn add(ends: &mut Vec<usize>, end: usize) {
    if !ends.contains(&end) {
        ends.push(end);
    }
}

impl Matcher<'_> {
    // every place the tokens from here on can be left at once they have matched
    fn ends(&self, node: &Node, at: usize) -> Vec<usize> {
        let token = self.tokens.get(at);
        let one = |matches: bool| if matches { vec![at + 1] } else { Vec::new() };
        match node {
            Node::Word(word) => one(token.is_some_and(|token| {
                token.kind == Kind::Word && token.text.eq_ignore_ascii_case(word)
            })),
            Node::Mark(mark) => one(token.is_some_and(|token| token.kind == Kind::Mark(*mark))),
            Node::Type(kind, positive) => {
                one(token.is_some_and(|token| takes(*kind, *positive, token, self.bare_lengths)))
            }
            Node::Rule(rule) => self.ends(&self.rules[*rule], at),
            Node::Function(name, inner) => {
                one(token
                    .and_then(Token::function)
                    .is_some_and(|(called, arguments)| {
                        called.eq_ignore_ascii_case(name)
                            && tokens(arguments).is_some_and(|tokens| {
                                Matcher {
                                    rules: self.rules,
                                    tokens: &tokens,
                                    bare_lengths: false,
                                }
                                .whole(inner)
                            })
                    }))
            }
            Node::Sequence(parts) => parts.iter().fold(vec![at], |from, part| {
                let mut ends = Vec::new();
                for at in from {
                    for end in self.ends(part, at) {
                        add(&mut ends, end);
                    }
                }
                ends
            }),
            Node::One(parts) => {
                let mut ends = Vec::new();
                for part in parts {
                    for end in self.ends(part, at) {
                        add(&mut ends, end);
                    }
                }
                ends
            }
            Node::Any(parts) => self.in_any_order(parts, at, 1),
            Node::All(parts) => self.in_any_order(parts, at, parts.len()),
            Node::Repeat {
                node,
                least,
                most,
                commas,
            } => {
                let mut ends = if *least == 0 { vec![at] } else { Vec::new() };
                let mut from = vec![at];
                let mut count = 0;
                while !from.is_empty() && count < *most {
                    let mut next = Vec::new();
                    for mut at in from {
                        if *commas && count > 0 {
                            let comma = |token: &Token<'_>| token.kind == Kind::Mark(b',');
                            if !self.tokens.get(at).is_some_and(comma) {
                                continue;
                            }
                            at += 1;
                        }
                        for end in self.ends(node, at) {
                            if end > at {
                                add(&mut next, end);
                            }
                        }
                    }
                    count += 1;
                    if count >= *least {
                        for end in &next {
                            add(&mut ends, *end);
                        }
                    }
                    from = next;
                }
                ends
            }
        }
    }

    fn in_any_order(&self, parts: &[Node], at: usize, least: usize) -> Vec<usize> {
        let mut states = vec![(0_u32, at)];
        let mut ends = Vec::new();
        let mut index = 0;
        while let Some(&(used, at)) = states.get(index) {
            index += 1;
            if used.count_ones() as usize >= least {
                add(&mut ends, at);
            }
            for (part, node) in parts.iter().enumerate() {
                if used & 1 << part != 0 {
                    continue;
                }
                for end in self.ends(node, at) {
                    let state = (used | 1 << part, end);
                    if !states.contains(&state) {
                        states.push(state);
                    }
                }
            }
        }
        ends
    }

    fn whole(&self, node: &Node) -> bool {
        self.ends(node, 0).contains(&self.tokens.len())
    }
}

// whether a value is one its property takes, none for a property whose values are not written
// down here; bare lengths are the numbers quirks mode reads as pixels
pub(super) fn accepts(property: &str, value: &str, bare_lengths: bool) -> Option<bool> {
    let grammar = grammar();
    let rule = &grammar.rules[*grammar.properties.get(property)?];
    let matched = tokens(value).is_some_and(|tokens| {
        Matcher {
            rules: &grammar.rules,
            tokens: &tokens,
            bare_lengths,
        }
        .whole(rule)
    });
    Some(matched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_property_with_a_grammar_is_known() {
        for name in grammar().properties.keys() {
            assert!(
                name.starts_with('<') || crate::properties::find(name).is_some(),
                "{name}"
            );
        }
    }
}
