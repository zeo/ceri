// an engine-owned regular expression implementation: a parser for the ECMAScript pattern
// grammar (with the web-compatibility extensions outside unicode mode), a compiler to a small
// instruction set, and a backtracking matcher with an explicit stack and a step limit so a
// pathological pattern fails instead of hanging the page; subjects are UTF-16 code units

mod network;
pub use network::{NetworkRegex, NetworkRegexError};

use std::collections::VecDeque;
use std::rc::Rc;

const MAX_STEPS: u64 = 20_000_000;
const MAX_PROGRAM: usize = 200_000;
const MAX_LED_PROGRAM: usize = 4096;
const PATTERN_CACHE_LIMIT: usize = 512;

struct PatternCache {
    entries: crate::hashing::HashMap<String, Vec<(Flags, Rc<Regex>)>>,
    order: VecDeque<String>,
    count: usize,
}

impl PatternCache {
    fn new() -> Self {
        Self {
            entries: crate::hashing::HashMap::default(),
            order: VecDeque::new(),
            count: 0,
        }
    }

    fn get(&self, pattern: &str, flags: Flags) -> Option<Rc<Regex>> {
        self.entries
            .get(pattern)
            .and_then(|compiled| compiled.iter().find(|(known, _)| *known == flags))
            .map(|(_, regex)| regex.clone())
    }

    fn insert(&mut self, pattern: String, flags: Flags, regex: Rc<Regex>) {
        if self
            .entries
            .get(&pattern)
            .is_some_and(|compiled| compiled.iter().any(|(known, _)| *known == flags))
        {
            return;
        }
        while self.count >= PATTERN_CACHE_LIMIT {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.count = self.count.saturating_sub(removed.len());
            }
        }
        match self.entries.entry(pattern) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                entry.get_mut().push((flags, regex));
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                self.order.push_back(entry.key().clone());
                entry.insert(vec![(flags, regex)]);
            }
        }
        self.count += 1;
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.order.clear();
        self.order.shrink_to_fit();
        self.count = 0;
    }
}

thread_local! {
    static PATTERN_CACHE: std::cell::RefCell<PatternCache> =
        std::cell::RefCell::new(PatternCache::new());
}

pub(super) fn clear_pattern_cache() {
    PATTERN_CACHE.with(|cache| cache.borrow_mut().clear());
}

pub(super) fn compile_cached_js(pattern: &super::JsStr, flags: &str) -> Result<Rc<Regex>, String> {
    let parsed = Flags::parse(flags)?;
    let cacheable = !pattern.has_surrogates();
    if cacheable
        && let Some(regex) =
            PATTERN_CACHE.with(|cache| cache.borrow().get(pattern.as_str(), parsed))
    {
        return Ok(regex);
    }
    let regex = Regex::new_js(pattern, parsed)
        .map_err(|message| format!("Invalid regular expression: /{pattern}/{flags}: {message}"))?;
    let regex = Rc::new(regex);
    if cacheable {
        PATTERN_CACHE.with(|cache| {
            cache
                .borrow_mut()
                .insert(pattern.to_string(), parsed, regex.clone());
        });
    }
    Ok(regex)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Flags {
    pub(super) global: bool,
    pub(super) ignore_case: bool,
    pub(super) multiline: bool,
    pub(super) dot_all: bool,
    pub(super) unicode: bool,
    pub(super) unicode_sets: bool,
    pub(super) sticky: bool,
    pub(super) has_indices: bool,
}

impl Flags {
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let mut flags = Flags::default();
        for character in text.chars() {
            let slot = match character {
                'g' => &mut flags.global,
                'i' => &mut flags.ignore_case,
                'm' => &mut flags.multiline,
                's' => &mut flags.dot_all,
                'u' => &mut flags.unicode,
                'v' => &mut flags.unicode_sets,
                'y' => &mut flags.sticky,
                'd' => &mut flags.has_indices,
                other => return Err(format!("Invalid regular expression flags '{other}'")),
            };
            if *slot {
                return Err(format!("Invalid regular expression flags '{text}'"));
            }
            *slot = true;
        }
        if flags.unicode && flags.unicode_sets {
            return Err(format!("Invalid regular expression flags '{text}'"));
        }
        Ok(flags)
    }

    // the canonical flags string, in the order the flags getter reports them
    pub(super) fn text(&self) -> String {
        let mut text = String::new();
        for (on, letter) in [
            (self.has_indices, 'd'),
            (self.global, 'g'),
            (self.ignore_case, 'i'),
            (self.multiline, 'm'),
            (self.dot_all, 's'),
            (self.unicode, 'u'),
            (self.unicode_sets, 'v'),
            (self.sticky, 'y'),
        ] {
            if on {
                text.push(letter);
            }
        }
        text
    }

    fn full_unicode(&self) -> bool {
        self.unicode || self.unicode_sets
    }
}

type Property = &'static [(u32, u32)];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Class {
    ranges: Vec<(u32, u32)>,
    properties: Vec<(Property, bool)>,
    negated: bool,
    ignore_case: bool,
}

#[derive(Clone, Debug)]
enum Node {
    Empty,
    Char(u32, bool),
    Any(bool),
    Class(Class),
    RgiEmoji,
    Start(bool),
    End(bool),
    Boundary(bool, bool),
    Group(Box<Node>, Option<usize>),
    Look {
        node: Box<Node>,
        behind: bool,
        negate: bool,
    },
    Backref(usize, bool),
    NamedBackref(String, bool),
    Concat(Vec<Node>),
    Alternate(Vec<Node>),
    Repeat {
        node: Box<Node>,
        min: u32,
        max: Option<u32>,
        greedy: bool,
    },
}

#[derive(Clone, Copy, Debug)]
enum Inst {
    Char(u32, bool),
    Any(bool),
    Class(usize),
    RgiEmoji,
    Split(usize, usize),
    Jump(usize),
    Save(usize),
    Start(bool),
    End(bool),
    Boundary(bool, bool),
    Backref(usize, bool),
    NamedBackref(usize, bool),
    Look {
        end: usize,
        behind: bool,
        negate: bool,
    },
    // records the position where a loop iteration began, to stop empty iterations
    Mark(usize),
    // fails when the iteration that began at the mark consumed nothing
    Progress(usize),
    // resets the captures of a quantified group at the start of each iteration
    Clear(usize, usize),
    // a greedy run of one character test, taken whole and given back one unit at a time
    Star {
        atom: Atom,
        min: u32,
        max: Option<u32>,
    },
    Match,
}

// a test of one code unit, outside unicode mode where every character is one unit
#[derive(Clone, Copy, Debug)]
enum Atom {
    Char(u32, bool),
    Any(bool),
    Class(usize),
}

// the characters a match of the program from some step on can begin with
#[derive(Clone, Copy, Debug, Default)]
struct Lead {
    ascii: u128,
    // whether one outside ascii may
    other: bool,
    // whether it can match without reading one there
    empty: bool,
}

impl Lead {
    const ANY: Self = Self {
        ascii: u128::MAX,
        other: true,
        empty: true,
    };

