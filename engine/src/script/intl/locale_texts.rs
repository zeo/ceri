// the texts each locale writes numbers, units, lists, relative times and names with, read from
// the table tools/locale_texts.mjs makes, and time zones, from the one tools/zone_texts.mjs makes

use super::super::*;
use crate::inflate::zlib_decompress;
use std::sync::{LazyLock, Mutex, PoisonError};

static TEXTS: &[u8] = include_bytes!("locale_texts.bin");
static ZONES: &[u8] = include_bytes!("zone_texts.bin");

const FORMATS: usize = 0;
const NAMES: usize = 1;
const ZONE_NAMES: usize = 2;

const SEPARATOR: char = '\u{1f}';
pub(super) const COUNTS: [&str; 6] = ["zero", "one", "two", "few", "many", "other"];

type Rows = HashMap<&'static str, &'static str>;
// the tags a set of rows serves, the language's own first
type Sections = Vec<(Vec<&'static str>, Rows)>;

// a language with the packed streams a table has for it: its formats and its names, or its zones
type Packed = (&'static str, Vec<&'static [u8]>);

pub(super) fn speaks(language: &str) -> bool {
    INDEX[0].iter().any(|(known, _)| *known == language)
}

static INDEX: LazyLock<[Vec<Packed>; 2]> = LazyLock::new(|| [index(TEXTS), index(ZONES)]);

fn index(table: &'static [u8]) -> Vec<Packed> {
    let end = table.iter().position(|&byte| byte == b'\n').unwrap_or(0);
    let streams = &table[end + 1..];
    std::str::from_utf8(&table[..end])
        .unwrap_or_default()
        .split(';')
        .filter_map(|entry| {
            let (language, places) = entry.split_once(' ')?;
            let places: Vec<usize> = places.split(' ').flat_map(str::parse).collect();
            let streams = places
                .as_chunks::<2>()
                .0
                .iter()
                .filter_map(|place| streams.get(place[0]..place[0] + place[1]))
                .collect();
            Some((language, streams))
        })
        .collect()
}

// each stream is unpacked once and kept for the life of the process
static UNPACKED: Mutex<Vec<(&'static str, usize, &'static Sections)>> = Mutex::new(Vec::new());

fn unpack(stream: &[u8]) -> Sections {
    let text = zlib_decompress(stream, 1 << 22).unwrap_or_default();
    let text: &'static str = String::from_utf8(text).unwrap_or_default().leak();
    let mut sections = Sections::new();
    for line in text.lines() {
        if let Some(tags) = line.strip_prefix('@') {
            sections.push((tags.split(' ').collect(), Rows::default()));
        } else if let (Some((_, rows)), Some((key, value))) =
            (sections.last_mut(), line.split_once('\t'))
        {
            rows.insert(key, value);
        }
    }
    sections
}

fn sections(language: &str, kind: usize) -> Option<&'static Sections> {
    let mut unpacked = UNPACKED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, _, held)) = unpacked
        .iter()
        .find(|(name, held, _)| *held == kind && *name == language)
    {
        return Some(held);
    }
    let (table, stream) = if kind == ZONE_NAMES {
        (1, 0)
    } else {
        (0, kind)
    };
    let (name, streams) = INDEX[table].iter().find(|(name, _)| *name == language)?;
    let held: &'static Sections = Box::leak(Box::new(unpack(streams.get(stream)?)));
    unpacked.push((name, kind, held));
    Some(held)
}

// a locale's rows of one kind: its region's or script's where they differ, over its language's
#[derive(Clone, Copy)]
pub(in crate::script) struct Texts {
    regional: Option<&'static Rows>,
    own: Option<&'static Rows>,
}

impl Texts {
    pub(in crate::script) fn formats(locale: &str) -> Texts {
        Texts::of(locale, FORMATS)
    }

    pub(in crate::script) fn names(locale: &str) -> Texts {
        Texts::of(locale, NAMES)
    }

    pub(super) fn zones(locale: &str) -> Texts {
        Texts::of(locale, ZONE_NAMES)
    }

    // what no language changes about time zones
    pub(super) fn zone_places() -> Texts {
        Texts::of("zones", ZONE_NAMES)
    }

    fn of(locale: &str, kind: usize) -> Texts {
        let mut subtags = locale
            .split(['-', '_'])
            .take_while(|subtag| subtag.len() > 1);
        let language = subtags.next().unwrap_or("en").to_ascii_lowercase();
        let language = match language.as_str() {
            "iw" => "he",
            "in" => "id",
            "tl" => "fil",
            "mo" => "ro",
            other => other,
        };
        let Some(sections) = sections(language, kind).or_else(|| sections("en", kind)) else {
            return Texts {
                regional: None,
                own: None,
            };
        };
        let (mut script, mut region) = (None, None);
        for subtag in subtags {
            match subtag.len() {
                4 if subtag.bytes().all(|byte| byte.is_ascii_alphabetic()) => script = Some(subtag),
                2 | 3 => region = Some(subtag),
                _ => {}
            }
        }
        // a region alone implies a script, which must not win over the one asked for
        let several_scripts = matches!(language, "zh" | "sr" | "bs" | "uz" | "az" | "pa");
        let tags = [
            script
                .zip(region)
                .map(|(script, region)| format!("{language}-{script}-{region}")),
            script.map(|script| format!("{language}-{script}")),
            region
                .filter(|_| script.is_none() || !several_scripts)
                .map(|region| format!("{language}-{region}")),
        ];
        let regional = tags.iter().flatten().find_map(|tag| {
            sections
                .iter()
                .skip(1)
                .find(|(tags, _)| tags.iter().any(|held| held.eq_ignore_ascii_case(tag)))
        });
        Texts {
            regional: regional.map(|(_, rows)| rows),
            own: sections.first().map(|(_, rows)| rows),
        }
    }

