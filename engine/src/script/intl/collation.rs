// Unicode collation over the order and the language rules in collation_data.rs

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use super::collation_data::{DIGITS, EXPANSIONS, JAPANESE, MARKS, ORDER, PINYIN, RULES, SCRIPTS};
use crate::unicode::{NormalizationForm, combining_class, normalize};

// room between two root primaries for the letters a language puts there
const STEP: u32 = 0x100;
const COMMON: u16 = 0x100;
const LIGATURE: u16 = 0xfff0;
const LOWER: u8 = 2;
const COMPATIBLE: u8 = 4;
const VARIANT: u8 = 8;
const UPPER: u8 = 0x40;
const HAN: u32 = 0x10_000 * STEP;
const UNLISTED: u32 = 0x20_000 * STEP;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Element {
    primary: u32,
    secondary: u16,
    tertiary: u8,
}

type Sequences = HashMap<char, Vec<(Vec<char>, Vec<Element>)>>;

struct Root {
    single: HashMap<char, Element>,
    sequences: Sequences,
    radicals: HashMap<char, char>,
    ascii: [Element; 128],
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(in crate::script) enum Sensitivity {
    Base,
    Accent,
    Case,
    #[default]
    Variant,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(in crate::script) enum CaseFirst {
    Upper,
    Lower,
    #[default]
    Off,
}

#[derive(Clone, Copy, Debug, Default)]
pub(in crate::script) struct Comparison {
    pub(in crate::script) sensitivity: Sensitivity,
    pub(in crate::script) case_first: CaseFirst,
    pub(in crate::script) ignore_punctuation: bool,
    pub(in crate::script) numeric: bool,
}

#[derive(Default)]
pub(in crate::script) struct Collation {
    sequences: Sequences,
    han: HashMap<char, u32>,
    // primaries from the first to before the second move ahead of the latin letters
    moved: Vec<(u32, u32)>,
    // kana of both kinds are equal and the long sound mark is a vowel
    japanese: bool,
    // an ascii character has another place or takes part in a sequence
    changes_ascii: bool,
    upper_first: bool,
    ignores_punctuation: bool,
}

fn root() -> &'static Root {
    static ROOT: OnceLock<Root> = OnceLock::new();
    ROOT.get_or_init(|| {
        let mut single = HashMap::with_capacity(ORDER.len() / 3);
        let mut sequences = Sequences::new();
        let mut last = Element {
            primary: 0,
            secondary: COMMON,
            tertiary: LOWER,
        };
        for (marker, character) in chain(MARKS) {
            match marker {
                Some('\u{1}') => last.tertiary += 1,
                Some(_) => {}
                None => {
                    last.secondary += 0x10;
                    last.tertiary = LOWER;
                }
            }
            single.insert(character, last);
        }
        last.secondary = COMMON;
        let mut form = 0;
        for (marker, character) in chain(ORDER) {
            match marker {
                Some('\u{1}') => {
                    form += 1;
                    last.tertiary = VARIANT + form;
                }
                Some('\u{2}') => {
                    last.secondary += 0x10;
                    form = 0;
                    last.tertiary = LOWER;
                }
                Some(_) => {}
                None => {
                    last = Element {
                        primary: last.primary + STEP,
                        secondary: COMMON,
                        tertiary: LOWER,
                    };
                    form = 0;
                }
            }
            let mut element = last;
            if character.is_uppercase() {
                element.tertiary |= UPPER;
            }
            let parts = normalize(character.encode_utf8(&mut [0; 4]), NormalizationForm::Nfd);
            let mut parts = parts.chars();
            let first = parts.next().unwrap_or(character);
            if first == character {
                single.insert(character, element);
            } else {
                sequences
                    .entry(first)
                    .or_default()
                    .push((parts.collect(), vec![element]));
            }
        }
        let mut root = Root {
            single,
            sequences,
            radicals: HashMap::new(),
            ascii: [Element {
                primary: 0,
                secondary: 0,
                tertiary: 0,
            }; 128],
        };
        for &(character, text) in EXPANSIONS {
            if let Some(ideograph) = text.chars().next().filter(|first| is_han(*first)) {
                root.radicals.insert(character, ideograph);
                continue;
            }
            let mut elements = Vec::new();
            for part in text.chars() {
                if !elements.is_empty() && root.single[&part].primary != 0 {
                    elements.push(Element {
                        primary: 0,
                        secondary: LIGATURE,
                        tertiary: LOWER,
                    });
                }
                elements.push(root.single[&part]);
            }
            if character.is_uppercase() {
                elements[0].tertiary |= UPPER;
            }
            root.sequences
                .entry(character)
                .or_default()
                .push((Vec::new(), elements));
        }
        for (code, slot) in root.ascii.iter_mut().enumerate() {
            if let Some(element) = root.single.get(&(code as u8 as char)) {
                *slot = *element;
            }
        }
        root
    })
}

fn chain(text: &'static str) -> impl Iterator<Item = (Option<char>, char)> {
    let mut characters = text.chars();
    std::iter::from_fn(move || {
        let first = characters.next()?;
        if first < '\u{4}' {
            return Some((Some(first), characters.next()?));
        }
        Some((None, first))
    })
}

fn is_han(character: char) -> bool {
    matches!(character,
        '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{fa0e}'..='\u{fa29}' | '\u{20000}'..='\u{3ffff}')
}

// thai and lao write these vowels before the consonant they follow in the order
fn is_leading_vowel(character: char) -> bool {
    matches!(character, '\u{e40}'..='\u{e44}' | '\u{ec0}'..='\u{ec4}')
}

fn is_thai_consonant(character: char) -> bool {
    matches!(character, '\u{e01}'..='\u{e2e}' | '\u{e81}'..='\u{eae}' | '\u{edc}'..='\u{edf}')
}

// the vowel a japanese long sound mark repeats
fn vowel_of(kana: char) -> Option<char> {
    [
        ("ぁあかさたなはまゃやらゎわヵ", 'あ'),
        ("ぃいきしちにひみりゐ", 'い'),
        ("ぅうくすつぬふむゅゆる", 'う'),
        ("ぇえけせてねへめれゑヶ", 'え'),
        ("ぉおこそとのほもょよろを", 'お'),
    ]
    .into_iter()
    .find_map(|(row, vowel)| row.contains(kana).then_some(vowel))
}

fn hiragana(character: char) -> char {
    match character {
        'ァ'..='ヴ' => char::from_u32(character as u32 - 0x60).unwrap_or(character),
        _ => character,
    }
}

fn decomposed(text: &str) -> Vec<char> {
    let mut characters: Vec<char> = if text.chars().all(|character| character < '\u{c0}') {
        text.chars().collect()
    } else {
        normalize(text, NormalizationForm::Nfd).chars().collect()
    };
    let mut index = 0;
    while index + 1 < characters.len() {
        if is_leading_vowel(characters[index]) && is_thai_consonant(characters[index + 1]) {
            characters.swap(index, index + 1);
            index += 1;
        }
        index += 1;
    }
    characters
}

impl Collation {
    pub(in crate::script) fn of(locale: &str) -> Arc<Self> {
        static KNOWN: Mutex<Vec<(&'static str, Arc<Collation>)>> = Mutex::new(Vec::new());
        let language = language_of(locale);
        let mut known = KNOWN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, collation)) = known.iter().find(|(name, _)| *name == language) {
            return collation.clone();
        }
        let collation = Arc::new(Self::build(language));
        known.push((language, collation.clone()));
        collation
    }