    fn allows(&self, unit: Option<&u16>) -> bool {
        self.empty
            || unit.is_some_and(|&unit| match unit {
                0..128 => self.ascii & (1 << unit) != 0,
                _ => self.other,
            })
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum AsciiSplit {
    One(u8),
    Two(u8, u8),
    Mask(u128),
}

impl AsciiSplit {
    fn from_mask(mask: u128) -> Self {
        match mask.count_ones() {
            1 => Self::One(mask.trailing_zeros() as u8),
            2 => {
                let first = mask.trailing_zeros() as u8;
                let rest = mask & !(1u128 << first);
                Self::Two(first, rest.trailing_zeros() as u8)
            }
            _ => Self::Mask(mask),
        }
    }
}

pub(super) enum AsciiFast {
    Class {
        mask: u128,
        repeat_plus: bool,
        capture1: bool,
    },
    Literal {
        bytes: Box<[u8]>,
        ignore_case: bool,
        capture1: bool,
    },
}

impl AsciiFast {
    #[inline]
    pub(super) fn has_capture1(&self) -> bool {
        match self {
            Self::Class { capture1, .. } | Self::Literal { capture1, .. } => *capture1,
        }
    }

    #[inline]
    pub(super) fn find_next(&self, hay: &[u8], from: usize) -> Option<(usize, usize)> {
        if from >= hay.len() {
            return None;
        }
        match self {
            Self::Class {
                mask, repeat_plus, ..
            } => {
                let mask = *mask;
                let mut i = from;
                while i < hay.len() {
                    let b = hay[i];
                    if b < 128 && (mask & (1u128 << b)) != 0 {
                        let mut end = i + 1;
                        if *repeat_plus {
                            while end < hay.len() {
                                let nb = hay[end];
                                if nb < 128 && (mask & (1u128 << nb)) != 0 {
                                    end += 1;
                                } else {
                                    break;
                                }
                            }
                        }
                        return Some((i, end));
                    }
                    i += 1;
                }
                None
            }
            Self::Literal {
                bytes, ignore_case, ..
            } => {
                let n = bytes.len();
                if hay.len() - from < n {
                    return None;
                }
                if !*ignore_case {
                    if n == 1 {
                        let b0 = bytes[0];
                        return hay[from..]
                            .iter()
                            .position(|&b| b == b0)
                            .map(|off| (from + off, from + off + 1));
                    }
                    // safety: caller guarantees ASCII hay and ASCII literal bytes
                    let hay_str = unsafe { std::str::from_utf8_unchecked(&hay[from..]) };
                    let needle_str = unsafe { std::str::from_utf8_unchecked(bytes) };
                    return hay_str
                        .find(needle_str)
                        .map(|off| (from + off, from + off + n));
                }
                let first_lo = bytes[0].to_ascii_lowercase();
                let limit = hay.len() - n;
                let mut i = from;
                while i <= limit {
                    if hay[i].to_ascii_lowercase() == first_lo
                        && hay[i + 1..i + n].eq_ignore_ascii_case(&bytes[1..])
                    {
                        return Some((i, i + n));
                    }
                    i += 1;
                }
                None
            }
        }
    }
}

pub(super) struct Regex {
    program: Vec<Inst>,
    classes: Vec<Class>,
    // which ascii units each class matches, a bit each
    class_ascii: Vec<u128>,
    // capture groups, group 0 included
    pub(super) groups: usize,
    pub(super) names: Vec<(String, Vec<usize>)>,
    marks: usize,
    pub(super) flags: Flags,
    // what each way of a split begins with, and what follows a run, by step
    leads: std::cell::OnceCell<Vec<[Lead; 2]>>,
    // which ascii units a one-character pattern matches, worked out on the first split by it
    ascii_units: std::cell::OnceCell<Option<u128>>,
    // pre-classified ascii fast split pattern (single unit or greedy `+` repeat)
    ascii_split: std::cell::OnceCell<Option<(AsciiSplit, bool)>>,
    // pre-classified ascii fast replace/search pattern
    ascii_fast: std::cell::OnceCell<Option<AsciiFast>>,
    // whether every way through the program begins by asking for the start of the text
    anchored: std::cell::OnceCell<bool>,
}

// the start and end of each group, group 0 first
type Captures = Vec<Option<(usize, usize)>>;

pub(super) struct Match {
    // UTF-16 offsets for each group, in pairs
    pub(super) captures: Vec<Option<(usize, usize)>>,
}

// ---- parsing ----

struct Parser<'a> {
    pattern: &'a [u32],
    position: usize,
    flags: Flags,
    ignore_case: bool,
    multiline: bool,
    dot_all: bool,
    groups: usize,
    total_groups: usize,
    names: Vec<(String, Vec<usize>)>,
    named_refs: Vec<String>,
    // whether the pattern contains named groups, which turns \k into a named reference
    has_names: bool,
}

fn syntax(message: impl Into<String>) -> String {
    message.into()
}

fn is_syntax_character(character: u32) -> bool {
    matches!(
        char::from_u32(character),
        Some(
            '^' | '$'
                | '\\'
                | '.'
                | '*'
                | '+'
                | '?'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '|'
                | '/'
        )
    )
}

fn digit_ranges() -> Vec<(u32, u32)> {
    vec![(b'0' as u32, b'9' as u32)]
}

fn word_ranges() -> Vec<(u32, u32)> {
    vec![
        (b'0' as u32, b'9' as u32),
        (b'A' as u32, b'Z' as u32),
        (b'_' as u32, b'_' as u32),
        (b'a' as u32, b'z' as u32),
    ]
}

fn space_ranges() -> Vec<(u32, u32)> {
    vec![
        (0x09, 0x0d),
        (0x20, 0x20),
        (0xa0, 0xa0),
        (0x1680, 0x1680),
        (0x2000, 0x200a),
        (0x2028, 0x2029),
        (0x202f, 0x202f),
        (0x205f, 0x205f),
        (0x3000, 0x3000),
        (0xfeff, 0xfeff),
    ]
}

fn normalize_ranges(ranges: &mut Vec<(u32, u32)>) {
    if ranges.len() <= 1 {
        return;
    }
    ranges.sort_unstable();
    let mut write = 0;
    for read in 1..ranges.len() {
        let (s, e) = ranges[read];
        if s <= ranges[write].1.saturating_add(1) {
            ranges[write].1 = ranges[write].1.max(e);
        } else {
            write += 1;
            ranges[write] = (s, e);
        }
    }
    ranges.truncate(write + 1);
}

fn intersect_ranges(a: &[(u32, u32)], b: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let lo = a[i].0.max(b[j].0);
        let hi = a[i].1.min(b[j].1);
        if lo <= hi {
            out.push((lo, hi));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

fn subtract_ranges(a: &[(u32, u32)], b: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut j = 0;
    for &(mut lo, hi) in a {
        while j < b.len() && b[j].1 < lo {
            j += 1;
        }
        let mut k = j;
        while k < b.len() && b[k].0 <= hi {
            if b[k].0 > lo {
                out.push((lo, b[k].0 - 1));
            }
            if b[k].1 >= hi {
                lo = hi.saturating_add(1);
                break;
            }
            lo = b[k].1 + 1;
            k += 1;
        }
        if lo <= hi {
            out.push((lo, hi));
        }
    }
    out
}

fn emoji_keycap_strings() -> Vec<Vec<u32>> {
    let mut out = Vec::with_capacity(12);
    out.push(vec![0x23, 0xfe0f, 0x20e3]);
    out.push(vec![0x2a, 0xfe0f, 0x20e3]);
    for d in 0x30..=0x39u32 {
        out.push(vec![d, 0xfe0f, 0x20e3]);
    }
    out
}

fn case_fold_ranges_unicode(ranges: &mut Vec<(u32, u32)>) {
    normalize_ranges(ranges);
    let mut extra = Vec::new();
    // fold ascii letters in constant time
    for &(lo, hi) in ranges.iter() {
        let a = lo.max(b'A' as u32);
        let b = hi.min(b'Z' as u32);
        if a <= b {
            extra.push((a + 32, b + 32));
        }
        let a = lo.max(b'a' as u32);
        let b = hi.min(b'z' as u32);
        if a <= b {
            extra.push((a - 32, b - 32));
        }
        if lo <= b's' as u32 && b's' as u32 <= hi || lo <= b'S' as u32 && b'S' as u32 <= hi {
            extra.push((0x017f, 0x017f));
        }
        if lo <= b'k' as u32 && b'k' as u32 <= hi || lo <= b'K' as u32 && b'K' as u32 <= hi {
            extra.push((0x212a, 0x212a));
        }
        if hi >= 0x80 {
            let start = lo.max(0x80);
            if hi - start <= 4096 {
                for cp in start..=hi {
                    for variant in case_variants(cp, true) {
                        extra.push((variant, variant));
                    }
                }
            } else {
                // scan known unicode cased blocks when folding a large range
                for &(blk_lo, blk_hi) in &[
                    (0x0080u32, 0x0587u32),
                    (0x10a0, 0x2cff),
                    (0xa640, 0xabff),
                    (0xff21, 0xff5a),
                    (0x10400, 0x1044f),
                    (0x10c80, 0x10cff),
                    (0x118a0, 0x118df),
                    (0x16e40, 0x16e7f),
                    (0x1e900, 0x1e943),
                ] {
                    let s = start.max(blk_lo);
                    let e = hi.min(blk_hi);
                    if s <= e {
                        for cp in s..=e {
                            for variant in case_variants(cp, true) {
                                extra.push((variant, variant));
                            }
                        }
                    }
                }
            }
        }
    }
    ranges.extend(extra);
    normalize_ranges(ranges);
}

#[derive(Clone, Debug, Default)]
struct ClassSet {
    ranges: Vec<(u32, u32)>,
    strings: Vec<Vec<u32>>,
    rgi_emoji: bool,
}

impl ClassSet {
    fn normalize(&mut self) {
        normalize_ranges(&mut self.ranges);
        self.strings.sort();
        self.strings.dedup();
    }

    fn fold_case(&mut self) {
        case_fold_ranges_unicode(&mut self.ranges);
        for string in &mut self.strings {
            for cp in string.iter_mut() {
                *cp = canonicalize(*cp, true);
            }
        }
        self.normalize();
    }

    fn union_with(&mut self, other: ClassSet) {
        self.ranges.extend(other.ranges);
        self.strings.extend(other.strings);
        self.rgi_emoji |= other.rgi_emoji;
        self.normalize();
    }

    fn intersect_with(&mut self, other: ClassSet) {
        self.ranges = intersect_ranges(&self.ranges, &other.ranges);
        self.strings
            .retain(|s| other.strings.binary_search(s).is_ok());
        self.rgi_emoji = self.rgi_emoji && other.rgi_emoji;
        self.normalize();
    }

    fn subtract(&mut self, other: ClassSet) {
        self.ranges = subtract_ranges(&self.ranges, &other.ranges);
        self.strings
            .retain(|s| other.strings.binary_search(s).is_err());
        if other.rgi_emoji {
            self.rgi_emoji = false;
        }
        self.normalize();
    }

    fn may_contain_strings(&self) -> bool {
        !self.strings.is_empty() || self.rgi_emoji
    }

    fn into_node(mut self, ignore_case: bool) -> Node {
        self.normalize();
        let has_empty = self.strings.iter().any(|s| s.is_empty());
        let mut non_empty: Vec<Vec<u32>> =
            self.strings.into_iter().filter(|s| !s.is_empty()).collect();
        if non_empty.is_empty() && !has_empty && !self.rgi_emoji {
            return Node::Class(Class {
                ranges: self.ranges,
                properties: Vec::new(),
                negated: false,
                ignore_case: false,
            });
        }
        // longest strings match first per unicode sets semantics
        non_empty.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        let mut alts = Vec::new();
        if self.rgi_emoji {
            alts.push(Node::RgiEmoji);
        }
        for string in non_empty {
            let nodes = string
                .into_iter()
                .map(|cp| Node::Char(cp, ignore_case))
                .collect();
            alts.push(Node::Concat(nodes));
        }
        if !self.ranges.is_empty() {
            alts.push(Node::Class(Class {
                ranges: self.ranges,
                properties: Vec::new(),
                negated: false,
                ignore_case: false,
            }));
        }
        if has_empty {
            alts.push(Node::Empty);
        }
        match alts.len() {
            0 => Node::Class(Class::default()),
            1 => alts.pop().expect("one alternative"),
            _ => Node::Alternate(alts),
        }
    }
}

fn is_v_syntax_char(c: char) -> bool {
    matches!(
        c,
        '(' | ')' | '[' | ']' | '{' | '}' | '/' | '-' | '\\' | '|'
    )
}

fn is_v_double_punctuator(c: char) -> bool {
    matches!(
        c,
        '&' | '!'
            | '#'
            | '$'
            | '%'
            | '*'
            | '+'
            | ','
            | '.'
            | ':'
            | ';'
            | '<'
            | '='
            | '>'
            | '?'
            | '@'
            | '^'
            | '`'
            | '~'
    )
}

fn is_property_of_strings(name: &str) -> bool {
    matches!(
        name,
        "Basic_Emoji"
            | "Emoji_Keycap_Sequence"
            | "RGI_Emoji_Modifier_Sequence"
            | "RGI_Emoji_Flag_Sequence"
            | "RGI_Emoji_Tag_Sequence"
            | "RGI_Emoji_ZWJ_Sequence"
            | "RGI_Emoji"
    )
}

fn complement(ranges: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut sorted = ranges.to_vec();
    sorted.sort_unstable();
    let mut result = Vec::new();
    let mut next = 0u32;
    for (start, end) in sorted {
        if start > next {
            result.push((next, start - 1));
        }
        next = next.max(end.saturating_add(1));
    }
    if next <= 0x10ffff {
        result.push((next, 0x10ffff));
    }
    result
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u32> {
        self.pattern.get(self.position).copied()
    }

    fn peek_char(&self) -> Option<char> {
        self.peek().and_then(char::from_u32)
    }

    fn eat(&mut self, character: char) -> bool {
        if self.peek_char() == Some(character) {
            self.position += 1;
            true
        } else {
            false
        }
    }

    fn looking_at(&self, text: &str) -> bool {
        text.chars().enumerate().all(|(offset, character)| {
            self.pattern.get(self.position + offset).copied() == Some(character as u32)
        })
    }

    fn disjunction(&mut self) -> Result<(Node, Vec<String>), String> {
        let (first, mut names) = self.alternative()?;
        let mut alternatives = vec![first];
        while self.eat('|') {
            let (alt, alt_names) = self.alternative()?;
            for name in alt_names {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            alternatives.push(alt);
        }
        let node = if alternatives.len() == 1 {
            alternatives.pop().expect("one alternative")
        } else {
            Node::Alternate(alternatives)
        };
        Ok((node, names))
    }

    fn alternative(&mut self) -> Result<(Node, Vec<String>), String> {
        let mut terms = Vec::new();
        let mut names: Vec<String> = Vec::new();
        while let Some(unit) = self.peek() {
            if unit == '|' as u32 || unit == ')' as u32 {
                break;
            }
            let (term, term_names) = self.term()?;
            for name in term_names {
                if names.contains(&name) {
                    return Err(syntax("Duplicate capture group name"));
                }
                names.push(name);
            }
            terms.push(term);
        }
        let node = match terms.len() {
            0 => Node::Empty,
            1 => terms.pop().expect("one term"),
            _ => Node::Concat(terms),
        };
        Ok((node, names))
    }

    fn term(&mut self) -> Result<(Node, Vec<String>), String> {
        let (atom, names) = match self.peek_char() {
            Some('^') => {
                self.position += 1;
                return Ok((Node::Start(self.multiline), Vec::new()));
            }
            Some('$') => {
                self.position += 1;
                return Ok((Node::End(self.multiline), Vec::new()));
            }
            Some('\\')
                if matches!(
                    self.pattern
                        .get(self.position + 1)
                        .copied()
                        .and_then(char::from_u32),
                    Some('b' | 'B')
                ) =>
            {
                let negated = self.pattern[self.position + 1] == 'B' as u32;
                self.position += 2;
                return Ok((Node::Boundary(!negated, self.ignore_case), Vec::new()));
            }
            Some('(')
                if self.looking_at("(?=")
                    || self.looking_at("(?!")
                    || self.looking_at("(?<=")
                    || self.looking_at("(?<!") =>
            {
                let behind = self.looking_at("(?<");
                self.position += if behind { 3 } else { 2 };
                let negate = self.eat('!');
                if !negate && !self.eat('=') {
                    return Err(syntax("Invalid group"));
                }
                let (node, names) = self.disjunction()?;
                if !self.eat(')') {
                    return Err(syntax("Unterminated group"));
                }
                let look = Node::Look {
                    node: Box::new(node),
                    behind,
                    negate,
                };
                // lookaheads may be quantified outside unicode mode, lookbehinds never
                if behind || self.flags.full_unicode() {
                    return Ok((look, names));
                }
                (look, names)
            }
            _ => self.atom()?,
        };
        Ok((self.quantifier(atom)?, names))
    }

    fn quantifier(&mut self, atom: Node) -> Result<Node, String> {
        let (min, max) = match self.peek_char() {
            Some('*') => {
                self.position += 1;
                (0, None)
            }
            Some('+') => {
                self.position += 1;
                (1, None)
            }
            Some('?') => {
                self.position += 1;
                (0, Some(1))
            }
            Some('{') => match self.braced_quantifier()? {
                Some(bounds) => bounds,
                None => return Ok(atom),
            },
            _ => return Ok(atom),
        };
        if let Some(max) = max
            && max < min
        {
            return Err(syntax("numbers out of order in {} quantifier"));
        }
        if matches!(atom, Node::Start(_) | Node::End(_) | Node::Boundary(_, _)) {
            return Err(syntax("Nothing to repeat"));
        }
        let greedy = !self.eat('?');
        Ok(Node::Repeat {
            node: Box::new(atom),
            min,
            max,
            greedy,
        })
    }

    // {n}, {n,} or {n,m}; outside unicode mode a brace that is not a quantifier is a literal
    fn braced_quantifier(&mut self) -> Result<Option<(u32, Option<u32>)>, String> {
        let saved = self.position;
        self.position += 1;
        let read_number = |parser: &mut Self| -> Option<u32> {
            let start = parser.position;
            let mut value: u64 = 0;
            while let Some(digit) = parser
                .peek_char()
                .and_then(|character| character.to_digit(10))
            {
                value = (value * 10 + u64::from(digit)).min(u64::from(u32::MAX));
                parser.position += 1;
            }
            (parser.position > start).then_some(value as u32)
        };
        let Some(min) = read_number(self) else {
            self.position = saved;
            return if self.flags.full_unicode() {
                Err(syntax("Incomplete quantifier"))
            } else {
                Ok(None)
            };
        };
        let max = if self.eat(',') {
            read_number(self)
        } else {
            Some(min)
        };
        if !self.eat('}') {
            self.position = saved;
            return if self.flags.full_unicode() {
                Err(syntax("Incomplete quantifier"))
            } else {
                Ok(None)
            };
        }
        Ok(Some((min, max)))
    }

    fn atom(&mut self) -> Result<(Node, Vec<String>), String> {
        let character = self
            .peek()
            .ok_or_else(|| syntax("Unexpected end of pattern"))?;
        match char::from_u32(character) {
            Some('.') => {
                self.position += 1;
                Ok((Node::Any(self.dot_all), Vec::new()))
            }
            Some('(') => {
                self.position += 1;
                if self.eat('?') {
                    if self.eat(':') {
                        let (node, names) = self.disjunction()?;
                        if !self.eat(')') {
                            return Err(syntax("Unterminated group"));
                        }
                        return Ok((Node::Group(Box::new(node), None), names));
                    }
                    if self.eat('<') {
                        let name = self.group_name()?;
                        self.groups += 1;
                        let index = self.groups;
                        if let Some((_, indices)) = self
                            .names
                            .iter_mut()
                            .find(|(existing, _)| existing == &name)
                        {
                            indices.push(index);
                        } else {
                            self.names.push((name.clone(), vec![index]));
                        }
                        let (node, mut inner_names) = self.disjunction()?;
                        if !self.eat(')') {
                            return Err(syntax("Unterminated group"));
                        }
                        if inner_names.contains(&name) {
                            return Err(syntax("Duplicate capture group name"));
                        }
                        inner_names.push(name);
                        return Ok((Node::Group(Box::new(node), Some(index)), inner_names));
                    }
                    return self.parse_modifier_group();
                }
                self.groups += 1;
                let index = self.groups;
                let (node, names) = self.disjunction()?;
                if !self.eat(')') {
                    return Err(syntax("Unterminated group"));
                }
                Ok((Node::Group(Box::new(node), Some(index)), names))
            }
            Some(')') => Err(syntax("Unmatched ')'")),
            Some('[') => {
                self.position += 1;
                if self.flags.unicode_sets {
                    let set = self.class_v()?;
                    Ok((set.into_node(self.ignore_case), Vec::new()))
                } else {
                    Ok((Node::Class(self.class()?), Vec::new()))
                }
            }
            Some('*' | '+' | '?') => Err(syntax("Nothing to repeat")),
            Some('{') if self.flags.full_unicode() => Err(syntax("Lone quantifier brackets")),
            Some('{') => {
                // a brace that would be a valid quantifier has nothing to repeat
                let saved = self.position;
                if self.braced_quantifier()?.is_some() {
                    return Err(syntax("Nothing to repeat"));
                }
                self.position = saved + 1;
                Ok((Node::Char('{' as u32, self.ignore_case), Vec::new()))
            }
            Some('}' | ']') if self.flags.full_unicode() => Err(syntax("Lone quantifier brackets")),
            Some('\\') => {
                self.position += 1;
                Ok((self.atom_escape()?, Vec::new()))
            }
            _ => {
                self.position += 1;
                Ok((Node::Char(character, self.ignore_case), Vec::new()))
            }
        }
    }

    fn parse_modifier_group(&mut self) -> Result<(Node, Vec<String>), String> {
        let mut add = 0u8;
        let mut rem = 0u8;
        let bit = |ch: char| match ch {
            'i' => Some(1u8),
            'm' => Some(2u8),
            's' => Some(4u8),
            _ => None,
        };
        while let Some(ch) = self.peek_char() {
            if let Some(b) = bit(ch) {
                if (add & b) != 0 {
                    return Err(syntax("Repeated modifier flag"));
                }
                add |= b;
                self.position += 1;
            } else {
                break;
            }
        }
        if self.eat('-') {
            while let Some(ch) = self.peek_char() {
                if let Some(b) = bit(ch) {
                    if (rem & b) != 0 || (add & b) != 0 {
                        return Err(syntax("Repeated modifier flag"));
                    }
                    rem |= b;
                    self.position += 1;
                } else {
                    break;
                }
            }
        }
        if (add == 0 && rem == 0) || !self.eat(':') {
            return Err(syntax("Invalid group"));
        }
        let saved = (self.ignore_case, self.multiline, self.dot_all);
        if (add & 1) != 0 {
            self.ignore_case = true;
        }
        if (add & 2) != 0 {
            self.multiline = true;
        }
        if (add & 4) != 0 {
            self.dot_all = true;
        }
        if (rem & 1) != 0 {
            self.ignore_case = false;
        }
        if (rem & 2) != 0 {
            self.multiline = false;
        }
        if (rem & 4) != 0 {
            self.dot_all = false;
        }
        let parsed = self.disjunction();
        (self.ignore_case, self.multiline, self.dot_all) = saved;
        let (node, names) = parsed?;
        if !self.eat(')') {
            return Err(syntax("Unterminated group"));
        }
        Ok((Node::Group(Box::new(node), None), names))
    }

    fn group_name(&mut self) -> Result<String, String> {
        let mut name = String::new();
        loop {
            let Some(unit) = self.peek() else {
                return Err(syntax("Invalid capture group name"));
            };
            if unit == '>' as u32 {
                self.position += 1;
                break;
            }
            let ch = if unit == '\\' as u32 {
                self.position += 1;
                if !self.eat('u') {
                    return Err(syntax("Invalid capture group name"));
                }
                let cp = if self.eat('{') {
                    let mut value = 0u32;
                    let mut digits = 0;
                    while let Some(d) = self.peek_char().and_then(|c| c.to_digit(16)) {
                        value = value.saturating_mul(16).saturating_add(d);
                        self.position += 1;
                        digits += 1;
                    }
                    if digits == 0 || !self.eat('}') || value > 0x10ffff {
                        return Err(syntax("Invalid capture group name"));
                    }
                    value
                } else {
                    let Some(high) = self.hex_digits(4) else {
                        return Err(syntax("Invalid capture group name"));
                    };
                    if (0xd800..0xdc00).contains(&high) && self.looking_at("\\u") {
                        let saved = self.position;
                        self.position += 2;
                        match self.hex_digits(4) {
                            Some(low) if (0xdc00..0xe000).contains(&low) => {
                                0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00)
                            }
                            _ => {
                                self.position = saved;
                                return Err(syntax("Invalid capture group name"));
                            }
                        }
                    } else {
                        high
                    }
                };
                char::from_u32(cp).ok_or_else(|| syntax("Invalid capture group name"))?
            } else {
                self.position += 1;
                if (0xd800..0xdc00).contains(&unit)
                    && let Some(low) = self.peek()
                    && (0xdc00..0xe000).contains(&low)
                {
                    self.position += 1;
                    let cp = 0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00);
                    char::from_u32(cp).ok_or_else(|| syntax("Invalid capture group name"))?
                } else {
                    char::from_u32(unit).ok_or_else(|| syntax("Invalid capture group name"))?
                }
            };
            let ok = if name.is_empty() {
                ch == '$' || ch == '_' || super::lexer::is_identifier_start(ch)
            } else {
                ch == '$'
                    || ch == '_'
                    || ch == '\u{200c}'
                    || ch == '\u{200d}'
                    || super::lexer::is_identifier_part(ch)
            };
            if !ok {
                return Err(syntax("Invalid capture group name"));
            }
            name.push(ch);
        }
        if name.is_empty() {
            return Err(syntax("Invalid capture group name"));
        }
        Ok(name)
    }

    fn atom_escape(&mut self) -> Result<Node, String> {
        let unit = self.peek().ok_or_else(|| syntax("\\ at end of pattern"))?;
        let Some(character) = char::from_u32(unit) else {
            return Ok(Node::Char(self.character_escape(false)?, self.ignore_case));
        };
        match character {
            '1'..='9' => {
                let start = self.position;
                let mut value: usize = 0;
                while let Some(digit) = self
                    .peek_char()
                    .and_then(|character| character.to_digit(10))
                {
                    value = value.saturating_mul(10).saturating_add(digit as usize);
                    self.position += 1;
                }
                // a number beyond the group count is an octal or identity escape outside unicode mode
                if value <= self.total_groups || self.flags.full_unicode() {
                    if value > self.total_groups {
                        return Err(syntax("Invalid escape"));
                    }
                    return Ok(Node::Backref(value, self.ignore_case));
                }
                self.position = start;
                self.legacy_octal_or_identity()
            }
            'k' if self.has_names || self.flags.full_unicode() => {
                self.position += 1;
                if !self.eat('<') {
                    return Err(syntax("Invalid named reference"));
                }
                let name = self.group_name()?;
                self.named_refs.push(name.clone());
                Ok(Node::NamedBackref(name, self.ignore_case))
            }
            'd' | 'D' | 'w' | 'W' | 's' | 'S' => {
                let class = self.class_escape()?.expect("a class escape");
                Ok(Node::Class(class))
            }
            'p' | 'P' if self.flags.full_unicode() => {
                let negated = character == 'P';
                self.position += 1;
                if self.flags.unicode_sets {
                    let set = self.v_property_escape(negated)?;
                    return Ok(set.into_node(self.ignore_case));
                }
                let property = self.property()?;
                Ok(Node::Class(Class {
                    ranges: Vec::new(),
                    properties: vec![(property, negated)],
                    negated: false,
                    ignore_case: self.ignore_case,
                }))
            }
            _ => Ok(Node::Char(self.character_escape(false)?, self.ignore_case)),
        }
    }

    // the number of capture groups and presence of named groups in the whole pattern
    fn scan_groups(pattern: &[u32], unicode_sets: bool) -> (usize, bool) {
        let mut count = 0;
        let mut has_names = false;
        let mut index = 0;
        let mut class_depth = 0usize;
        while index < pattern.len() {
            match char::from_u32(pattern[index]) {
                Some('\\') => index += 1,
                Some('[') => {
                    if unicode_sets || class_depth == 0 {
                        class_depth += 1;
                    }
                }
                Some(']') if class_depth > 0 => class_depth -= 1,
                Some('(') if class_depth == 0 => {
                    let next = pattern.get(index + 1).copied().and_then(char::from_u32);
                    let after = pattern.get(index + 2).copied().and_then(char::from_u32);
                    if next != Some('?') {
                        count += 1;
                    } else if after == Some('<')
                        && !matches!(
                            pattern.get(index + 3).copied().and_then(char::from_u32),
                            Some('=' | '!')
                        )
                    {
                        count += 1;
                        has_names = true;
                    }
                }
                _ => {}
            }
            index += 1;
        }
        (count, has_names)
    }

    fn legacy_octal_or_identity(&mut self) -> Result<Node, String> {
        let first = self
            .peek_char()
            .and_then(|character| character.to_digit(10))
            .unwrap_or(0);
        if first >= 8 {
            self.position += 1;
            return Ok(Node::Char('0' as u32 + first, self.ignore_case));
        }
        let mut value = 0u32;
        let mut digits = 0;
        while digits < 3 {
            match self.peek_char().and_then(|character| character.to_digit(8)) {
                Some(digit) if value * 8 + digit <= 0o377 => {
                    value = value * 8 + digit;
                    self.position += 1;
                    digits += 1;
                }
                _ => break,
            }
        }
        Ok(Node::Char(value, self.ignore_case))
    }

    fn hex_digits(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for offset in 0..count {
            let digit = self
                .pattern
                .get(self.position + offset)
                .copied()
                .and_then(char::from_u32)?
                .to_digit(16)?;
            value = value * 16 + digit;
        }
        self.position += count;
        Some(value)
    }

    // an escape that stands for one character; in_class allows \b as backspace and \- as dash
    fn character_escape(&mut self, in_class: bool) -> Result<u32, String> {
        let unit = self.peek().ok_or_else(|| syntax("\\ at end of pattern"))?;
        self.position += 1;
        let Some(character) = char::from_u32(unit) else {
            if self.flags.full_unicode() {
                return Err(syntax("Invalid escape"));
            }
            return Ok(unit);
        };
        Ok(match character {
            't' => 0x09,
            'n' => 0x0a,
            'v' => 0x0b,
            'f' => 0x0c,
            'r' => 0x0d,
            'b' if in_class => 0x08,
            '-' if in_class => '-' as u32,
            '0' if !self.peek_char().is_some_and(|next| next.is_ascii_digit()) => 0,
            '0'..='7' if !self.flags.full_unicode() => {
                self.position -= 1;
                match self.legacy_octal_or_identity()? {
                    Node::Char(value, _) => value,
                    _ => unreachable!("octal escapes are characters"),
                }
            }
            'c' => match self.peek_char() {
                Some(letter) if letter.is_ascii_alphabetic() => {
                    self.position += 1;
                    letter as u32 % 32
                }
                Some(letter)
                    if in_class
                        && !self.flags.full_unicode()
                        && (letter.is_ascii_digit() || letter == '_') =>
                {
                    self.position += 1;
                    letter as u32 % 32
                }
                _ if self.flags.full_unicode() => return Err(syntax("Invalid unicode escape")),
                _ => {
                    // \c without a letter is a literal backslash followed by c
                    self.position -= 1;
                    '\\' as u32
                }
            },
            'x' => match self.hex_digits(2) {
                Some(value) => value,
                None if self.flags.full_unicode() => return Err(syntax("Invalid escape")),
                None => 'x' as u32,
            },
            'u' => {
                if self.eat('{') {
                    if !self.flags.full_unicode() {
                        self.position -= 1;
                        return Ok('u' as u32);
                    }
                    let mut value = 0u32;
                    let mut digits = 0;
                    while let Some(digit) = self
                        .peek_char()
                        .and_then(|character| character.to_digit(16))
                    {
                        value = value.saturating_mul(16).saturating_add(digit);
                        self.position += 1;
                        digits += 1;
                    }
                    if digits == 0 || !self.eat('}') || value > 0x10ffff {
                        return Err(syntax("Invalid Unicode escape"));
                    }
                    value
                } else {
                    match self.hex_digits(4) {
                        Some(high) => {
                            // a surrogate pair written as two escapes is one code point in unicode mode
                            if self.flags.full_unicode()
                                && (0xd800..0xdc00).contains(&high)
                                && self.looking_at("\\u")
                            {
                                let saved = self.position;
                                self.position += 2;
                                match self.hex_digits(4) {
                                    Some(low) if (0xdc00..0xe000).contains(&low) => {
                                        0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00)
                                    }
                                    _ => {
                                        self.position = saved;
                                        high
                                    }
                                }
                            } else {
                                high
                            }
                        }
                        None if self.flags.full_unicode() => {
                            return Err(syntax("Invalid Unicode escape"));
                        }
                        None => 'u' as u32,
                    }
                }
            }
            other if self.flags.full_unicode() => {
                if is_syntax_character(other as u32)
                    || (in_class && other == '-')
                    || (in_class && self.flags.unicode_sets && is_v_double_punctuator(other))
                {
                    other as u32
                } else {
                    return Err(syntax("Invalid escape"));
                }
            }
            other => other as u32,
        })
    }

    fn read_property_name(&mut self) -> Result<String, String> {
        if !self.eat('{') {
            return Err(syntax("Invalid property name"));
        }
        let mut name = String::new();
        while let Some(character) = self.peek_char() {
            self.position += 1;
            if character == '}' {
                return Ok(name);
            }
            name.push(character);
        }
        Err(syntax("Invalid property name"))
    }

    fn property(&mut self) -> Result<Property, String> {
        Self::named_property(&self.read_property_name()?)
    }

    fn named_property(name: &str) -> Result<Property, String> {
        super::pattern_unicode::property(name)
            .ok_or_else(|| syntax(format!("Invalid property name {name}")))
    }

    fn v_property_escape(&mut self, negated: bool) -> Result<ClassSet, String> {
        let name = self.read_property_name()?;
        if is_property_of_strings(&name) {
            if negated {
                return Err(syntax("Cannot negate property of strings"));
            }
            let mut set = match name.as_str() {
                "Emoji_Keycap_Sequence" => ClassSet {
                    ranges: Vec::new(),
                    strings: emoji_keycap_strings(),
                    rgi_emoji: false,
                },
                "RGI_Emoji" => ClassSet {
                    ranges: Vec::new(),
                    strings: Vec::new(),
                    rgi_emoji: true,
                },
                _ => ClassSet {
                    ranges: Vec::new(),
                    strings: Vec::new(),
                    rgi_emoji: true,
                },
            };
            if self.ignore_case {
                set.fold_case();
            }
            return Ok(set);
        }
        let mut ranges = Self::named_property(&name)?.to_vec();
        if self.ignore_case {
            case_fold_ranges_unicode(&mut ranges);
        }
        if negated {
            ranges = complement(&ranges);
        }
        Ok(ClassSet {
            ranges,
            strings: Vec::new(),
            rgi_emoji: false,
        })
    }

    // \d \w \s and \p escapes as classes; None when the escape is not a class
    fn class_escape(&mut self) -> Result<Option<Class>, String> {
        let Some(character) = self.peek_char() else {
            return Ok(None);
        };
        let (ranges, negated) = match character {
            'd' => (digit_ranges(), false),
            'D' => (digit_ranges(), true),
            'w' => (word_ranges(), false),
            'W' => (word_ranges(), true),
            's' => (space_ranges(), false),
            'S' => (space_ranges(), true),
            'p' | 'P' if self.flags.full_unicode() => {
                self.position += 1;
                let property = self.property()?;
                return Ok(Some(Class {
                    ranges: Vec::new(),
                    properties: vec![(property, character == 'P')],
                    negated: false,
                    ignore_case: self.ignore_case,
                }));
            }
            _ => return Ok(None),
        };
        self.position += 1;
        let ranges = if negated {
            let mut base = ranges;
            if character == 'W' && self.ignore_case && self.flags.full_unicode() {
                base.push((0x017f, 0x017f));
                base.push((0x212a, 0x212a));
            }
            complement(&base)
        } else {
            ranges
        };
        Ok(Some(Class {
            ranges,
            properties: Vec::new(),
            negated: false,
            ignore_case: self.ignore_case,
        }))
    }

    fn class_v(&mut self) -> Result<ClassSet, String> {
        let negated = self.eat('^');
        if self.eat(']') {
            let ranges = if negated { vec![(0, 0x10ffff)] } else { vec![] };
            return Ok(ClassSet {
                ranges,
                strings: Vec::new(),
                rgi_emoji: false,
            });
        }
        let mut acc = self.v_class_operand()?;
        let op = if self.looking_at("&&") {
            Some('&')
        } else if self.looking_at("--") {
            Some('-')
        } else {
            None
        };
        if let Some(op_ch) = op {
            let tok = if op_ch == '&' { "&&" } else { "--" };
            while self.looking_at(tok) {
                self.position += 2;
                let rhs = self.v_class_operand()?;
                if op_ch == '&' {
                    acc.intersect_with(rhs);
                } else {
                    acc.subtract(rhs);
                }
            }
            if !self.eat(']') {
                return Err(syntax("Invalid character class"));
            }
        } else {
            while !self.eat(']') {
                if self.peek().is_none() {
                    return Err(syntax("Unterminated character class"));
                }
                if self.looking_at("&&") || self.looking_at("--") {
                    return Err(syntax("Invalid character class"));
                }
                let next = self.v_class_operand()?;
                acc.union_with(next);
            }
        }
        if negated {
            if acc.may_contain_strings() {
                return Err(syntax("Cannot negate a character class containing strings"));
            }
            acc.ranges = complement(&acc.ranges);
        }
        Ok(acc)
    }

    fn v_class_operand(&mut self) -> Result<ClassSet, String> {
        match self.peek_char() {
            Some('[') => {
                self.position += 1;
                self.class_v()
            }
            Some('\\') => {
                if self.looking_at("\\q{") {
                    self.position += 3;
                    return self.v_string_disjunction();
                }
                let next = self
                    .pattern
                    .get(self.position + 1)
                    .copied()
                    .and_then(char::from_u32);
                match next {
                    Some('d' | 'D' | 'w' | 'W' | 's' | 'S') => {
                        self.position += 2;
                        let ch = next.expect("checked");
                        let (mut ranges, neg) = match ch {
                            'd' => (digit_ranges(), false),
                            'D' => (digit_ranges(), true),
                            'w' => (word_ranges(), false),
                            'W' => (word_ranges(), true),
                            's' => (space_ranges(), false),
                            'S' => (space_ranges(), true),
                            _ => unreachable!(),
                        };
                        if self.ignore_case && matches!(ch, 'w' | 'W') {
                            case_fold_ranges_unicode(&mut ranges);
                        }
                        if neg {
                            ranges = complement(&ranges);
                        }
                        if self.peek_char() == Some('-') && !self.looking_at("--") {
                            return Err(syntax("Invalid character class"));
                        }
                        Ok(ClassSet {
                            ranges,
                            strings: Vec::new(),
                            rgi_emoji: false,
                        })
                    }
                    Some('p' | 'P') => {
                        let neg = next == Some('P');
                        self.position += 2;
                        let set = self.v_property_escape(neg)?;
                        if self.peek_char() == Some('-') && !self.looking_at("--") {
                            return Err(syntax("Invalid character class"));
                        }
                        Ok(set)
                    }
                    _ => self.v_char_or_range(),
                }
            }
            _ => self.v_char_or_range(),
        }
    }

    fn v_char_or_range(&mut self) -> Result<ClassSet, String> {
        let start = self.v_class_char()?;
        let mut set = if self.peek_char() == Some('-') && !self.looking_at("--") {
            self.position += 1;
            let end = self.v_class_char()?;
            if end < start {
                return Err(syntax("Range out of order in character class"));
            }
            ClassSet {
                ranges: vec![(start, end)],
                strings: Vec::new(),
                rgi_emoji: false,
            }
        } else {
            ClassSet {
                ranges: vec![(start, start)],
                strings: Vec::new(),
                rgi_emoji: false,
            }
        };
        if self.ignore_case {
            set.fold_case();
        }
        Ok(set)
    }

    fn v_class_char(&mut self) -> Result<u32, String> {
        let Some(unit) = self.peek() else {
            return Err(syntax("Unterminated character class"));
        };
        if unit == '\\' as u32 {
            self.position += 1;
            return self.character_escape(true);
        }
        if let Some(ch) = char::from_u32(unit) {
            if is_v_syntax_char(ch) {
                return Err(syntax("Invalid character in unicodeSets class"));
            }
            if is_v_double_punctuator(ch)
                && self.pattern.get(self.position + 1).copied() == Some(unit)
            {
                return Err(syntax("Invalid double punctuator in unicodeSets class"));
            }
        }
        self.position += 1;
        Ok(unit)
    }

    fn v_string_disjunction(&mut self) -> Result<ClassSet, String> {
        let mut set = ClassSet::default();
        loop {
            let mut chars = Vec::new();
            while let Some(unit) = self.peek() {
                if unit == '|' as u32 || unit == '}' as u32 {
                    break;
                }
                chars.push(self.v_class_char()?);
            }
            if chars.len() == 1 {
                set.ranges.push((chars[0], chars[0]));
            } else {
                set.strings.push(chars);
            }
            if self.eat('|') {
                continue;
            }
            if self.eat('}') {
                break;
            }
            return Err(syntax("Unterminated \\q{} string literal"));
        }
        if self.ignore_case {
            set.fold_case();
        }
        set.normalize();
        Ok(set)
    }

    fn class(&mut self) -> Result<Class, String> {
        let mut class = Class {
            negated: self.eat('^'),
            ignore_case: self.ignore_case,
            ..Class::default()
        };
        loop {
            let Some(unit) = self.peek() else {
                return Err(syntax("Unterminated character class"));
            };
            if unit == ']' as u32 {
                self.position += 1;
                return Ok(class);
            }
            let start = match self.class_atom()? {
                ClassAtom::Set(set) => {
                    class.ranges.extend(set.ranges);
                    class.properties.extend(set.properties);
                    if self.peek_char() == Some('-')
                        && self.pattern.get(self.position + 1) != Some(&(']' as u32))
                        && self.flags.full_unicode()
                    {
                        return Err(syntax("Invalid character class"));
                    }
                    continue;
                }
                ClassAtom::Char(value) => value,
            };
            if self.peek_char() == Some('-')
                && self
                    .pattern
                    .get(self.position + 1)
                    .is_some_and(|next| *next != ']' as u32)
            {
                self.position += 1;
                match self.class_atom()? {
                    ClassAtom::Char(end) => {
                        if end < start {
                            return Err(syntax("Range out of order in character class"));
                        }
                        class.ranges.push((start, end));
                    }
                    ClassAtom::Set(set) => {
                        if self.flags.full_unicode() {
                            return Err(syntax("Invalid character class"));
                        }
                        class.ranges.push((start, start));
                        class.ranges.push(('-' as u32, '-' as u32));
                        class.ranges.extend(set.ranges);
                        class.properties.extend(set.properties);
                    }
                }
            } else {
                class.ranges.push((start, start));
            }
        }
    }

    fn class_atom(&mut self) -> Result<ClassAtom, String> {
        let character = self
            .peek()
            .ok_or_else(|| syntax("Unterminated character class"))?;
        self.position += 1;
        if character != '\\' as u32 {
            // a surrogate pair is one class member in unicode mode
            return Ok(ClassAtom::Char(character));
        }
        if let Some(set) = self.class_escape()? {
            return Ok(ClassAtom::Set(set));
        }
        Ok(ClassAtom::Char(self.character_escape(true)?))
    }
}

enum ClassAtom {
    Char(u32),
    Set(Class),
}

// ---- compiling ----

struct Compiler<'a> {
    program: Vec<Inst>,
    classes: Vec<Class>,
    marks: usize,
    names: &'a [(String, Vec<usize>)],
    full_unicode: bool,
}

