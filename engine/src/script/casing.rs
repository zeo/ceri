// the upper and lower case of languages with rules of their own, as ICU writes them; the rest
// follow the plain unicode mappings

use super::pattern_binary::binary_property;
use crate::unicode::{NormalizationForm, combining_class, normalize};

const DOT_ABOVE: char = '\u{307}';

fn has(property: &str, character: char) -> bool {
    let ranges = binary_property(property).unwrap_or_default();
    let point = u32::from(character);
    let index = ranges.partition_point(|&(_, end)| end < point);
    ranges.get(index).is_some_and(|&(start, _)| start <= point)
}

// the marks up to the next character that starts afresh or sits above as well
fn mark_above(rest: &[char]) -> Option<usize> {
    let at = rest
        .iter()
        .position(|&mark| matches!(combining_class(mark), 0 | 230))?;
    (combining_class(rest[at]) == 230).then_some(at)
}

pub(super) fn lower(text: &str, language: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut dropped = None;
    for (index, &character) in characters.iter().enumerate() {
        if dropped == Some(index) {
            continue;
        }
        let rest = &characters[index + 1..];
        match (language, character) {
            ("tr" | "az", 'İ') => out.push('i'),
            ("tr" | "az", 'I') => match mark_above(rest) {
                Some(at) if rest[at] == DOT_ABOVE => {
                    dropped = Some(index + 1 + at);
                    out.push('i');
                }
                _ => out.push('ı'),
            },
            ("lt", 'I' | 'J' | 'Į') if mark_above(rest).is_some() => {
                out.push(character);
                out.push(DOT_ABOVE);
            }
            ("lt", 'Ì') => out.push_str("i\u{307}\u{300}"),
            ("lt", 'Í') => out.push_str("i\u{307}\u{301}"),
            ("lt", 'Ĩ') => out.push_str("i\u{307}\u{303}"),
            _ => out.push(character),
        }
    }
    out.to_lowercase()
}

pub(super) fn upper(text: &str, language: &str) -> String {
    match language {
        "tr" | "az" => text.replace('i', "İ").to_uppercase(),
        "lt" => {
            let mut soft = false;
            let kept = text.chars().filter(|&character| {
                if soft && character == DOT_ABOVE {
                    soft = false;
                    return false;
                }
                if matches!(combining_class(character), 0 | 230) {
                    soft = has("Soft_Dotted", character);
                }
                true
            });
            kept.collect::<String>().to_uppercase()
        }
        "el" => greek_upper(text),
        _ => text.to_uppercase(),
    }
}

// what a greek letter carries besides itself
#[derive(Default)]
struct Marks {
    accent: bool,
    // a dialytika that was part of the letter, or one written after it
    dialytika: bool,
    dialytika_after: bool,
    iotas: usize,
}

impl Marks {
    fn add(&mut self, mark: char, within: bool) -> bool {
        match mark {
            '\u{300}' | '\u{301}' | '\u{342}' | '\u{302}' | '\u{303}' | '\u{311}' => {
                self.accent = true;
            }
            '\u{308}' if within => self.dialytika = true,
            '\u{308}' => self.dialytika_after = true,
            '\u{344}' => {
                self.accent = true;
                self.dialytika_after = true;
            }
            '\u{345}' => self.iotas += 1,
            '\u{304}' | '\u{306}' | '\u{313}' | '\u{314}' | '\u{343}' => {}
            _ => return false,
        }
        true
    }
}

fn greek_letter(character: char) -> Option<(char, Marks)> {
    if !matches!(character, '\u{370}'..='\u{3e1}' | '\u{3f0}'..='\u{3ff}' | '\u{1f00}'..='\u{1fff}' | '\u{2126}')
    {
        return None;
    }
    let whole = normalize(character.encode_utf8(&mut [0; 4]), NormalizationForm::Nfd);
    let mut parts = whole.chars();
    let letter = parts.next()?.to_uppercase().next()?;
    if !matches!(letter, '\u{370}'..='\u{3ff}') || !letter.is_alphabetic() {
        return None;
    }
    let mut marks = Marks::default();
    for mark in parts {
        marks.add(mark, true);
    }
    Some((letter, marks))
}

// greek capitals lose their accents, except on the word for or, and a vowel that followed an
// accented one takes the dialytika that keeps the two apart
fn greek_upper(text: &str) -> String {
    #[derive(Clone, Copy, PartialEq)]
    enum Before {
        Other,
        Accented,
        AccentedAfter,
    }
    let characters: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let (mut before, mut in_word) = (Before::Other, false);
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        index += 1;
        let was_in_word = in_word;
        in_word = if has("Case_Ignorable", character) {
            in_word
        } else {
            has("Cased", character)
        };
        let previous = std::mem::replace(&mut before, Before::Other);
        let Some((letter, mut marks)) = greek_letter(character) else {
            out.extend(character.to_uppercase());
            continue;
        };
        if matches!(letter, 'Ι' | 'Υ') {
            marks.dialytika |= previous == Before::Accented;
            marks.dialytika_after |= previous == Before::AccentedAfter;
        }
        let accented = marks.accent;
        while characters
            .get(index)
            .is_some_and(|&mark| marks.add(mark, false))
        {
            index += 1;
        }
        let vowel = matches!(letter, 'Α' | 'Ε' | 'Η' | 'Ι' | 'Ο' | 'Υ' | 'Ω');
        if vowel && marks.accent && !marks.dialytika {
            before = if accented {
                Before::Accented
            } else {
                Before::AccentedAfter
            };
        }
        let alone = || {
            let next = characters[index..]
                .iter()
                .find(|&&next| !has("Case_Ignorable", next));
            !was_in_word && !next.is_some_and(|&next| has("Cased", next))
        };
        if letter == 'Η' && marks.accent && marks.iotas == 0 && alone() {
            out.push(if accented { 'Ή' } else { letter });
            if marks.dialytika || marks.dialytika_after {
                out.push('\u{308}');
            }
            if !accented {
                out.push('\u{301}');
            }
        } else if marks.dialytika && matches!(letter, 'Ι' | 'Υ') {
            out.push(if letter == 'Ι' { 'Ϊ' } else { 'Ϋ' });
        } else {
            out.push(letter);
            if marks.dialytika || marks.dialytika_after {
                out.push('\u{308}');
            }
        }
        out.extend(std::iter::repeat_n('Ι', marks.iotas));
    }
    out
}