    pub(in crate::script) fn defaults(&self) -> Comparison {
        Comparison {
            case_first: if self.upper_first {
                CaseFirst::Upper
            } else {
                CaseFirst::Off
            },
            ignore_punctuation: self.ignores_punctuation,
            ..Comparison::default()
        }
    }

    fn build(language: &str) -> Self {
        let mut collation = Self::default();
        if let Some((_, rules)) = RULES.iter().find(|(name, _)| *name == language) {
            collation.apply(rules);
        }
        collation.changes_ascii = collation.sequences.iter().any(|(first, entries)| {
            entries.iter().any(|(rest, _)| {
                rest.iter().any(char::is_ascii) || rest.is_empty() && first.is_ascii()
            })
        });
        let (order, scripts) = match language {
            "zh" => (PINYIN, "Hani"),
            "zh-Hant" => ("", "Hani"),
            "ja" => (JAPANESE, "Latn Kana Hani"),
            _ => return collation,
        };
        collation.reorder(scripts);
        collation.japanese = language == "ja";
        collation.han = order.chars().zip(0..).collect();
        collation
    }

    fn reorder(&mut self, scripts: &str) {
        let root = root();
        for script in scripts.split(' ') {
            if script == "Hani" {
                self.moved.push((HAN, UNLISTED));
            } else if let Some((_, first, last)) = SCRIPTS.iter().find(|(name, ..)| *name == script)
            {
                self.moved
                    .push((root.single[first].primary, root.single[last].primary + STEP));
            }
        }
    }