fn group_range(node: &Node) -> Option<(usize, usize)> {
    fn walk(node: &Node, range: &mut Option<(usize, usize)>) {
        match node {
            Node::Group(inner, index) => {
                if let Some(index) = index {
                    *range = Some(match range {
                        Some((low, high)) => ((*low).min(*index), (*high).max(*index)),
                        None => (*index, *index),
                    });
                }
                walk(inner, range);
            }
            Node::Look { node, .. } => walk(node, range),
            Node::Concat(nodes) | Node::Alternate(nodes) => {
                nodes.iter().for_each(|node| walk(node, range))
            }
            Node::Repeat { node, .. } => walk(node, range),
            _ => {}
        }
    }
    let mut range = None;
    walk(node, &mut range);
    range
}

fn can_be_empty(node: &Node) -> bool {
    match node {
        Node::Char(_, _) | Node::Any(_) | Node::Class(_) | Node::RgiEmoji => false,
        Node::Group(inner, _) => can_be_empty(inner),
        Node::Concat(nodes) => nodes.iter().all(can_be_empty),
        Node::Alternate(nodes) => nodes.iter().any(can_be_empty),
        Node::Repeat { node, min, .. } => *min == 0 || can_be_empty(node),
        Node::Backref(_, _) | Node::NamedBackref(_, _) => true,
        _ => true,
    }
}