    pub(in crate::script) fn get(&self, key: &str) -> Option<&'static str> {
        self.regional
            .and_then(|rows| rows.get(key))
            .or_else(|| self.own?.get(key))
            .copied()
            .filter(|text| !text.is_empty())
    }

    // the fields of a row, none for a row the locale lacks
    pub(in crate::script) fn fields(&self, key: &str) -> Vec<&'static str> {
        self.get(key)
            .map_or_else(Vec::new, |row| row.split(SEPARATOR).collect())
    }

    // which of COUNTS a number takes
    pub(super) fn count(&self, ordinal: bool, number: &Operands) -> usize {
        let rules = self
            .regional
            .and_then(|rows| rows.get(rules_key(ordinal)))
            .or_else(|| self.own?.get(rules_key(ordinal)))
            .copied()
            .unwrap_or_default();
        rules
            .split(SEPARATOR)
            .position(|rule| number.satisfies(rule))
            .unwrap_or(COUNTS.len() - 1)
    }

    // the counts the locale tells apart, as Intl.PluralRules lists them
    pub(super) fn counts(&self, ordinal: bool) -> Vec<&'static str> {
        let rules = self.fields(rules_key(ordinal));
        ["few", "many", "one", "two", "zero", "other"]
            .into_iter()
            .filter(|name| {
                *name == "other"
                    || COUNTS
                        .iter()
                        .position(|count| count == name)
                        .and_then(|index| rules.get(index))
                        .is_some_and(|rule| !rule.is_empty())
            })
            .collect()
    }
}

fn rules_key(ordinal: bool) -> &'static str {
    if ordinal { "ordinal" } else { "cardinal" }
}

// the form for a count out of six, an empty one standing for the last
pub(super) fn counted(forms: &[&'static str], count: usize) -> &'static str {
    forms
        .get(count)
        .filter(|form| !form.is_empty())
        .or(forms.last())
        .copied()
        .unwrap_or_default()
}

// what CLDR plural rules ask of a number as it is written
pub(super) struct Operands {
    n: f64,
    i: f64,
    v: f64,
    w: f64,
    f: f64,
    t: f64,
    e: f64,
}

impl Operands {
    // a number written with these digits times 10^power
    pub(super) fn written(integer: &str, fraction: &str, power: i32) -> Operands {
        let moved = usize::try_from(power).unwrap_or(0);
        let mut whole = integer.to_string();
        whole.extend(fraction.chars().chain(std::iter::repeat('0')).take(moved));
        let left = fraction.get(moved..).unwrap_or_default();
        let trimmed = left.trim_end_matches('0');
        let number = |text: &str| text.parse().unwrap_or(0.0);
        Operands {
            n: number(&format!("{whole}.{left}0")),
            i: number(&whole),
            v: left.len() as f64,
            w: trimmed.len() as f64,
            f: number(left),
            t: number(trimmed),
            e: moved as f64,
        }
    }

    fn satisfies(&self, rule: &str) -> bool {
        !rule.is_empty()
            && rule
                .split(" or ")
                .any(|either| either.split(" and ").all(|relation| self.holds(relation)))
    }

    // one relation such as n % 100 = 3..10,13
    fn holds(&self, relation: &str) -> bool {
        let (left, right, wanted) = match relation.split_once(" != ") {
            Some((left, right)) => (left, right, false),
            None => match relation.split_once(" = ") {
                Some((left, right)) => (left, right, true),
                None => return false,
            },
        };
        let (operand, modulus) = match left.split_once(" % ") {
            Some((operand, modulus)) => (operand, modulus.trim().parse::<f64>().ok()),
            None => (left, None),
        };
        let value = match operand.trim() {
            "n" => self.n,
            "i" => self.i,
            "v" => self.v,
            "w" => self.w,
            "f" => self.f,
            "t" => self.t,
            _ => self.e,
        };
        let value = modulus.map_or(value, |modulus| value % modulus);
        let among = right.trim().split(',').any(|range| {
            let (low, high) = range.split_once("..").unwrap_or((range, range));
            let bound = |text: &str| text.trim().parse().unwrap_or(f64::NAN);
            value.fract() == 0.0 && (bound(low)..=bound(high)).contains(&value)
        });
        among == wanted
    }
}