    // the syntax of ICU's rules: & resets, < << <<< add after with a difference in letter,
    // accent or case, = adds an equal, / appends to what the text stands for
    fn apply(&mut self, rules: &str) {
        let mut rest = rules;
        let mut last: Vec<Element> = Vec::new();
        while let Some(sign) = rest.chars().next() {
            if sign == '[' {
                let end = rest.find(']').unwrap_or(rest.len() - 1);
                match rest[1..end].split_once(' ') {
                    Some(("reorder", scripts)) => self.reorder(scripts),
                    Some(("caseFirst", "upper")) => self.upper_first = true,
                    Some(("alternate", "shifted")) => self.ignores_punctuation = true,
                    _ => {}
                }
                rest = &rest[end + 1..];
                continue;
            }
            let strength = rest.chars().take_while(|c| *c == '<').count();
            rest = &rest[strength.max(sign.len_utf8())..];
            let mut before = 0;
            for (prefix, level) in [("[before 1]", 1), ("[before 2]", 2)] {
                if let Some(after) = rest.strip_prefix(prefix) {
                    before = level;
                    rest = after;
                }
            }
            let end = rest.find(['&', '<', '=', '[']).unwrap_or(rest.len());
            let (text, extension) = rest[..end].split_once('/').unwrap_or((&rest[..end], ""));
            let text = text.replace("''", "'");
            rest = &rest[end..];
            // a star puts each character of a list after the one before
            if let Some(list) = text.strip_prefix('*') {
                for character in list.chars() {
                    self.place_after(&mut last, strength, &character.to_string(), extension);
                }
                continue;
            }
            if sign == '&' {
                last = self.elements(&text);
                match (last.last_mut(), before) {
                    (Some(element), 1) => {
                        element.primary = (element.primary - 1) / STEP * STEP + STEP / 2;
                    }
                    (Some(element), 2) => element.secondary -= 8,
                    _ => {}
                }
                continue;
            }
            self.place_after(&mut last, strength, &text, extension);
        }
    }

    fn place_after(&mut self, last: &mut [Element], strength: usize, text: &str, extension: &str) {
        let Some(element) = last.last_mut() else {
            return;
        };
        let upper = text.starts_with(char::is_uppercase);
        match strength {
            1 => {
                element.primary += 1;
                element.secondary = COMMON;
                element.tertiary = LOWER;
            }
            2 => {
                element.secondary += 1;
                element.tertiary = LOWER;
            }
            3 => element.tertiary = (element.tertiary & !UPPER) + 1,
            _ => {}
        }
        if upper {
            element.tertiary |= UPPER;
        }
        let mut elements = last.to_vec();
        elements.extend(self.elements(extension));
        let characters = decomposed(text);
        let Some((first, following)) = characters.split_first() else {
            return;
        };
        let entries = self.sequences.entry(*first).or_default();
        entries.retain(|(known, _)| known != following);
        entries.push((following.to_vec(), elements));
    }

    fn sequence(&self, first: char, rest: &[char]) -> Option<&[Element]> {
        [&self.sequences, &root().sequences]
            .into_iter()
            .filter_map(|sequences| sequences.get(&first))
            .find_map(|entries| entries.iter().find(|(known, _)| known == rest))
            .map(|(_, elements)| elements.as_slice())
    }

    fn longest(&self, first: char, following: &[char]) -> usize {
        [&self.sequences, &root().sequences]
            .into_iter()
            .filter_map(|sequences| sequences.get(&first))
            .flatten()
            .filter(|(rest, _)| following.starts_with(rest))
            .map(|(rest, _)| rest.len())
            .max()
            .unwrap_or(0)
    }