impl Compiler<'_> {
    fn emit(&mut self, inst: Inst) -> usize {
        self.program.push(inst);
        self.program.len() - 1
    }

    fn check(&self) -> Result<(), String> {
        if self.program.len() > MAX_PROGRAM {
            return Err(syntax("Regular expression too large"));
        }
        Ok(())
    }

    fn compile(&mut self, node: &Node, backward: bool) -> Result<(), String> {
        self.check()?;
        match node {
            Node::Empty => {}
            Node::Char(value, ic) => {
                self.emit(Inst::Char(*value, *ic));
            }
            Node::Any(dot_all) => {
                self.emit(Inst::Any(*dot_all));
            }
            Node::Class(class) => {
                self.classes.push(class.clone());
                let index = self.classes.len() - 1;
                self.emit(Inst::Class(index));
            }
            Node::RgiEmoji => {
                self.emit(Inst::RgiEmoji);
            }
            Node::Start(multiline) => {
                self.emit(Inst::Start(*multiline));
            }
            Node::End(multiline) => {
                self.emit(Inst::End(*multiline));
            }
            Node::Boundary(word, ic) => {
                self.emit(Inst::Boundary(*word, *ic));
            }
            Node::Group(inner, index) => match index {
                Some(index) if backward => {
                    self.emit(Inst::Save(index * 2 + 1));
                    self.compile(inner, true)?;
                    self.emit(Inst::Save(index * 2));
                }
                Some(index) => {
                    self.emit(Inst::Save(index * 2));
                    self.compile(inner, false)?;
                    self.emit(Inst::Save(index * 2 + 1));
                }
                None => self.compile(inner, backward)?,
            },
            Node::Look {
                node,
                behind,
                negate,
            } => {
                let look = self.emit(Inst::Look {
                    end: 0,
                    behind: *behind,
                    negate: *negate,
                });
                self.compile(node, *behind)?;
                self.emit(Inst::Match);
                let end = self.program.len();
                self.program[look] = Inst::Look {
                    end,
                    behind: *behind,
                    negate: *negate,
                };
            }
            Node::Backref(index, ic) => {
                self.emit(Inst::Backref(*index, *ic));
            }
            Node::NamedBackref(name, ic) => {
                let name_idx = self
                    .names
                    .iter()
                    .position(|(candidate, _)| candidate == name)
                    .ok_or_else(|| syntax("Invalid named capture referenced"))?;
                self.emit(Inst::NamedBackref(name_idx, *ic));
            }
            Node::Concat(nodes) => {
                if backward {
                    for node in nodes.iter().rev() {
                        self.compile(node, true)?;
                    }
                } else {
                    for node in nodes {
                        self.compile(node, false)?;
                    }
                }
            }
            Node::Alternate(nodes) => {
                let mut exits = Vec::new();
                for (position, node) in nodes.iter().enumerate() {
                    if position + 1 < nodes.len() {
                        let split = self.emit(Inst::Split(0, 0));
                        self.compile(node, backward)?;
                        exits.push(self.emit(Inst::Jump(0)));
                        let next = self.program.len();
                        self.program[split] = Inst::Split(split + 1, next);
                    } else {
                        self.compile(node, backward)?;
                    }
                }
                let end = self.program.len();
                for exit in exits {
                    self.program[exit] = Inst::Jump(end);
                }
            }
            Node::Repeat {
                node,
                min,
                max,
                greedy,
            } => self.compile_repeat(node, *min, *max, *greedy, backward)?,
        }
        Ok(())
    }

    fn compile_iteration(
        &mut self,
        node: &Node,
        captures: Option<(usize, usize)>,
        backward: bool,
    ) -> Result<(), String> {
        if let Some((low, high)) = captures {
            self.emit(Inst::Clear(low * 2, high * 2 + 1));
        }
        self.compile(node, backward)
    }

    fn compile_repeat(
        &mut self,
        node: &Node,
        min: u32,
        max: Option<u32>,
        greedy: bool,
        backward: bool,
    ) -> Result<(), String> {
        let captures = group_range(node);
        if greedy && !self.full_unicode {
            let atom = match node {
                Node::Char(value, ic) => Some(Atom::Char(*value, *ic)),
                Node::Any(dot_all) => Some(Atom::Any(*dot_all)),
                Node::Class(class) => {
                    self.classes.push(class.clone());
                    Some(Atom::Class(self.classes.len() - 1))
                }
                _ => None,
            };
            if let Some(atom) = atom {
                self.emit(Inst::Star { atom, min, max });
                return Ok(());
            }
        }
        let empty = can_be_empty(node);
        // the required iterations are copies of the body
        let copies = min.min(100_000);
        for _ in 0..copies {
            self.compile_iteration(node, captures, backward)?;
            self.check()?;
        }
        match max {
            None => {
                // loop: split -> body -> (progress) -> jump loop
                let mark = self.marks;
                self.marks += 1;
                let split = self.emit(Inst::Split(0, 0));
                if empty {
                    self.emit(Inst::Mark(mark));
                }
                self.compile_iteration(node, captures, backward)?;
                if empty {
                    self.emit(Inst::Progress(mark));
                }
                self.emit(Inst::Jump(split));
                let exit = self.program.len();
                self.program[split] = if greedy {
                    Inst::Split(split + 1, exit)
                } else {
                    Inst::Split(exit, split + 1)
                };
            }
            Some(max) => {
                let optional = max.saturating_sub(min);
                let mut splits = Vec::new();
                for _ in 0..optional {
                    let split = self.emit(Inst::Split(0, 0));
                    splits.push(split);
                    let mark = self.marks;
                    if empty {
                        self.marks += 1;
                        self.emit(Inst::Mark(mark));
                    }
                    self.compile_iteration(node, captures, backward)?;
                    if empty {
                        self.emit(Inst::Progress(mark));
                    }
                    self.check()?;
                }
                let exit = self.program.len();
                for split in splits {
                    self.program[split] = if greedy {
                        Inst::Split(split + 1, exit)
                    } else {
                        Inst::Split(exit, split + 1)
                    };
                }
            }
        }
        Ok(())
    }
}