    fn elements(&self, text: &str) -> Vec<Element> {
        let mut characters = decomposed(text);
        let mut vowel = None;
        if self.japanese {
            for character in &mut characters {
                *character = hiragana(*character);
            }
        }
        let mut elements = Vec::with_capacity(characters.len());
        let mut index = 0;
        while index < characters.len() {
            let first = characters[index];
            if self.japanese {
                if let ('ー', Some(vowel)) = (first, vowel) {
                    let mut element = root().single[&vowel];
                    element.tertiary = 1;
                    elements.push(element);
                    index += 1;
                    continue;
                }
                if combining_class(first) == 0 {
                    vowel = vowel_of(first);
                }
            }
            let mut end = index + 1 + self.longest(first, &characters[index + 1..]);
            let mut rest = characters[index + 1..end].to_vec();
            // an accent further on still belongs to the letter when none of its own class
            // stands between
            let mut later = end;
            let mut blocked = 0;
            while let Some(&mark) = characters.get(later) {
                let class = combining_class(mark);
                if class == 0 {
                    break;
                }
                rest.push(mark);
                if class > blocked && self.sequence(first, &rest).is_some() {
                    characters.remove(later);
                    characters.insert(end, mark);
                    end += 1;
                } else {
                    rest.pop();
                    blocked = class;
                }
                later += 1;
            }
            match self.sequence(first, &rest) {
                Some(found) => elements.extend_from_slice(found),
                None => self.push_single(first, &mut elements),
            }
            index = end;
        }
        elements
    }

    fn push_single(&self, character: char, elements: &mut Vec<Element>) {
        let root = root();
        if let Some(element) = root.single.get(&character) {
            elements.push(*element);
            return;
        }
        let ideograph = root.radicals.get(&character).copied();
        let letter = |primary| Element {
            primary,
            secondary: COMMON,
            tertiary: if ideograph.is_some() { VARIANT } else { LOWER },
        };
        let character = ideograph.unwrap_or(character);
        if is_han(character) {
            let place = self.han.get(&character).copied().unwrap_or_else(|| {
                let code = character as u32;
                self.han.len() as u32
                    + if (0x4e00..0xa000).contains(&code) {
                        code - 0x4e00
                    } else if code < 0x4e00 {
                        code - 0x3400 + 0x5200
                    } else if code < 0x20000 {
                        code - 0xfa00 + 0x6bc0
                    } else {
                        // the planes beyond keep their order in the room that is left
                        (code - 0x20000).min(0x3_0000) / 0x10 + 0x6c00
                    }
            });
            elements.push(letter(HAN + place * STEP));
            return;
        }
        let compatible = normalize(character.encode_utf8(&mut [0; 4]), NormalizationForm::Nfkd);
        if compatible.chars().eq([character]) {
            if character > '\u{ffff}' && !character.is_control() {
                elements.push(letter(UNLISTED + character as u32 * STEP));
            }
            return;
        }
        elements.extend(self.elements(&compatible).into_iter().map(|mut element| {
            if element.tertiary == LOWER {
                element.tertiary = COMPATIBLE;
            }
            element
        }));
    }

    fn place(&self, primary: u32) -> u32 {
        let latin = root().ascii[usize::from(b'a')].primary;
        if self.moved.is_empty() || primary < latin {
            return primary;
        }
        let mut place = latin;
        for (first, end) in &self.moved {
            if (*first..*end).contains(&primary) {
                return place + (primary - first);
            }
            place += end - first;
        }
        primary
            + self
                .moved
                .iter()
                .filter(|(first, _)| *first > primary)
                .map(|(first, end)| end - first)
                .sum::<u32>()
    }

    // a run of digits becomes a place before every digit, how many there are and then each
    fn by_value(&self, text: &str) -> Vec<Element> {
        let zero = root().ascii[usize::from(b'0')].primary;
        let weight = |primary| Element {
            primary,
            secondary: COMMON,
            tertiary: LOWER,
        };
        let mut elements = Vec::with_capacity(text.len() + 2);
        let mut rest = text;
        while !rest.is_empty() {
            let digits = rest
                .find(|character| decimal_digit(character).is_none())
                .unwrap_or(rest.len());
            if digits > 0 {
                let number: Vec<u32> = rest[..digits]
                    .chars()
                    .filter_map(decimal_digit)
                    .skip_while(|digit| *digit == 0)
                    .collect();
                elements.push(weight(zero - STEP / 2));
                elements.push(weight(zero + number.len() as u32));
                elements.extend(number.iter().map(|digit| weight(zero + digit)));
                rest = &rest[digits..];
            }
            let words = rest
                .find(|character| decimal_digit(character).is_some())
                .unwrap_or(rest.len());
            elements.extend(self.elements(&rest[..words]));
            rest = &rest[words..];
        }
        elements
    }

    fn key(&self, text: &str, options: Comparison) -> Vec<Element> {
        let mut elements = if options.numeric {
            self.by_value(text)
        } else {
            self.elements(text)
        };
        if options.ignore_punctuation {
            let symbols = root().ascii[usize::from(b'`')].primary;
            let mut ignoring = false;
            elements.retain(|element| {
                if element.primary != 0 {
                    ignoring = element.primary < symbols;
                }
                !ignoring
            });
        }
        for element in &mut elements {
            element.primary = self.place(element.primary);
        }
        elements
    }

    pub(in crate::script) fn compare(
        &self,
        left: &str,
        right: &str,
        options: Comparison,
    ) -> Ordering {
        if left == right {
            return Ordering::Equal;
        }
        let (left, right) = if self.changes_ascii {
            (left, right)
        } else {
            without_shared_start(left, right, options.numeric)
        };
        let plain = !options.numeric && !options.ignore_punctuation;
        if plain
            && options.case_first == CaseFirst::Off
            && !self.changes_ascii
            && let Some(order) = compare_ascii(left, right, options.sensitivity)
        {
            return order;
        }
        let left = self.key(left, options);
        let right = self.key(right, options);
        let level = |key: fn(&Element) -> u32| {
            left.iter()
                .map(key)
                .filter(|weight| *weight != 0)
                .cmp(right.iter().map(key).filter(|weight| *weight != 0))
        };
        let case = || {
            let lower_first = options.case_first != CaseFirst::Upper;
            let own = |elements: &[Element]| {
                elements
                    .iter()
                    .filter(|element| element.primary != 0)
                    .map(|element| (element.tertiary & UPPER != 0) == lower_first)
                    .collect::<Vec<_>>()
            };
            own(&left).cmp(&own(&right))
        };
        let primary = level(|element| element.primary);
        let accents = || level(|element| u32::from(element.secondary));
        let forms = || level(|element| u32::from(element.tertiary));
        match options.sensitivity {
            Sensitivity::Base => primary,
            Sensitivity::Accent => primary.then_with(accents),
            Sensitivity::Case => primary.then_with(case),
            Sensitivity::Variant if options.case_first == CaseFirst::Off => {
                primary.then_with(accents).then_with(forms)
            }
            Sensitivity::Variant => primary.then_with(accents).then_with(case).then_with(forms),
        }
    }
}

// texts that start alike differ only from the last place where both go on with an ascii
// character, which nothing before it can join
fn without_shared_start<'a>(left: &'a str, right: &'a str, numeric: bool) -> (&'a str, &'a str) {
    let mut start = left
        .bytes()
        .zip(right.bytes())
        .take_while(|(left, right)| left == right)
        .count();
    let ascii = |text: &str, at: usize| text.as_bytes().get(at).is_none_or(u8::is_ascii);
    let splits_number = |at: usize| {
        numeric
            && left[..at]
                .chars()
                .next_back()
                .is_some_and(|character| decimal_digit(character).is_some())
    };
    while start > 0 && (!ascii(left, start) || !ascii(right, start) || splits_number(start)) {
        start -= 1;
    }
    (&left[start..], &right[start..])
}

// nothing when a character needs more than its own weight
fn compare_ascii(left: &str, right: &str, sensitivity: Sensitivity) -> Option<Ordering> {
    if !left.is_ascii() || !right.is_ascii() {
        return None;
    }
    let ascii = &root().ascii;
    let mut form = Ordering::Equal;
    let mut order = Ordering::Equal;
    let (left, right) = (left.as_bytes(), right.as_bytes());
    for (left, right) in left.iter().zip(right) {
        let (left, right) = (&ascii[usize::from(*left)], &ascii[usize::from(*right)]);
        if left.primary == 0 || right.primary == 0 {
            return None;
        }
        order = order.then(left.primary.cmp(&right.primary));
        if order != Ordering::Equal {
            break;
        }
        form = form.then(left.tertiary.cmp(&right.tertiary));
    }
    if order == Ordering::Equal {
        let shared = left.len().min(right.len());
        if left[shared..]
            .iter()
            .chain(&right[shared..])
            .any(|byte| ascii[usize::from(*byte)].primary == 0)
        {
            return None;
        }
        order = left.len().cmp(&right.len());
    }
    Some(match sensitivity {
        Sensitivity::Base | Sensitivity::Accent => order,
        Sensitivity::Case | Sensitivity::Variant => order.then(form),
    })
}