type ParsedPattern = (Node, usize, Vec<(String, Vec<usize>)>);

fn parse_pattern_units(units: &[u32], flags: Flags) -> Result<ParsedPattern, String> {
    let (total_groups, has_names) = Parser::scan_groups(units, flags.unicode_sets);
    let mut parser = Parser {
        pattern: units,
        position: 0,
        flags,
        ignore_case: flags.ignore_case,
        multiline: flags.multiline,
        dot_all: flags.dot_all,
        groups: 0,
        total_groups,
        names: Vec::new(),
        named_refs: Vec::new(),
        has_names,
    };
    let (node, _) = parser.disjunction()?;
    if parser.position < units.len() {
        return Err(syntax(if units[parser.position] == ')' as u32 {
            "Unmatched ')'"
        } else {
            "Unexpected character"
        }));
    }
    for name in &parser.named_refs {
        if !parser.names.iter().any(|(existing, _)| existing == name) {
            return Err(syntax("Invalid named capture referenced"));
        }
    }
    Ok((node, parser.groups + 1, parser.names))
}

fn parse_pattern(pattern: &str, flags: Flags) -> Result<ParsedPattern, String> {
    // unicode mode reads the pattern by code point, otherwise by utf-16 unit
    let units: Vec<u32> = if flags.full_unicode() {
        pattern.chars().map(|character| character as u32).collect()
    } else {
        pattern.encode_utf16().map(u32::from).collect()
    };
    parse_pattern_units(&units, flags)
}

fn parse_pattern_js(pattern: &super::JsStr, flags: Flags) -> Result<ParsedPattern, String> {
    let Some(raw) = pattern.surrogate_units() else {
        return parse_pattern(pattern, flags);
    };
    let units: Vec<u32> = if flags.full_unicode() {
        let mut out = Vec::with_capacity(raw.len());
        let mut i = 0usize;
        while i < raw.len() {
            let u = raw[i];
            if (0xd800..0xdc00).contains(&u)
                && let Some(&low) = raw.get(i + 1)
                && (0xdc00..0xe000).contains(&low)
            {
                let cp = 0x10000 + (((u as u32 - 0xd800) << 10) | (low as u32 - 0xdc00));
                out.push(cp);
                i += 2;
            } else {
                out.push(u as u32);
                i += 1;
            }
        }
        out
    } else {
        raw.iter().copied().map(u32::from).collect()
    };
    parse_pattern_units(&units, flags)
}

pub(super) fn validate_js(pattern: &super::JsStr, flags: &str) -> Result<(), String> {
    compile_cached_js(pattern, flags).map(|_| ())
}

impl Regex {
    pub(super) fn new(pattern: &str, flags: Flags) -> Result<Self, String> {
        Self::from_parsed(parse_pattern(pattern, flags)?, flags)
    }

    pub(super) fn new_js(pattern: &super::JsStr, flags: Flags) -> Result<Self, String> {
        Self::from_parsed(parse_pattern_js(pattern, flags)?, flags)
    }

    fn from_parsed(parsed: ParsedPattern, flags: Flags) -> Result<Self, String> {
        let (node, groups, names) = parsed;
        let mut compiler = Compiler {
            program: Vec::new(),
            classes: Vec::new(),
            marks: 0,
            names: &names,
            full_unicode: flags.full_unicode(),
        };
        compiler.emit(Inst::Save(0));
        compiler.compile(&node, false)?;
        compiler.emit(Inst::Save(1));
        compiler.emit(Inst::Match);
        let program = compiler.program;
        let classes = compiler.classes;
        let marks = compiler.marks;
        let mut regex = Regex {
            program,
            classes,
            class_ascii: Vec::new(),
            groups,
            names,
            marks,
            flags,
            leads: std::cell::OnceCell::new(),
            ascii_units: std::cell::OnceCell::new(),
            ascii_split: std::cell::OnceCell::new(),
            ascii_fast: std::cell::OnceCell::new(),
            anchored: std::cell::OnceCell::new(),
        };
        regex.class_ascii = regex
            .classes
            .iter()
            .map(|class| {
                (0..128u32).fold(0u128, |bits, unit| {
                    bits | (u128::from(regex.class_matches(class, unit)) << unit)
                })
            })
            .collect();
        Ok(regex)
    }

    // the ascii units a pattern of one character or one class matches, a bit each, so a scan
    // tests a unit with a shift; none for any other pattern
    pub(super) fn ascii_units(&self) -> Option<u128> {
        *self.ascii_units.get_or_init(|| {
            self.unit_match(0)?;
            Some((0..128u16).fold(0u128, |bits, unit| {
                bits | (u128::from(self.unit_match(unit) == Some(true)) << unit)
            }))
        })
    }

    // fast ascii split classifier for single unit/class or greedy `+` repeat (such as /[\/]/ or /\s+/)
    pub(super) fn ascii_split(&self) -> Option<(AsciiSplit, bool)> {
        *self.ascii_split.get_or_init(|| {
            if let Some(mask) = self.ascii_units() {
                return Some((AsciiSplit::from_mask(mask), false));
            }
            if self.flags.full_unicode() || self.groups != 1 {
                return None;
            }
            let mask = match self.program.as_slice() {
                [
                    Inst::Save(0),
                    Inst::Star {
                        atom: atom @ (Atom::Char(..) | Atom::Class(_)),
                        min: 1,
                        max: None,
                    },
                    Inst::Save(1),
                    Inst::Match,
                ] => self.atom_ascii(*atom),
                _ => return None,
            };
            Some((AsciiSplit::from_mask(mask), true))
        })
    }

    pub(super) fn ascii_fast(&self) -> Option<&AsciiFast> {
        self.ascii_fast
            .get_or_init(|| {
                if !self.names.is_empty() || self.groups > 2 {
                    return None;
                }
                let prog = self.program.as_slice();
                if prog.len() < 4 || !matches!(prog.first(), Some(Inst::Save(0))) {
                    return None;
                }
                if !matches!(
                    prog.get(prog.len() - 2..),
                    Some([Inst::Save(1), Inst::Match])
                ) {
                    return None;
                }
                let inner = &prog[1..prog.len() - 2];
                let (core, capture1, base_pc) = if self.groups == 2 {
                    if inner.len() >= 3
                        && matches!(inner.first(), Some(Inst::Save(2)))
                        && matches!(inner.last(), Some(Inst::Save(3)))
                    {
                        (&inner[1..inner.len() - 1], true, 2usize)
                    } else {
                        return None;
                    }
                } else {
                    (inner, false, 1usize)
                };
                if core.is_empty() {
                    return None;
                }
                let char_mask = |expected: u32, ic: bool| -> u128 {
                    (0..128u32).fold(0u128, |bits, unit| {
                        let ok = unit == expected
                            || (ic
                                && self.canonical_with(unit, true)
                                    == self.canonical_with(expected, true));
                        bits | (u128::from(ok) << unit)
                    })
                };
                let class_mask = |class: &Class| -> u128 {
                    (0..128u32).fold(0u128, |bits, unit| {
                        bits | (u128::from(self.class_matches(class, unit)) << unit)
                    })
                };
                match core {
                    [Inst::Char(c, ic)] => {
                        return Some(AsciiFast::Class {
                            mask: char_mask(*c, *ic),
                            repeat_plus: false,
                            capture1,
                        });
                    }
                    [Inst::Class(idx)] => {
                        return Some(AsciiFast::Class {
                            mask: class_mask(&self.classes[*idx]),
                            repeat_plus: false,
                            capture1,
                        });
                    }
                    [
                        Inst::Char(c1, ic1),
                        Inst::Split(a, b),
                        Inst::Char(c2, ic2),
                        Inst::Jump(j),
                    ] if c1 == c2
                        && ic1 == ic2
                        && *a == base_pc + 2
                        && *b == base_pc + 4
                        && *j == base_pc + 1 =>
                    {
                        return Some(AsciiFast::Class {
                            mask: char_mask(*c1, *ic1),
                            repeat_plus: true,
                            capture1,
                        });
                    }
                    [
                        Inst::Class(i1),
                        Inst::Split(a, b),
                        Inst::Class(i2),
                        Inst::Jump(j),
                    ] if self.classes[*i1] == self.classes[*i2]
                        && *a == base_pc + 2
                        && *b == base_pc + 4
                        && *j == base_pc + 1 =>
                    {
                        return Some(AsciiFast::Class {
                            mask: class_mask(&self.classes[*i1]),
                            repeat_plus: true,
                            capture1,
                        });
                    }
                    [
                        Inst::Star {
                            atom: atom @ (Atom::Char(..) | Atom::Class(_)),
                            min: 1,
                            max: None,
                        },
                    ] => {
                        return Some(AsciiFast::Class {
                            mask: self.atom_ascii(*atom),
                            repeat_plus: true,
                            capture1,
                        });
                    }
                    _ => {}
                }
                // plain ascii literal sequence
                let first_ic = match core[0] {
                    Inst::Char(c, ic) if c < 128 => ic,
                    _ => return None,
                };
                let mut bytes = Vec::with_capacity(core.len());
                for inst in core {
                    match *inst {
                        Inst::Char(c, ic) if c < 128 && ic == first_ic => bytes.push(c as u8),
                        _ => return None,
                    }
                }
                Some(AsciiFast::Literal {
                    bytes: bytes.into_boxed_slice(),
                    ignore_case: first_ic,
                    capture1,
                })
            })
            .as_ref()
    }

    fn leads(&self) -> &[[Lead; 2]] {
        self.leads.get_or_init(|| {
            // a program this long is one of counted copies, whose leads would take more room
            // than they save time
            if self.program.len() > MAX_LED_PROGRAM {
                return Vec::new();
            }
            let of = |(pc, inst): (usize, &Inst)| match *inst {
                Inst::Split(first, second) => [self.lead(first), self.lead(second)],
                Inst::Star { .. } => [self.lead(pc + 1), Lead::ANY],
                _ if pc == 0 => [self.lead(0), Lead::ANY],
                _ => [Lead::ANY; 2],
            };
            self.program.iter().enumerate().map(of).collect()
        })
    }

    // a search with such a pattern need not try any place but the first
    fn anchored(&self) -> bool {
        *self.anchored.get_or_init(|| {
            let mut seen = Vec::new();
            let mut waiting = vec![0];
            while let Some(pc) = waiting.pop() {
                if seen.contains(&pc) {
                    continue;
                }
                if seen.len() == 64 {
                    return false;
                }
                seen.push(pc);
                match self.program[pc] {
                    Inst::Start(false) => {}
                    Inst::Save(_) | Inst::Clear(..) | Inst::Mark(_) => waiting.push(pc + 1),
                    Inst::Split(first, second) => waiting.extend([first, second]),
                    Inst::Jump(target) => waiting.push(target),
                    _ => return false,
                }
            }
            true
        })
    }

    // follows every way through the program from a step to the next character it reads
    fn lead(&self, from: usize) -> Lead {
        let mut lead = Lead::default();
        let mut seen = Vec::new();
        let mut waiting = vec![from];
        while let Some(pc) = waiting.pop() {
            if seen.contains(&pc) {
                continue;
            }
            if seen.len() == 64 {
                return Lead::ANY;
            }
            seen.push(pc);
            let atom = match self.program[pc] {
                Inst::Char(value, ic) => Atom::Char(value, ic),
                Inst::Any(dot_all) => Atom::Any(dot_all),
                Inst::Class(index) => Atom::Class(index),
                Inst::Star { atom, min, .. } => {
                    if min == 0 {
                        waiting.push(pc + 1);
                    }
                    atom
                }
                Inst::Split(first, second) => {
                    waiting.extend([first, second]);
                    continue;
                }
                Inst::Jump(target) => {
                    waiting.push(target);
                    continue;
                }
                // an assertion reads without moving, so what comes after it still begins here
                Inst::Look { end, .. } => {
                    waiting.push(end);
                    continue;
                }
                Inst::Save(_)
                | Inst::Clear(..)
                | Inst::Mark(_)
                | Inst::Progress(_)
                | Inst::Start(_)
                | Inst::End(_)
                | Inst::Boundary(..) => {
                    waiting.push(pc + 1);
                    continue;
                }
                Inst::RgiEmoji | Inst::Backref(..) | Inst::NamedBackref(..) | Inst::Match => {
                    return Lead::ANY;
                }
            };
            lead.ascii |= match atom {
                Atom::Char(value @ 0..128, false) => 1 << value,
                atom => self.atom_ascii(atom),
            };
            lead.other |= !matches!(atom, Atom::Char(0..128, false));
        }
        lead
    }

    // the first match at or after start (only at start when sticky)
    pub(super) fn find(
        &self,
        subject: &[u16],
        start: usize,
        sticky: bool,
    ) -> Result<Option<Match>, String> {
        let mut steps = 0u64;
        let mut position = start;
        let mut state = take_scratch_state(self.groups * 2, self.marks);
        let lead = self.leads().first().map_or(Lead::ANY, |[lead, _]| *lead);
        let sticky = sticky || self.anchored();
        let result = (|| {
            while position <= subject.len() {
                if lead.allows(subject.get(position))
                    && self.may_start_at(subject, position)
                    && let Some(captures) = self.run(subject, position, &mut state, &mut steps)?
                {
                    return Ok(Some(Match { captures }));
                }
                if sticky {
                    break;
                }
                // a failed start on an unbounded run fails at every later start that run covers,
                // since those try a subset of its ends against the same rest of the program
                if let Some(Inst::Star {
                    atom, max: None, ..
                }) = self.program.get(1)
                {
                    while subject
                        .get(position)
                        .is_some_and(|&unit| self.atom_matches(*atom, u32::from(unit)))
                    {
                        position += 1;
                    }
                }
                position += 1;
                // unicode mode never starts inside a surrogate pair
                if self.flags.full_unicode()
                    && position < subject.len()
                    && (0xdc00..0xe000).contains(&subject[position])
                    && (0xd800..0xdc00).contains(&subject[position - 1])
                {
                    position += 1;
                }
            }
            Ok(None)
        })();
        return_scratch_state(state);
        result
    }

    // whether a code unit is a whole match, for a pattern that is one character or one class
    // and no more, which a split can then find by scanning; none for any other pattern
    pub(super) fn unit_match(&self, unit: u16) -> Option<bool> {
        if self.flags.full_unicode() || self.groups != 1 {
            return None;
        }
        let value = u32::from(unit);
        match self.program.as_slice() {
            [
                Inst::Save(0),
                Inst::Char(expected, ic),
                Inst::Save(1),
                Inst::Match,
            ] => Some(
                value == *expected
                    || (*ic
                        && self.canonical_with(value, true)
                            == self.canonical_with(*expected, true)),
            ),
            [
                Inst::Save(0),
                Inst::Class(index),
                Inst::Save(1),
                Inst::Match,
            ] => Some(self.class_matches(&self.classes[*index], value)),
            _ => None,
        }
    }

    // a program whose first step reads one character can only match where that character
    // is, so find skips every other start without setting up a run there; the assertions
    // ahead of that step read without moving, so they leave the start where it is
    fn may_start_at(&self, subject: &[u16], position: usize) -> bool {
        let value = || self.decode(subject, position).map(|(value, _)| value);
        let mut first = None;
        for inst in &self.program[1..] {
            match inst {
                Inst::Save(_) => {}
                Inst::Start(multiline) => {
                    if !(position == 0
                        || (*multiline
                            && Self::is_line_terminator(u32::from(subject[position - 1]))))
                    {
                        return false;
                    }
                }
                Inst::Boundary(word, ic) => {
                    let before = position > 0 && self.is_word(subject, position - 1, *ic);
                    if (before != self.is_word(subject, position, *ic)) != *word {
                        return false;
                    }
                }
                inst => {
                    first = Some(inst);
                    break;
                }
            }
        }
        match first {
            Some(Inst::Char(expected, ic)) => value().is_some_and(|value| {
                value == *expected
                    || (*ic
                        && self.canonical_with(value, true) == self.canonical_with(*expected, true))
            }),
            Some(Inst::Class(index)) => value().is_some_and(|value| self.class_at(*index, value)),
            Some(Inst::Star { atom, min, .. }) if *min > 0 => subject
                .get(position)
                .is_some_and(|&unit| self.atom_matches(*atom, u32::from(unit))),
            _ => true,
        }
    }

    // the ascii units an atom matches, a bit each
    fn atom_ascii(&self, atom: Atom) -> u128 {
        (0..128u32).fold(0u128, |bits, unit| {
            bits | (u128::from(self.atom_matches(atom, unit)) << unit)
        })
    }

    // the longest end of a greedy run, from `from` back to `least`, where the character the
    // program reads next can follow it; any end for a program that reads something else next
    fn star_fit(
        &self,
        subject: &[u16],
        next: usize,
        from: usize,
        least: usize,
        backward: bool,
    ) -> Option<usize> {
        let Inst::Char(expected, ic) = self.program[next] else {
            let lead = (self.leads().get(next - 1)).map_or(Lead::ANY, |[lead, _]| *lead);
            return if backward || lead.empty {
                Some(from)
            } else {
                (least..=from)
                    .rev()
                    .find(|&end| lead.allows(subject.get(end)))
            };
        };
        let fits = |end: usize| {
            let unit = if backward {
                end.checked_sub(1).map(|before| subject[before])
            } else {
                subject.get(end).copied()
            };
            unit.is_some_and(|unit| self.atom_matches(Atom::Char(expected, ic), u32::from(unit)))
        };
        if backward {
            (from..=least).find(|&end| fits(end))
        } else {
            (least..=from).rev().find(|&end| fits(end))
        }
    }

    #[inline]
    fn atom_matches(&self, atom: Atom, value: u32) -> bool {
        match atom {
            Atom::Char(expected, ic) => {
                value == expected
                    || (ic
                        && self.canonical_with(value, true) == self.canonical_with(expected, true))
            }
            Atom::Any(dot_all) => dot_all || !Self::is_line_terminator(value),
            Atom::Class(index) => self.class_at(index, value),
        }
    }

    #[inline]
    fn class_at(&self, index: usize, value: u32) -> bool {
        match self.class_ascii.get(index) {
            Some(bits) if value < 128 => bits & (1u128 << value) != 0,
            _ => self.class_matches(&self.classes[index], value),
        }
    }

    fn run(
        &self,
        subject: &[u16],
        start: usize,
        state: &mut State,
        steps: &mut u64,
    ) -> Result<Option<Captures>, String> {
        state.slots.fill(None);
        state.marks.fill(None);
        state.stack.clear();
        state.undo.clear();
        if self
            .execute(subject, 0, start, false, state, steps)?
            .is_some()
        {
            let captures = (0..self.groups)
                .map(
                    |group| match (state.slots[group * 2], state.slots[group * 2 + 1]) {
                        (Some(start), Some(end)) => Some((start, end)),
                        _ => None,
                    },
                )
                .collect();
            return Ok(Some(captures));
        }
        Ok(None)
    }

    fn decode(&self, subject: &[u16], position: usize) -> Option<(u32, usize)> {
        let unit = *subject.get(position)?;
        if self.flags.full_unicode()
            && (0xd800..0xdc00).contains(&unit)
            && let Some(&low) = subject.get(position + 1)
            && (0xdc00..0xe000).contains(&low)
        {
            return Some((
                0x10000 + ((u32::from(unit) - 0xd800) << 10) + (u32::from(low) - 0xdc00),
                2,
            ));
        }
        Some((u32::from(unit), 1))
    }

    fn decode_back(&self, subject: &[u16], position: usize) -> Option<(u32, usize)> {
        if position == 0 {
            return None;
        }
        let unit = subject[position - 1];
        if self.flags.full_unicode()
            && (0xdc00..0xe000).contains(&unit)
            && position >= 2
            && (0xd800..0xdc00).contains(&subject[position - 2])
        {
            return Some((
                0x10000
                    + ((u32::from(subject[position - 2]) - 0xd800) << 10)
                    + (u32::from(unit) - 0xdc00),
                2,
            ));
        }
        Some((u32::from(unit), 1))
    }

    fn canonical_with(&self, value: u32, ignore_case: bool) -> u32 {
        if !ignore_case {
            return value;
        }
        canonicalize(value, self.flags.full_unicode())
    }

    fn class_matches(&self, class: &Class, value: u32) -> bool {
        let test = |value: u32| {
            class
                .ranges
                .iter()
                .any(|(start, end)| (*start..=*end).contains(&value))
                || class
                    .properties
                    .iter()
                    .any(|(property, negated)| in_table(property, value) != *negated)
        };
        let mut found = test(value);
        if !found && class.ignore_case {
            found = case_variants(value, self.flags.full_unicode())
                .into_iter()
                .any(test);
        }
        found != class.negated
    }

    fn is_word(&self, subject: &[u16], position: usize, ignore_case: bool) -> bool {
        let Some(&unit) = subject.get(position) else {
            return false;
        };
        matches!(unit, 0x30..=0x39 | 0x41..=0x5a | 0x5f | 0x61..=0x7a)
            || (self.flags.full_unicode() && ignore_case && matches!(unit, 0x017f | 0x212a))
    }

    fn match_rgi_emoji(&self, subject: &[u16], position: usize) -> Option<usize> {
        let (first, w1) = self.decode(subject, position)?;
        // keycap sequence [0-9#*] u+fe0f u+20e3
        if matches!(first, 0x23 | 0x2a | 0x30..=0x39)
            && subject.get(position + w1) == Some(&0xfe0f)
            && subject.get(position + w1 + 1) == Some(&0x20e3)
        {
            return Some(position + w1 + 2);
        }
        // regional indicator flag pair
        if (0x1f1e6..=0x1f1ff).contains(&first)
            && let Some((second, w2)) = self.decode(subject, position + w1)
            && (0x1f1e6..=0x1f1ff).contains(&second)
        {
            return Some(position + w1 + w2);
        }
        if !is_emoji_base(first) {
            return None;
        }
        let mut pos = position + w1;
        // tag sequence such as black flag subdivisions
        if first == 0x1f3f4 {
            let mut p = pos;
            while let Some((cp, w)) = self.decode(subject, p) {
                if (0xe0020..=0xe007e).contains(&cp) {
                    p += w;
                } else {
                    break;
                }
            }
            if p > pos
                && let Some((0xe007f, w)) = self.decode(subject, p)
            {
                return Some(p + w);
            }
        }
        loop {
            if subject.get(pos) == Some(&0xfe0f) {
                pos += 1;
            }
            if let Some((cp, w)) = self.decode(subject, pos)
                && (0x1f3fb..=0x1f3ff).contains(&cp)
            {
                pos += w;
            }
            if subject.get(pos) == Some(&0x200d)
                && let Some((next_cp, nw)) = self.decode(subject, pos + 1)
                && is_emoji_base(next_cp)
            {
                pos += 1 + nw;
                continue;
            }
            break;
        }
        Some(pos)
    }

    fn is_line_terminator(value: u32) -> bool {
        matches!(value, 0x0a | 0x0d | 0x2028 | 0x2029)
    }

    // the backtracking loop; returns the end position of a match of the program from pc
    fn execute(
        &self,
        subject: &[u16],
        pc: usize,
        position: usize,
        backward: bool,
        state: &mut State,
        steps: &mut u64,
    ) -> Result<Option<usize>, String> {
        let stack_base = state.stack.len();
        let undo_base = state.undo.len();
        let leads = self.leads();
        let (mut pc, mut position) = (pc, position);
        loop {
            *steps += 1;
            if *steps > MAX_STEPS {
                return Err(syntax("Regular expression is too complex to match"));
            }
            let mut fail = false;
            match self.program[pc] {
                Inst::Char(expected, ic) => {
                    let decoded = if backward {
                        self.decode_back(subject, position)
                    } else {
                        self.decode(subject, position)
                    };
                    match decoded {
                        Some((value, width))
                            if value == expected
                                || (ic
                                    && self.canonical_with(value, true)
                                        == self.canonical_with(expected, true)) =>
                        {
                            if backward {
                                position -= width;
                            } else {
                                position += width;
                            }
                            pc += 1;
                        }
                        _ => fail = true,
                    }
                }
                Inst::Any(dot_all) => {
                    let decoded = if backward {
                        self.decode_back(subject, position)
                    } else {
                        self.decode(subject, position)
                    };
                    match decoded {
                        Some((value, width)) if dot_all || !Self::is_line_terminator(value) => {
                            if backward {
                                position -= width;
                            } else {
                                position += width;
                            }
                            pc += 1;
                        }
                        _ => fail = true,
                    }
                }
                Inst::Class(index) => {
                    let decoded = if backward {
                        self.decode_back(subject, position)
                    } else {
                        self.decode(subject, position)
                    };
                    match decoded {
                        Some((value, width)) if self.class_at(index, value) => {
                            if backward {
                                position -= width;
                            } else {
                                position += width;
                            }
                            pc += 1;
                        }
                        _ => fail = true,
                    }
                }
                Inst::RgiEmoji => {
                    let next = if backward {
                        (position.saturating_sub(32)..position)
                            .find(|&start| self.match_rgi_emoji(subject, start) == Some(position))
                    } else {
                        self.match_rgi_emoji(subject, position)
                    };
                    match next {
                        Some(end) => {
                            position = end;
                            pc += 1;
                        }
                        None => fail = true,
                    }
                }
                Inst::Split(first, second) => {
                    let [lead_first, lead_second] = match leads.get(pc) {
                        Some(leads) if !backward => {
                            leads.map(|lead| lead.allows(subject.get(position)))
                        }
                        _ => [true; 2],
                    };
                    if !lead_first {
                        fail = !lead_second;
                        pc = second;
                    } else {
                        if lead_second {
                            state.stack.push(Entry::Branch {
                                pc: second,
                                position,
                                undo: state.undo.len(),
                            });
                        }
                        pc = first;
                    }
                }
                Inst::Jump(target) => pc = target,
                Inst::Save(slot) => {
                    if state.stack.len() > stack_base {
                        state.undo.push(Entry::Slot(slot, state.slots[slot]));
                    }
                    state.slots[slot] = Some(position);
                    pc += 1;
                }
                Inst::Clear(low, high) => {
                    let record = state.stack.len() > stack_base;
                    for (slot, saved) in state.slots.iter_mut().enumerate().take(high + 1).skip(low)
                    {
                        if saved.is_some() {
                            let prev = saved.take();
                            if record {
                                state.undo.push(Entry::Slot(slot, prev));
                            }
                        }
                    }
                    pc += 1;
                }
                Inst::Mark(mark) => {
                    if state.stack.len() > stack_base {
                        state.undo.push(Entry::Mark(mark, state.marks[mark]));
                    }
                    state.marks[mark] = Some(position);
                    pc += 1;
                }
                Inst::Progress(mark) => {
                    if state.marks[mark] == Some(position) {
                        fail = true;
                    } else {
                        pc += 1;
                    }
                }
                Inst::Start(multiline) => {
                    let at_start = position == 0
                        || (multiline
                            && Self::is_line_terminator(u32::from(subject[position - 1])));
                    if at_start { pc += 1 } else { fail = true }
                }
                Inst::End(multiline) => {
                    let at_end = position == subject.len()
                        || (multiline && Self::is_line_terminator(u32::from(subject[position])));
                    if at_end { pc += 1 } else { fail = true }
                }
                Inst::Boundary(word, ic) => {
                    let before = position > 0 && self.is_word(subject, position - 1, ic);
                    let after = self.is_word(subject, position, ic);
                    if (before != after) == word {
                        pc += 1
                    } else {
                        fail = true
                    }
                }
                Inst::Backref(group, ic) => {
                    match (
                        state.slots.get(group * 2).copied().flatten(),
                        state.slots.get(group * 2 + 1).copied().flatten(),
                    ) {
                        (Some(start), Some(end)) if start <= end => {
                            let length = end - start;
                            let target_opt = if backward {
                                position.checked_sub(length).filter(|&t| {
                                    !(self.flags.full_unicode()
                                        && t > 0
                                        && t < subject.len()
                                        && (0xd800..0xdc00).contains(&subject[t - 1])
                                        && (0xdc00..0xe000).contains(&subject[t]))
                                })
                            } else {
                                (position + length <= subject.len())
                                    .then_some(position)
                                    .filter(|&t| {
                                        let end_pos = t + length;
                                        !(self.flags.full_unicode()
                                            && end_pos < subject.len()
                                            && end_pos > 0
                                            && (0xd800..0xdc00).contains(&subject[end_pos - 1])
                                            && (0xdc00..0xe000).contains(&subject[end_pos]))
                                    })
                            };
                            let matches = target_opt.is_some_and(|target| {
                                (0..length).all(|offset| {
                                    let left = u32::from(subject[start + offset]);
                                    let right = u32::from(subject[target + offset]);
                                    left == right
                                        || (ic
                                            && self.canonical_with(left, true)
                                                == self.canonical_with(right, true))
                                })
                            });
                            if matches {
                                if backward {
                                    position -= length;
                                } else {
                                    position += length;
                                }
                                pc += 1;
                            } else {
                                fail = true;
                            }
                        }
                        // an unset group matches the empty string
                        _ => pc += 1,
                    }
                }
                Inst::NamedBackref(name_idx, ic) => {
                    let active = self.names[name_idx].1.iter().find_map(|&group| {
                        match (
                            state.slots.get(group * 2).copied().flatten(),
                            state.slots.get(group * 2 + 1).copied().flatten(),
                        ) {
                            (Some(start), Some(end)) if start <= end => Some((start, end)),
                            _ => None,
                        }
                    });
                    match active {
                        Some((start, end)) => {
                            let length = end - start;
                            let target_opt = if backward {
                                position.checked_sub(length).filter(|&t| {
                                    !(self.flags.full_unicode()
                                        && t > 0
                                        && t < subject.len()
                                        && (0xd800..0xdc00).contains(&subject[t - 1])
                                        && (0xdc00..0xe000).contains(&subject[t]))
                                })
                            } else {
                                (position + length <= subject.len())
                                    .then_some(position)
                                    .filter(|&t| {
                                        let end_pos = t + length;
                                        !(self.flags.full_unicode()
                                            && end_pos < subject.len()
                                            && end_pos > 0
                                            && (0xd800..0xdc00).contains(&subject[end_pos - 1])
                                            && (0xdc00..0xe000).contains(&subject[end_pos]))
                                    })
                            };
                            let matches = target_opt.is_some_and(|target| {
                                (0..length).all(|offset| {
                                    let left = u32::from(subject[start + offset]);
                                    let right = u32::from(subject[target + offset]);
                                    left == right
                                        || (ic
                                            && self.canonical_with(left, true)
                                                == self.canonical_with(right, true))
                                })
                            });
                            if matches {
                                if backward {
                                    position -= length;
                                } else {
                                    position += length;
                                }
                                pc += 1;
                            } else {
                                fail = true;
                            }
                        }
                        None => pc += 1,
                    }
                }
                Inst::Look {
                    end,
                    behind,
                    negate,
                } => {
                    let saved = state.slots.clone();
                    let found = self
                        .execute(subject, pc + 1, position, behind, state, steps)?
                        .is_some();
                    if found != negate {
                        if negate {
                            state.slots = saved;
                        } else if state.stack.len() > stack_base {
                            // keep the captures the assertion set, undoable as a unit
                            for (slot, old) in saved.into_iter().enumerate() {
                                if state.slots[slot] != old {
                                    state.undo.push(Entry::Slot(slot, old));
                                }
                            }
                        }
                        pc = end;
                    } else {
                        state.slots = saved;
                        fail = true;
                    }
                }
                Inst::Star { atom, min, max } => {
                    let limit = max.map_or(usize::MAX, |max| max as usize);
                    let mut taken = 0usize;
                    let mut at = position;
                    while taken < limit {
                        let unit = if backward {
                            at.checked_sub(1).map(|before| subject[before])
                        } else {
                            subject.get(at).copied()
                        };
                        match unit {
                            Some(unit) if self.atom_matches(atom, u32::from(unit)) => {
                                taken += 1;
                                if backward {
                                    at -= 1;
                                } else {
                                    at += 1;
                                }
                            }
                            _ => break,
                        }
                    }
                    *steps += taken as u64;
                    let least = if backward {
                        position.checked_sub(min as usize)
                    } else {
                        Some(position + min as usize)
                    };
                    match least.filter(|_| taken >= min as usize).and_then(|least| {
                        Some((least, self.star_fit(subject, pc + 1, at, least, backward)?))
                    }) {
                        Some((least, at)) => {
                            if at != least {
                                state.stack.push(Entry::Star {
                                    pc: pc + 1,
                                    least,
                                    position: if backward { at + 1 } else { at - 1 },
                                    undo: state.undo.len(),
                                    backward,
                                });
                            }
                            position = at;
                            pc += 1;
                        }
                        None => fail = true,
                    }
                }
                Inst::Match => {
                    state.stack.truncate(stack_base);
                    state.undo.truncate(undo_base);
                    return Ok(Some(position));
                }
            }
            if fail {
                loop {
                    if state.stack.len() <= stack_base {
                        state.undo.truncate(undo_base);
                        return Ok(None);
                    }
                    let (next, at, depth) = match state.stack.pop() {
                        Some(Entry::Branch { pc, position, undo }) => (pc, position, undo),
                        // a run gives back one more unit, and keeps the rest to give back after
                        Some(Entry::Star {
                            pc,
                            least,
                            position,
                            undo,
                            backward,
                        }) => {
                            let Some(position) =
                                self.star_fit(subject, pc, position, least, backward)
                            else {
                                continue;
                            };
                            if position != least {
                                state.stack.push(Entry::Star {
                                    pc,
                                    least,
                                    position: if backward { position + 1 } else { position - 1 },
                                    undo,
                                    backward,
                                });
                            }
                            (pc, position, undo)
                        }
                        _ => continue,
                    };
                    while state.undo.len() > depth {
                        match state.undo.pop() {
                            Some(Entry::Slot(slot, old)) => state.slots[slot] = old,
                            Some(Entry::Mark(mark, old)) => state.marks[mark] = old,
                            _ => {}
                        }
                    }
                    pc = next;
                    position = at;
                    break;
                }
            }
        }
    }
}