// the value of a digit in any script
pub(in crate::script) fn decimal_digit(character: char) -> Option<u32> {
    let after = DIGITS.partition_point(|zero| *zero <= character);
    let value = character as u32 - *DIGITS.get(after.checked_sub(1)?)? as u32;
    (value < 10).then_some(value)
}

fn language_of(locale: &str) -> &'static str {
    let mut parts = locale.split(['-', '_']);
    let language = parts.next().unwrap_or_default().to_ascii_lowercase();
    let has = |wanted: &str| {
        locale
            .split(['-', '_'])
            .skip(1)
            .any(|part| part.eq_ignore_ascii_case(wanted))
    };
    match language.as_str() {
        "zh" if ["hant", "tw", "hk", "mo"].into_iter().any(has) => "zh-Hant",
        "zh" => "zh",
        "ja" => "ja",
        "bs" => "hr",
        "sr" if has("latn") => "hr",
        "gl" => "es",
        "nb" | "nn" => "no",
        language => RULES
            .iter()
            .find(|(name, _)| *name == language)
            .map_or("", |(name, _)| name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_language_sorts_words_its_own_way() {
        for (locale, sorted) in [
            (
                "en",
                "_x -a $5 10 9 a-b ab Äpfel apple Eclair éclair œuvre resume résumé Strand strasse straße zebra",
            ),
            ("sv", "apa väg wok zebra ål Åsa ärlig öl"),
            ("da", "apa zebra æble øl Ål ål aarhus"),
            ("es", "llama luz na nz ña"),
            ("cs", "cukr čaj hora chata ihned"),
            ("tr", "cam çam ırmak ısı ilk iz"),
            ("hu", "cukor cz csak dz dzsem"),
            ("ja", "ABC さあば サーバー サイト 亜 漢字"),
            ("zh", "啊 北京 上海 中文 abc"),
            ("ru", "её ёлка ель жук zebra"),
            ("th", "กา เกม ขา แมว"),
            ("ar", "ألف باء تاء ياء zebra"),
            ("de", "Ärger Arm ärmer Zebra"),
        ] {
            let collation = Collation::of(locale);
            let mut words: Vec<&str> = sorted.split(' ').rev().collect();
            words.sort_by(|a, b| collation.compare(a, b, collation.defaults()));
            assert_eq!(words.join(" "), sorted, "{locale}");
        }
    }

    #[test]
    fn options_choose_which_differences_count() {
        let compare = |left, right, options| Collation::of("en").compare(left, right, options);
        let sensitive = |sensitivity| Comparison {
            sensitivity,
            ..Comparison::default()
        };
        for (sensitivity, accent, case) in [
            (Sensitivity::Base, 0, 0),
            (Sensitivity::Accent, -1, 0),
            (Sensitivity::Case, 0, -1),
            (Sensitivity::Variant, -1, -1),
        ] {
            assert_eq!(compare("a", "\u{e1}", sensitive(sensitivity)) as i8, accent);
            assert_eq!(compare("a", "A", sensitive(sensitivity)) as i8, case);
        }
        let numeric = Comparison {
            numeric: true,
            ..Comparison::default()
        };
        assert_eq!(compare("item10", "item9", numeric), Ordering::Greater);
        assert_eq!(compare("item010", "item10", numeric), Ordering::Equal);
        let ignoring = Comparison {
            ignore_punctuation: true,
            ..Comparison::default()
        };
        assert_eq!(compare("co-op", "coop", ignoring), Ordering::Equal);
        let upper = Comparison {
            case_first: CaseFirst::Upper,
            ..Comparison::default()
        };
        assert_eq!(compare("a", "A", upper), Ordering::Greater);
    }
}