enum Entry {
    Branch {
        pc: usize,
        position: usize,
        undo: usize,
    },
    // where a greedy run goes on from next, and the nearest end it may give back to
    Star {
        pc: usize,
        least: usize,
        position: usize,
        undo: usize,
        backward: bool,
    },
    Slot(usize, Option<usize>),
    Mark(usize, Option<usize>),
}

struct State {
    slots: Vec<Option<usize>>,
    marks: Vec<Option<usize>>,
    stack: Vec<Entry>,
    undo: Vec<Entry>,
}

thread_local! {
    static SCRATCH_STATE: std::cell::RefCell<Option<State>> = const { std::cell::RefCell::new(None) };
}

fn take_scratch_state(slots_len: usize, marks_len: usize) -> State {
    let mut state = SCRATCH_STATE
        .try_with(|cell| cell.borrow_mut().take())
        .ok()
        .flatten()
        .unwrap_or_else(|| State {
            slots: Vec::new(),
            marks: Vec::new(),
            stack: Vec::new(),
            undo: Vec::new(),
        });
    state.slots.resize(slots_len, None);
    state.marks.resize(marks_len, None);
    state
}

fn return_scratch_state(mut state: State) {
    if state.slots.capacity() <= 64
        && state.marks.capacity() <= 64
        && state.stack.capacity() <= 256
        && state.undo.capacity() <= 256
    {
        state.stack.clear();
        state.undo.clear();
        let _ = SCRATCH_STATE.try_with(|cell| {
            *cell.borrow_mut() = Some(state);
        });
    }
}

// Canonicalize: simple uppercase outside unicode mode (never mapping non-ASCII to ASCII),
// simple case folding in unicode mode
fn canonicalize(value: u32, unicode: bool) -> u32 {
    if let Ok(byte) = u8::try_from(value)
        && byte.is_ascii()
    {
        return u32::from(if unicode {
            byte.to_ascii_lowercase()
        } else {
            byte.to_ascii_uppercase()
        });
    }
    if unicode {
        match value {
            0x017f => return b's' as u32,
            0x212a => return b'k' as u32,
            0x1fd3 => return 0x0390,
            0x1fe3 => return 0x03b0,
            0xfb06 => return 0xfb05,
            _ => {}
        }
    }
    let Some(character) = char::from_u32(value) else {
        return value;
    };
    if unicode {
        let mut lower = character.to_lowercase();
        return match (lower.next(), lower.next()) {
            (Some(single), None) => single as u32,
            _ => value,
        };
    }
    let mut upper = character.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(single), None) if !(value >= 128 && (single as u32) < 128) => single as u32,
        _ => value,
    }
}

fn case_variants(value: u32, unicode: bool) -> Vec<u32> {
    let Some(character) = char::from_u32(value) else {
        return Vec::new();
    };
    let mut out: Vec<u32> = character
        .to_lowercase()
        .chain(character.to_uppercase())
        .map(|variant| variant as u32)
        .filter(|variant| *variant != value && (unicode || !(value >= 128 && *variant < 128)))
        .collect();
    if unicode {
        match value {
            0x53 | 0x73 => out.push(0x017f),
            0x017f => {
                out.push(0x53);
                out.push(0x73);
            }
            0x4b | 0x6b => out.push(0x212a),
            0x212a => {
                out.push(0x4b);
                out.push(0x6b);
            }
            0x0390 => out.push(0x1fd3),
            0x1fd3 => out.push(0x0390),
            0x03b0 => out.push(0x1fe3),
            0x1fe3 => out.push(0x03b0),
            0xfb05 => out.push(0xfb06),
            0xfb06 => out.push(0xfb05),
            _ => {}
        }
    }
    out
}

fn is_emoji_base(value: u32) -> bool {
    // digits, # and * are emoji only in a keycap sequence, and regional indicators only in pairs
    value > 0x39
        && !(0x1f1e6..=0x1f1ff).contains(&value)
        && super::pattern_unicode::property("Emoji").is_some_and(|emoji| in_table(emoji, value))
}

// whether a character has what a \p{...} of that name asks for
pub(crate) fn has_property(name: &str, character: char) -> bool {
    super::pattern_unicode::property(name)
        .is_some_and(|ranges| in_table(ranges, u32::from(character)))
}

fn in_table(ranges: &[(u32, u32)], value: u32) -> bool {
    ranges
        .binary_search_by(|&(first, last)| {
            if last < value {
                std::cmp::Ordering::Less
            } else if first > value {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

// the source text as RegExp.prototype.source shows it
pub(super) fn escape_source(source: &str) -> String {
    if source.is_empty() {
        return "(?:)".to_string();
    }
    let mut escaped = String::with_capacity(source.len());
    let mut in_class = false;
    let mut characters = source.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\\' => {
                escaped.push('\\');
                if let Some(next) = characters.next() {
                    escaped.push(next);
                }
            }
            '[' => {
                in_class = true;
                escaped.push('[');
            }
            ']' => {
                in_class = false;
                escaped.push(']');
            }
            '/' if !in_class => escaped.push_str("\\/"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\u{2028}' => escaped.push_str("\\u2028"),
            '\u{2029}' => escaped.push_str("\\u2029"),
            other => escaped.push(other),
        }
    }
    escaped
}

pub(super) fn escape_source_js(source: &super::JsStr) -> super::JsStr {
    let Some(units) = source.surrogate_units() else {
        return escape_source(source).into();
    };
    if units.is_empty() {
        return "(?:)".into();
    }
    let mut escaped = Vec::with_capacity(units.len());
    let mut in_class = false;
    let mut i = 0usize;
    while i < units.len() {
        let u = units[i];
        i += 1;
        match u {
            0x005c => {
                escaped.push(u);
                if let Some(&next) = units.get(i) {
                    escaped.push(next);
                    i += 1;
                }
            }
            0x005b => {
                in_class = true;
                escaped.push(u);
            }
            0x005d => {
                in_class = false;
                escaped.push(u);
            }
            0x002f if !in_class => escaped.extend_from_slice(&[b'\\' as u16, b'/' as u16]),
            0x000a => escaped.extend_from_slice(&[b'\\' as u16, b'n' as u16]),
            0x000d => escaped.extend_from_slice(&[b'\\' as u16, b'r' as u16]),
            0x2028 => escaped.extend_from_slice(&[
                b'\\' as u16,
                b'u' as u16,
                b'2' as u16,
                b'0' as u16,
                b'2' as u16,
                b'8' as u16,
            ]),
            0x2029 => escaped.extend_from_slice(&[
                b'\\' as u16,
                b'u' as u16,
                b'2' as u16,
                b'0' as u16,
                b'2' as u16,
                b'9' as u16,
            ]),
            other => escaped.push(other),
        }
    }
    super::JsStr::from_utf16(&escaped)
}

pub(super) struct RegExpData {
    pub(super) source: super::JsStr,
    pub(super) regex: Rc<Regex>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_bound_to_the_start_are_tried_nowhere_else() {
        for (pattern, flags, bound) in [
            ("^a", "", true),
            ("(^a|(?:^b)c)", "", true),
            ("(?:^)+x", "", true),
            ("^a", "m", false),
            ("^a|b", "", false),
            ("(?:^a)?", "", false),
            ("a^", "", false),
            ("(?=^a)", "", false),
        ] {
            let regex = Regex::new(pattern, Flags::parse(flags).unwrap()).unwrap();
            assert_eq!(regex.anchored(), bound, "/{pattern}/{flags}");
        }
        assert_eq!(first("^b", "", "ab"), None);
        assert_eq!(first("^b", "m", "a\nb"), Some(vec![Some("b".into())]));
        assert_eq!(first("^(a|b)", "", "b"), Some(vec![Some("b".into()); 2]));
    }

    fn first(pattern: &str, flags: &str, subject: &str) -> Option<Vec<Option<String>>> {
        let regex = Regex::new(pattern, Flags::parse(flags).unwrap()).unwrap();
        let units: Vec<u16> = subject.encode_utf16().collect();
        regex.find(&units, 0, false).unwrap().map(|found| {
            found
                .captures
                .iter()
                .map(|capture| {
                    capture.map(|(start, end)| String::from_utf16_lossy(&units[start..end]))
                })
                .collect()
        })
    }

    fn whole(pattern: &str, flags: &str, subject: &str) -> Option<String> {
        first(pattern, flags, subject).and_then(|captures| captures[0].clone())
    }

    #[test]
    fn matches_the_core_syntax() {
        assert_eq!(whole("a+b", "", "xaaab"), Some("aaab".to_string()));
        assert_eq!(whole("a+?", "", "aaa"), Some("a".to_string()));
        assert_eq!(whole("\\d{2,3}", "", "a12345"), Some("123".to_string()));
        assert_eq!(
            whole("^\\w+@\\w+\\.com$", "", "me@site.com"),
            Some("me@site.com".to_string())
        );
        assert_eq!(whole("colou?r", "", "color"), Some("color".to_string()));
        assert_eq!(whole("[^a-c]+", "", "abcdef"), Some("def".to_string()));
        assert_eq!(whole("cat|dog", "", "hotdog"), Some("dog".to_string()));
        assert_eq!(whole("HELLO", "i", "say hello"), Some("hello".to_string()));
        assert_eq!(whole("^b", "m", "a\nb"), Some("b".to_string()));
        assert_eq!(whole("a.c", "", "a\nc"), None);
        assert_eq!(whole("a.c", "s", "a\nc"), Some("a\nc".to_string()));
        assert_eq!(whole("\\bfoo\\b", "", "a foo b"), Some("foo".to_string()));
        assert_eq!(whole("x{2}", "", "xxx"), Some("xx".to_string()));
        assert_eq!(whole("a{", "", "a{"), Some("a{".to_string()));
    }

    #[test]
    fn captures_lookaround_and_backreferences_work() {
        assert_eq!(
            first("(\\d+)-(\\d+)", "", "tel 12-34"),
            Some(vec![
                Some("12-34".into()),
                Some("12".into()),
                Some("34".into())
            ])
        );
        assert_eq!(
            first("(a)|(b)", "", "b"),
            Some(vec![Some("b".into()), None, Some("b".into())])
        );
        assert_eq!(whole("(\\w)\\1", "", "abccd"), Some("cc".to_string()));
        assert_eq!(
            whole("(?<q>['\"]).*?\\k<q>", "", "say 'hi' now"),
            Some("'hi'".to_string())
        );
        assert_eq!(whole("\\d+(?=px)", "", "10em 20px"), Some("20".to_string()));
        assert_eq!(
            whole("\\d+(?!px)\\b", "", "20px 30 em"),
            Some("30".to_string())
        );
        assert_eq!(
            whole("(?<=\\$)\\d+", "", "cost $42"),
            Some("42".to_string())
        );
        assert_eq!(whole("(?<!\\$)\\b\\d+", "", "$42 7"), Some("7".to_string()));
        assert_eq!(
            first("(a*)*b", "", "aab"),
            Some(vec![Some("aab".into()), Some("aa".into())])
        );
        assert_eq!(
            first("(?:(a)|b)+", "", "ab"),
            Some(vec![Some("ab".into()), None])
        );
    }

    #[test]
    fn unicode_mode_reads_code_points() {
        assert_eq!(
            whole("^.$", "u", "\u{1f600}"),
            Some("\u{1f600}".to_string())
        );
        assert_eq!(whole("^.$", "", "\u{1f600}"), None);
        assert_eq!(whole("\\p{Lu}+", "u", "abcDEF"), Some("DEF".to_string()));
        assert_eq!(
            whole(
                r"\p{ID_Start}\p{ID_Continue}*",
                "u",
                "1 \u{e9}t\u{e9}9_\u{200d}\u{b7}-"
            ),
            Some("\u{e9}t\u{e9}9_\u{200d}\u{b7}".to_string())
        );
        assert_eq!(whole(r"\p{IDS}+", "u", "_$1a"), Some("a".to_string()));
        assert_eq!(
            whole(r"[^\p{IDC}]+", "u", "ab -+c"),
            Some(" -+".to_string())
        );
        assert_eq!(
            whole(r"\p{Diacritic}+", "u", "e\u{301}\u{308}^x"),
            Some("\u{301}\u{308}^".to_string())
        );
        assert_eq!(
            whole(r"\P{Dia}+", "u", "\u{300}ab\u{b4}"),
            Some("ab".to_string())
        );
        assert_eq!(
            whole(
                r"([^\p{White_Space}\p{Pattern_Syntax}]*)",
                "yu",
                "plural{one"
            ),
            Some("plural".to_string())
        );
        assert_eq!(whole(r"\P{Cased}+", "u", "ab12CD"), Some("12".to_string()));
        assert_eq!(whole(r"\p{Pat_Syn}+", "u", "a{}b"), Some("{}".to_string()));
        assert_eq!(whole(r"\p{Math}+", "u", "x+=y"), Some("+=".to_string()));
        assert_eq!(whole(r"\p{Cased}", "u", "1"), None);
        assert_eq!(
            whole(r"[\p{Dia}--\p{ASCII}]+", "v", "^`\u{a8}\u{b8}x"),
            Some("\u{a8}\u{b8}".to_string())
        );
        assert_eq!(
            whole("\\u{1F600}", "u", "x\u{1f600}"),
            Some("\u{1f600}".to_string())
        );
        assert!(Regex::new("\\p{Lu}", Flags::parse("").unwrap()).is_ok());
        assert!(Regex::new("(", Flags::default()).is_err());
        assert!(Regex::new("a**", Flags::default()).is_err());
        assert!(Flags::parse("gg").is_err());
    }

    #[test]
    fn catastrophic_patterns_stop_at_the_step_limit() {
        let regex = Regex::new("(a+)+$", Flags::default()).unwrap();
        let subject: Vec<u16> = format!("{}b", "a".repeat(40)).encode_utf16().collect();
        assert!(regex.find(&subject, 0, false).is_err());
    }

    #[test]
    fn a_greedy_run_of_one_character_gives_back_what_the_rest_needs() {
        assert_eq!(whole("a+ab", "", "xaaab").as_deref(), Some("aaab"));
        assert_eq!(whole(".*foo", "", "afoobfoo!").as_deref(), Some("afoobfoo"));
        assert_eq!(whole("x{2,3}y", "", "xxxxy").as_deref(), Some("xxxy"));
        assert_eq!(whole("x{2,3}y", "", "xy"), None);
        assert_eq!(
            whole("\\b\\w+ing\\b", "", "a song, singing").as_deref(),
            Some("singing")
        );
        assert_eq!(whole("[a-z]+c", "i", "zABCc").as_deref(), Some("zABCc"));
        assert_eq!(whole("(?<=a+)b", "", "caab").as_deref(), Some("b"));
        assert_eq!(whole("(?<=^x\\d*)y", "", "x123y").as_deref(), Some("y"));
        assert_eq!(whole("(?<=^x\\d*)y", "", "xa3y"), None);
        assert_eq!(whole("a*", "", "bbb").as_deref(), Some(""));
        assert_eq!(
            whole("[\\w.]+@x", "", "aa.b@y cc.d@x").as_deref(),
            Some("cc.d@x")
        );
        assert_eq!(whole("a*b", "", "aaac aab").as_deref(), Some("aab"));
        assert_eq!(whole("\\w+\\d", "", "ab1c").as_deref(), Some("ab1"));
        assert_eq!(whole("\\s+$", "", "ab  \ncd   ").as_deref(), Some("   "));
        assert_eq!(whole("[^,]*,[^,]*$", "", "a,b,c").as_deref(), Some("b,c"));
        assert_eq!(
            first("(\\d{3})-(\\d{4})", "", "call 555-1234 now"),
            Some(vec![
                Some("555-1234".to_string()),
                Some("555".to_string()),
                Some("1234".to_string())
            ])
        );
        assert_eq!(
            whole("\\u{1F600}+", "u", "\u{1F600}\u{1F600}x").as_deref(),
            Some("\u{1F600}\u{1F600}")
        );
    }

    #[test]
    fn lookbehind_backrefs_guard_trailing_lone_surrogate_at_end() {
        let numbered = Regex::new("(?<=()\\1)$", Flags::parse("u").unwrap()).unwrap();
        let named = Regex::new("(?<=(?<a>)\\k<a>)$", Flags::parse("u").unwrap()).unwrap();
        for subject in [&[0xd800u16][..], &[0xd83du16, 0xde00, 0xd800][..]] {
            let m1 = numbered
                .find(subject, 0, false)
                .expect("numbered lookbehind succeeds");
            assert!(m1.is_some());
            let m2 = named
                .find(subject, 0, false)
                .expect("named lookbehind succeeds");
            assert!(m2.is_some());
        }
    }

    #[test]
    fn property_escapes_follow_the_character_database() {
        let found = |source: &str, text: &str| whole(source, "u", text).is_some();
        for (name, inside, outside) in [
            ("Script=Thai", "\u{e01}", "a"),
            ("sc=Khmr", "\u{1780}", "\u{e01}"),
            ("Script=Han", "\u{6f22}", "\u{3042}"),
            ("P", "\u{ff0c}", "$"),
            ("S", "$", "!"),
            ("L", "\u{e01}", "\u{345}"),
            ("Alphabetic", "\u{345}", "1"),
            ("Lu", "A", "\u{24b6}"),
            ("Uppercase", "\u{24b6}", "a"),
            ("N", "\u{bd}", "\u{4e00}"),
            ("LC", "\u{1c5}", "\u{aa}"),
            ("Cs", "", "a"),
            ("Emoji", "1", "a"),
            ("Emoji_Presentation", "\u{1f600}", "\u{a9}"),
            ("Emoji_Modifier_Base", "\u{1f44d}", "\u{1f600}"),
        ] {
            assert!(
                inside.is_empty() || found(&format!(r"^\p{{{name}}}$"), inside),
                "{name}"
            );
            assert!(!found(&format!(r"\p{{{name}}}"), outside), "{name}");
            assert!(found(&format!(r"^\P{{{name}}}$"), outside), "{name}");
        }
        // shared by hiragana and katakana, so only the extensions of a script hold it
        assert!(!found(r"\p{Script=Hiragana}", "\u{30fc}"));
        assert!(found(r"\p{Script_Extensions=Hiragana}", "\u{30fc}"));
        for unknown in [
            "Script=Nope",
            "Script",
            "gc=Thai",
            "thai",
            "Other_Alphabetic",
        ] {
            let source = format!(r"\p{{{unknown}}}");
            assert!(
                Regex::new(&source, Flags::parse("u").unwrap()).is_err(),
                "{unknown}"
            );
        }
    }

    #[test]
    fn unicode_emoji_and_regional_indicator_properties() {
        assert_eq!(
            whole(r"^\p{RI}{2}$", "u", "\u{1F1FA}\u{1F1F8}"),
            Some("\u{1F1FA}\u{1F1F8}".to_string())
        );
        assert_eq!(
            whole(r"^\p{Regional_Indicator}+$", "u", "\u{1F1EC}\u{1F1E7}"),
            Some("\u{1F1EC}\u{1F1E7}".to_string())
        );
        assert_eq!(whole(r"\p{RI}", "u", "abc"), None);
        assert_eq!(
            whole(r"\p{EMod}", "u", "x\u{1F3FB}y"),
            Some("\u{1F3FB}".to_string())
        );
        assert!(Regex::new(r"\p{Emoji_Component}", Flags::parse("u").unwrap()).is_ok());
        assert!(Regex::new(r"\p{Emoji_Modifier_Base}", Flags::parse("u").unwrap()).is_ok());
    }

    #[test]
    fn looking_at_the_next_character_changes_no_match() {
        const PIECES: [&str; 24] = [
            "a",
            "b",
            "[ab]",
            "[^a]",
            ".",
            "\\w",
            "\\s*",
            "(a|bc)",
            "(?:|b)",
            "(ab?)+",
            "(?:a|b|c)*?",
            "a{2,3}",
            "\\b",
            "^",
            "$",
            "(?=b)",
            "(?!a)",
            "(?<=a|bc)",
            "(?<!b)c",
            "\\1",
            "K",
            "\u{e9}?",
            "(?:b*|c)+",
            "[\u{100}-\u{200}a]*",
        ];
        let subjects = [
            "",
            "abcab",
            "aab bca",
            "bcbc\nab",
            "\u{e9}ab\u{150}c",
            "\u{212a}kKab",
            "ccc aaa bbb",
        ];
        let mut seed = 7u32;
        let mut pick = |count: usize| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) as usize % count
        };
        for _ in 0..3000 {
            let mut source = String::new();
            for _ in 0..1 + pick(4) {
                source.push_str(PIECES[pick(PIECES.len())]);
                if pick(4) == 0 {
                    source.push('|');
                }
            }
            let flags = Flags::parse(["", "i", "m", "u", "iu", "s"][pick(6)]).expect("flags");
            let Ok(regex) = Regex::new(&source, flags) else {
                continue;
            };
            let plain = Regex::new(&source, flags).expect("the same pattern");
            assert!(plain.leads.set(Vec::new()).is_ok());
            for subject in subjects {
                let units: Vec<u16> = subject.encode_utf16().collect();
                for start in 0..=units.len() {
                    let found = |regex: &Regex| {
                        let found = regex.find(&units, start, false).expect("few steps");
                        found.map(|found| found.captures)
                    };
                    assert_eq!(
                        found(&regex),
                        found(&plain),
                        "{source} in {subject:?} from {start}"
                    );
                }
            }
        }
    }

    #[test]
    fn pattern_cache_dedups_flag_order_evicts_fifo_and_skips_surrogates() {
        clear_pattern_cache();

        let p: super::super::JsStr = "flag_order_dedup".into();
        let a = compile_cached_js(&p, "gi").unwrap();
        let b = compile_cached_js(&p, "ig").unwrap();
        assert!(Rc::ptr_eq(&a, &b));
        PATTERN_CACHE.with(|cache| assert_eq!(cache.borrow().count, 1));

        let lone = super::super::JsStr::from_utf16(&[0xd800]);
        assert!(lone.has_surrogates());
        let s1 = compile_cached_js(&lone, "").unwrap();
        let s2 = compile_cached_js(&lone, "").unwrap();
        assert!(!Rc::ptr_eq(&s1, &s2));
        PATTERN_CACHE.with(|cache| assert_eq!(cache.borrow().count, 1));

        clear_pattern_cache();
        let mut first = None;
        let mut last = None;
        for i in 0..(PATTERN_CACHE_LIMIT + 10) {
            let pat: super::super::JsStr = format!("fifo_pat_{i}").into();
            let compiled = compile_cached_js(&pat, "").unwrap();
            if i == 0 {
                first = Some(compiled);
            } else if i == PATTERN_CACHE_LIMIT + 9 {
                last = Some(compiled);
            }
        }
        PATTERN_CACHE.with(|cache| {
            let cache = cache.borrow();
            assert_eq!(cache.count, PATTERN_CACHE_LIMIT);
            assert!(!cache.entries.contains_key("fifo_pat_0"));
            assert!(!cache.entries.contains_key("fifo_pat_9"));
            assert!(cache.entries.contains_key("fifo_pat_10"));
            assert!(
                cache
                    .entries
                    .contains_key(&format!("fifo_pat_{}", PATTERN_CACHE_LIMIT + 9))
            );
        });
        let p0: super::super::JsStr = "fifo_pat_0".into();
        let first_again = compile_cached_js(&p0, "").unwrap();
        assert!(!Rc::ptr_eq(first.as_ref().unwrap(), &first_again));
        let plast: super::super::JsStr = format!("fifo_pat_{}", PATTERN_CACHE_LIMIT + 9).into();
        let last_again = compile_cached_js(&plast, "").unwrap();
        assert!(Rc::ptr_eq(last.as_ref().unwrap(), &last_again));
        clear_pattern_cache();
    }
}
