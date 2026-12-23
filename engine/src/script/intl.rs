// Intl: number, date, plural, relative-time and list formatting and collation

use super::locale::LocaleTag;
use super::numbers::{round_digits, shortest_digits};
use super::object::{JsObject, ObjectClass, new_object};
use super::operations::{Hint, is_primitive};
use super::strings::is_js_whitespace;
use super::*;
use std::cmp::Ordering;

mod collation;
mod collation_data;
mod date_patterns;
mod date_patterns_data;
mod locale_texts;
mod number_format;
mod zone_names;

pub(super) use date_patterns::Calendar;
use date_patterns::CalendarDay;
pub(super) use locale_texts::Texts;
use locale_texts::speaks;
use number_format::{
    currency_digits, format_number_parts, format_number_range_parts, numbering_system,
    plural_category, plural_range,
};

pub(super) use collation::{CaseFirst, Collation, Comparison, Sensitivity, decimal_digit};
pub(super) use number_format::{Amount, default_numbering, numbering_systems};

// the decimal separator a locale writes with the digits it uses by itself
pub(super) fn decimal_separator(locale: &str) -> &'static str {
    let texts = Texts::formats(locale);
    let separator = texts.fields("symbols").first().copied();
    separator.unwrap_or(".")
}

#[derive(Clone, Debug)]
pub(super) enum NumberStyle {
    Decimal,
    Percent,
    Currency(String),
    // a sanctioned unit or two joined by -per-, and short, long or narrow
    Unit(String, &'static str),
}

// the units ECMA-402 sanctions
pub(super) const UNITS: [&str; 45] = [
    "acre",
    "bit",
    "byte",
    "celsius",
    "centimeter",
    "day",
    "degree",
    "fahrenheit",
    "fluid-ounce",
    "foot",
    "gallon",
    "gigabit",
    "gigabyte",
    "gram",
    "hectare",
    "hour",
    "inch",
    "kilobit",
    "kilobyte",
    "kilogram",
    "kilometer",
    "liter",
    "megabit",
    "megabyte",
    "meter",
    "microsecond",
    "mile",
    "mile-scandinavian",
    "milliliter",
    "millimeter",
    "millisecond",
    "minute",
    "month",
    "nanosecond",
    "ounce",
    "percent",
    "petabyte",
    "pound",
    "second",
    "stone",
    "terabit",
    "terabyte",
    "week",
    "yard",
    "year",
];

fn is_sanctioned_unit(unit: &str) -> bool {
    UNITS.contains(&unit)
        || unit
            .split_once("-per-")
            .is_some_and(|(over, under)| UNITS.contains(&over) && UNITS.contains(&under))
}

#[derive(Clone, Debug)]
pub(super) struct NumberOptions {
    locale: String,
    style: NumberStyle,
    minimum_fraction: usize,
    maximum_fraction: usize,
    minimum_integer: usize,
    numbering: &'static str,
    // auto, always, min2 or false
    grouping: &'static str,
    significant: Option<(usize, usize)>,
    priority: &'static str,
    // Some(true) for long compact names, Some(false) for short ones
    compact: Option<bool>,
    // the power an exponent steps by: 1 for scientific notation, 3 for engineering
    exponent_step: Option<i32>,
    sign: &'static str,
    rounding: &'static str,
    increment: u32,
    // trailingZeroDisplay: stripIfInteger
    strip_integer_zeros: bool,
    // currencySign: accounting, negatives in parentheses where the locale writes them so
    accounting: bool,
    currency_display: &'static str,
}

// one amount of a duration, cut off rather than rounded: named by its unit, or bare on a clock
pub(super) fn duration_number(
    locale: &str,
    numbering: &'static str,
    unit: Option<(&str, &'static str)>,
    minimum_integer: usize,
    (minimum_fraction, maximum_fraction): (usize, usize),
    signed: bool,
    value: f64,
) -> Vec<(&'static str, String)> {
    let options = NumberOptions {
        locale: locale.to_string(),
        grouping: if unit.is_some() { "auto" } else { "false" },
        style: unit.map_or(NumberStyle::Decimal, |(unit, display)| {
            NumberStyle::Unit(unit.to_string(), display)
        }),
        minimum_fraction,
        maximum_fraction,
        minimum_integer,
        numbering,
        significant: None,
        priority: "auto",
        compact: None,
        exponent_step: None,
        sign: if signed { "auto" } else { "never" },
        rounding: "trunc",
        increment: 1,
        strip_integer_zeros: false,
        accounting: false,
        currency_display: "symbol",
    };
    format_number_parts(&options, value)
}

// an offset zone as +hh:mm, from +hh, +hhmm or +hh:mm
fn offset_zone(text: &str) -> Option<String> {
    let sign = text
        .chars()
        .next()
        .filter(|sign| matches!(sign, '+' | '-'))?;
    let digits: String = text[1..].chars().filter(|&found| found != ':').collect();
    let valid_colon = !text.contains(':') || text.len() == 6 && &text[3..4] == ":";
    if !valid_colon || !digits.chars().all(|found| found.is_ascii_digit()) {
        return None;
    }
    let (hours, minutes) = match digits.len() {
        2 => (&digits[..2], "00"),
        4 => (&digits[..2], &digits[2..]),
        _ => return None,
    };
    (hours < "24" && minutes < "60").then(|| format!("{sign}{hours}:{minutes}"))
}

// zones whose IANA name changed while CLDR, and so Chrome's resolved options, keep the old one
const CLDR_ZONE_NAMES: &[(&str, &str)] = &[
    ("Africa/Asmara", "Africa/Asmera"),
    ("America/Argentina/Buenos_Aires", "America/Buenos_Aires"),
    ("America/Argentina/Catamarca", "America/Catamarca"),
    ("America/Atikokan", "America/Coral_Harbour"),
    ("America/Argentina/Cordoba", "America/Cordoba"),
    ("America/Nuuk", "America/Godthab"),
    ("America/Indiana/Indianapolis", "America/Indianapolis"),
    ("America/Argentina/Jujuy", "America/Jujuy"),
    ("America/Kentucky/Louisville", "America/Louisville"),
    ("America/Argentina/Mendoza", "America/Mendoza"),
    ("Asia/Kolkata", "Asia/Calcutta"),
    ("Asia/Kathmandu", "Asia/Katmandu"),
    ("Asia/Yangon", "Asia/Rangoon"),
    ("Asia/Ho_Chi_Minh", "Asia/Saigon"),
    ("Atlantic/Faroe", "Atlantic/Faeroe"),
    ("Europe/Kyiv", "Europe/Kiev"),
    ("Pacific/Kanton", "Pacific/Enderbury"),
    ("Pacific/Pohnpei", "Pacific/Ponape"),
    ("Pacific/Chuuk", "Pacific/Truk"),
];

// links of the IANA database that CLDR counts as zones of their own
const CLDR_ZONES: &[&str] = &[
    "America/Kralendijk",
    "America/Lower_Princes",
    "America/Marigot",
    "America/St_Barthelemy",
    "Arctic/Longyearbyen",
    "Europe/Bratislava",
    "Europe/Busingen",
    "Europe/Mariehamn",
    "Europe/Podgorica",
    "Europe/San_Marino",
    "Europe/Vatican",
    "CST6CDT",
    "EST5EDT",
    "MST7MDT",
    "PST8PDT",
];

// a time zone as a formatter resolves it: UTC for its aliases, a link by the zone it names,
// in CLDR's spelling
pub(super) fn canonical_zone(zone: &str) -> Option<String> {
    if let Some(offset) = offset_zone(zone) {
        return Some(offset);
    }
    if zone.eq_ignore_ascii_case("Atlantic/Jan_Mayen") {
        return Some("Arctic/Longyearbyen".to_string());
    }
    if let Some(kept) = CLDR_ZONES
        .iter()
        .find(|kept| kept.eq_ignore_ascii_case(zone))
    {
        return Some(kept.to_string());
    }
    let primary = super::tz::primary(zone).filter(|name| *name != "Factory")?;
    Some(match primary {
        "Etc/UTC" | "Etc/GMT" | "Etc/UCT" | "Etc/Universal" | "Etc/Zulu" | "Etc/Greenwich" => {
            "UTC".to_string()
        }
        _ if zone.eq_ignore_ascii_case("utc") || zone.eq_ignore_ascii_case("gmt") => {
            "UTC".to_string()
        }
        other => CLDR_ZONE_NAMES
            .iter()
            .find(|(iana, _)| *iana == other)
            .map_or(other, |(_, cldr)| cldr)
            .to_string(),
    })
}

// the zones of a place, by the names formatters resolve them to
pub(super) fn supported_zones() -> Vec<String> {
    let mut zones: Vec<String> = super::tz::zones()
        .into_iter()
        .chain(CLDR_ZONES.iter().copied())
        .filter(|zone| zone.contains('/') && !zone.starts_with("Etc/"))
        .filter_map(canonical_zone)
        .collect();
    zones.sort();
    zones.dedup();
    zones
}

impl ScriptRuntime {
    // the embedder's zone as an identifier a page can hand back as a timeZone option: its
    // name where that is a zone's, and its offset from UTC now where it is a display name
    pub(super) fn host_zone_identifier(&self) -> String {
        let now = self.now_milliseconds();
        let named = self.time_zone.name(now);
        let named = named.and_then(|name| canonical_zone(&name));
        named.unwrap_or_else(|| match self.time_zone.offset_minutes(now) {
            0 => "UTC".to_string(),
            minutes => format!(
                "{}{:02}:{:02}",
                if minutes < 0 { '-' } else { '+' },
                minutes.abs() / 60,
                minutes.abs() % 60
            ),
        })
    }
}

// what a date's own text calls the embedder's zone: its english name where the embedder names it
// by identifier, and otherwise the embedder's name
pub(super) fn date_zone_name(name: String, time: f64) -> String {
    let seconds = (time / 1000.0).floor() as i64;
    canonical_zone(&name)
        .and_then(|zone| zone_names::zone_name("en-US", &zone, seconds, true, false))
        .unwrap_or(name)
}

// a canonical zone's offset from UTC, in seconds, at a time value
pub(super) fn zone_offset(zone: &str, time: f64) -> i32 {
    if let Some(sign) = zone.strip_prefix(['+', '-']).map(|_| zone.starts_with('-')) {
        let hours: i32 = zone[1..3].parse().unwrap_or(0);
        let minutes: i32 = zone[4..6].parse().unwrap_or(0);
        let offset = hours * 3600 + minutes * 60;
        return if sign { -offset } else { offset };
    }
    super::tz::lookup(zone).map_or(0, |(_, found)| found.offset((time / 1000.0).floor() as i64))
}

// whether text has the form of a unicode extension's type, as numberingSystem and calendar take
fn is_type_name(text: &str) -> bool {
    text.split('-').all(|part| {
        (3..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

#[derive(Clone, Debug, Default)]
pub(super) struct DateOptions {
    locale: String,
    // empty for the digits the locale uses by itself
    numbering: &'static str,
    pub(super) date_style: Option<String>,
    pub(super) time_style: Option<String>,
    calendar: Calendar,
    weekday: Option<String>,
    era: Option<String>,
    year: Option<String>,
    month: Option<String>,
    day: Option<String>,
    day_period: Option<String>,
    hour: Option<String>,
    minute: Option<String>,
    second: Option<String>,
    hour12: Option<bool>,
    hour_cycle: Option<String>,
    time_zone_name: Option<String>,
    fractional: Option<u8>,
    // the zone asked for, as an IANA identifier or a +hh:mm offset; none for the host's own
    zone: Option<String>,
}

impl DateOptions {
    pub(super) fn has_date(&self) -> bool {
        self.weekday.is_some() || self.year.is_some() || self.month.is_some() || self.day.is_some()
    }

    pub(super) fn has_time(&self) -> bool {
        self.day_period.is_some()
            || self.hour.is_some()
            || self.minute.is_some()
            || self.second.is_some()
            || self.fractional.is_some()
    }

    // the date and time shown where the options asked for neither of what is wanted
    pub(super) fn fill_defaults(&mut self, date: bool, time: bool) {
        if self.date_style.is_some() || self.time_style.is_some() {
            return;
        }
        if date {
            self.year = Some("numeric".to_string());
            self.month = Some("numeric".to_string());
            self.day = Some("numeric".to_string());
        }
        if time {
            self.hour = Some("numeric".to_string());
            self.minute = Some("numeric".to_string());
            self.second = Some("numeric".to_string());
        }
    }
}

pub(super) struct CollatorOptions {
    locale: String,
    usage: &'static str,
    collation: Arc<Collation>,
    comparison: Comparison,
}

impl std::fmt::Debug for CollatorOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.locale)
    }
}

#[derive(Clone, Debug)]
pub(super) struct PluralOptions {
    number: NumberOptions,
    ordinal: bool,
}

#[derive(Clone, Debug)]
pub(super) struct RelativeOptions {
    number: NumberOptions,
    style: &'static str,
    auto: bool,
}

#[derive(Clone, Debug)]
pub(super) struct ListOptions {
    locale: String,
    // conjunction, disjunction or unit
    kind: String,
    // long, short or narrow
    style: String,
}

// spanish says e and u for y and o before the same sound, and hebrew sets its and off from a
// word in other letters
fn fitted_joint(joint: &'static str, language: &str, next: &str) -> &'static str {
    let next = next.to_lowercase();
    let opens = |starts: &[&str]| starts.iter().any(|start| next.starts_with(start));
    match (language, joint) {
        ("es", " y ") if opens(&["i", "hi"]) && !opens(&["hia", "hie"]) => " e ",
        ("es", " o ") if opens(&["o", "ho", "8"]) || next == "11" => " u ",
        ("he", " \u{5d5}") if !opens_in_hebrew(&next) => " \u{5d5}-",
        _ => joint,
    }
}

fn opens_in_hebrew(text: &str) -> bool {
    let first = text.chars().next();
    first.is_some_and(|first| matches!(first, '\u{591}'..='\u{5f4}' | '\u{fb1d}'..='\u{fb4f}'))
}

// the list as pieces of text: each item and the joints between them
pub(super) fn list_parts(
    locale: &str,
    kind: &str,
    style: &str,
    items: &[String],
) -> Vec<(&'static str, String)> {
    let joints = Texts::formats(locale).fields(&format!("list:{kind}:{style}"));
    let joint = |index: usize| joints.get(index).copied().unwrap_or_default();
    let language = locale.split(['-', '_']).next().unwrap_or_default();
    let mut parts = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            let between = match (items.len(), index) {
                (2, _) => joint(0),
                (length, _) if index == length - 1 => joint(3),
                (_, 1) => joint(1),
                _ => joint(2),
            };
            let between = fitted_joint(between, language, item);
            if !between.is_empty() {
                parts.push(("literal", between.to_string()));
            }
        }
        parts.push(("element", item.clone()));
    }
    let closing = match items.len() {
        0 | 1 => "",
        2 => joint(4),
        _ => joint(5),
    };
    if !closing.is_empty() {
        parts.push(("literal", closing.to_string()));
    }
    parts
}

#[derive(Clone, Debug)]
pub(super) enum IntlMethod {
    NumberFormatConstructor,
    DateTimeFormatConstructor,
    CollatorConstructor,
    PluralRulesConstructor,
    RelativeTimeFormatConstructor,
    ListFormatConstructor,
    ListFormat,
    ListFormatToParts,
    FormatDateToParts,
    FormatNumberToParts,
    FormatNumberRange,
    FormatNumberRangeToParts,
    FormatDateRange,
    FormatDateRangeToParts,
    GetCanonicalLocales,
    SupportedLocalesOf(&'static str),
    // getters that hand back a bound format or compare function
    FormatGetter,
    CompareGetter,
    Select,
    SelectRange,
    RelativeFormat,
    RelativeFormatToParts,
    ResolvedOptions,
    FormatNumber(Rc<NumberOptions>),
    FormatDate(Rc<DateOptions>),
    Compare(Rc<CollatorOptions>),
}

pub(super) enum IntlState {
    Number(Rc<NumberOptions>),
    Date(Rc<DateOptions>),
    Collator(Rc<CollatorOptions>),
    Plural(Rc<PluralOptions>),
    Relative(Rc<RelativeOptions>),
    List(Rc<ListOptions>),
}

// whether what is dropped lifts the number, half saying how it compares with half a step
fn rounds_up((mode, negative): (&str, bool), inexact: bool, half: Ordering, odd: bool) -> bool {
    let tie = half == Ordering::Equal;
    match mode {
        "ceil" => inexact && !negative,
        "floor" => inexact && negative,
        "expand" => inexact,
        "trunc" => false,
        "halfCeil" => half.is_gt() || (tie && !negative),
        "halfFloor" => half.is_gt() || (tie && negative),
        "halfTrunc" => half.is_gt(),
        "halfEven" => half.is_gt() || (tie && odd),
        _ => half.is_ge(),
    }
}

// the digits rounded to a multiple of increment * 10^position, and their exponent
fn round_to_increment(
    digits: &[u8],
    exponent: i32,
    position: i32,
    increment: u32,
    how: (&str, bool),
) -> (Vec<u8>, i32) {
    let count = exponent - position + 1;
    let digit = |index: i32| {
        let index = usize::try_from(index).ok();
        u32::from(
            index
                .and_then(|index| digits.get(index))
                .copied()
                .unwrap_or(0),
        )
    };
    let mut left = 0;
    let mut steps: Vec<u32> = (0..count.max(0))
        .map(|index| {
            left = left * 10 + digit(index);
            let step = left / increment;
            left %= increment;
            step
        })
        .collect();
    let dropped = digits.get(count.max(0) as usize..).unwrap_or_default();
    let tail = dropped.iter().any(|&digit| digit != 0);
    let next = digit(count);
    let later = dropped.iter().skip(1).any(|&digit| digit != 0);
    let beyond = later || !matches!(next, 0 | 5);
    let half = (left * 2 + next / 5)
        .cmp(&increment)
        .then(beyond.cmp(&false));
    let odd = steps.last().is_some_and(|step| step % 2 == 1);
    let mut carry = 0;
    if rounds_up(how, left != 0 || tail, half, odd) {
        match steps.last_mut() {
            Some(step) => *step += 1,
            None => steps.push(1),
        }
    }
    let mut out = Vec::with_capacity(steps.len() + 4);
    for step in steps.iter().rev() {
        carry += step * increment;
        out.push((carry % 10) as u8);
        carry /= 10;
    }
    while carry > 0 {
        out.push((carry % 10) as u8);
        carry /= 10;
    }
    if out.is_empty() {
        out.push(0);
    }
    out.reverse();
    let exponent = position + out.len() as i32 - 1;
    (out, exponent)
}

// the first count digits, the rest rounded off by an ECMA-402 rounding mode for a number of
// that sign
fn round_digits_by(
    digits: &[u8],
    exponent: i32,
    count: usize,
    mode: &str,
    negative: bool,
) -> (Vec<u8>, i32) {
    let dropped = digits.get(count..).unwrap_or_default();
    let first = dropped.first().copied().unwrap_or(0);
    let rest = dropped.iter().skip(1).any(|&digit| digit != 0);
    let inexact = first != 0 || rest;
    let half = first.cmp(&5).then(rest.cmp(&false));
    let last_odd = count
        .checked_sub(1)
        .and_then(|index| digits.get(index))
        .is_some_and(|digit| digit % 2 == 1);
    let up = rounds_up((mode, negative), inexact, half, last_odd);
    // round_digits rounds up from a dropped five, so the decision is handed to it as a digit
    let mut decided: Vec<u8> = digits.iter().copied().take(count).collect();
    decided.resize(count, 0);
    decided.push(if up { 9 } else { 0 });
    round_digits(&decided, exponent, count)
}

// the digits rounded at 10^position by the rounding mode, as integer and fraction text, trailing
// fraction zeros dropped down to keep of them
fn decimal_at(
    digits: &[u8],
    exponent: i32,
    position: i32,
    keep: usize,
    (mode, negative): (&str, bool),
    increment: u32,
) -> (String, String) {
    let (digits, exponent) = match usize::try_from(exponent - position + 1) {
        _ if increment != 1 => {
            round_to_increment(digits, exponent, position, increment, (mode, negative))
        }
        Ok(count) => round_digits_by(digits, exponent, count, mode, negative),
        // the whole number lies below the rounding position, so only a directed mode lifts it
        Err(_)
            if digits.iter().any(|&digit| digit != 0)
                && match mode {
                    "ceil" => !negative,
                    "floor" => negative,
                    _ => mode == "expand",
                } =>
        {
            (vec![1], position)
        }
        Err(_) => (vec![0], position),
    };
    let digit = |power: i32| {
        let index = usize::try_from(exponent - power).ok();
        char::from(
            b'0' + index
                .and_then(|index| digits.get(index))
                .copied()
                .unwrap_or(0),
        )
    };
    let integer: String = (0..=exponent.max(0)).rev().map(digit).collect();
    let integer = match integer.trim_start_matches('0') {
        "" => "0".to_string(),
        integer => integer.to_string(),
    };
    let mut fraction: String = (position..0).rev().map(digit).collect();
    while fraction.len() > keep && fraction.ends_with('0') {
        fraction.pop();
    }
    (integer, fraction)
}

// the value as ECMA-402 rounds it, by fraction digits, significant digits or the more or less
// precise of the two
fn rounded(
    options: &NumberOptions,
    digits: &[u8],
    exponent: i32,
    negative: bool,
) -> (String, String) {
    let how = (options.rounding, negative);
    let fixed_position = -(options.maximum_fraction as i32);
    let fixed = || {
        decimal_at(
            digits,
            exponent,
            fixed_position,
            options.minimum_fraction,
            how,
            options.increment,
        )
    };
    let Some((minimum, maximum)) = options.significant else {
        return fixed();
    };
    let (digits, exponent) = round_digits_by(digits, exponent, maximum, options.rounding, negative);
    let position = exponent - maximum as i32 + 1;
    let keep = usize::try_from(minimum as i32 - 1 - exponent).unwrap_or(0);
    let significant = || decimal_at(&digits, exponent, position, keep, how, 1);
    match options.priority {
        "morePrecision" if position > fixed_position => fixed(),
        "lessPrecision" if position <= fixed_position => fixed(),
        _ => significant(),
    }
}

pub(super) fn format_number(options: &NumberOptions, value: impl Into<Amount>) -> String {
    let mut text = String::new();
    for (_, part) in format_number_parts(options, value) {
        text.push_str(&part);
    }
    text
}

// a value said relative to now, as parts whose flag marks the number; none for an unknown unit
fn relative_parts(
    options: &RelativeOptions,
    value: f64,
    unit: &str,
) -> Option<Vec<(&'static str, String, bool)>> {
    let unit = unit.strip_suffix('s').unwrap_or(unit);
    if !matches!(
        unit,
        "second" | "minute" | "hour" | "day" | "week" | "month" | "quarter" | "year"
    ) {
        return None;
    }
    let texts = Texts::formats(&options.number.locale);
    let style = options.style;
    if options.auto && value.fract() == 0.0 && (-2.0..=2.0).contains(&value) {
        let phrases = texts.fields(&format!("phrases:{style}:{unit}"));
        let phrase = phrases.get((value + 2.0) as usize);
        if let Some(phrase) = phrase.filter(|phrase| !phrase.is_empty()) {
            return Some(vec![("literal", (*phrase).to_string(), false)]);
        }
    }
    let forms = texts.fields(&format!("relative:{style}:{unit}"));
    let side = if value.is_sign_negative() {
        forms.get(..6)
    } else {
        forms.get(6..)
    }?;
    let category = plural_category(&options.number, false, value.abs());
    let count = locale_texts::COUNTS
        .iter()
        .position(|name| *name == category)?;
    let pattern = locale_texts::counted(side, count);
    let Some((before, after)) = pattern.split_once("{0}") else {
        return Some(vec![("literal", pattern.to_string(), false)]);
    };
    let mut parts = Vec::new();
    if !before.is_empty() {
        parts.push(("literal", before.to_string(), false));
    }
    parts.extend(
        format_number_parts(&options.number, value.abs())
            .into_iter()
            .map(|(kind, text)| (kind, text, true)),
    );
    if !after.is_empty() {
        parts.push(("literal", after.to_string(), false));
    }
    Some(parts)
}

fn argument(arguments: &[Value], index: usize) -> Value {
    arguments.get(index).cloned().unwrap_or(Value::Undefined)
}

impl ScriptRuntime {
    pub(super) fn locale_argument(&mut self, value: &Value) -> Result<String, ScriptError> {
        let locales = self.canonical_locales(value)?;
        let known = locales.iter().find(|tag| speaks(&tag.language));
        Ok(known.map_or_else(|| self.locale.clone(), LocaleTag::tag))
    }

    pub(super) fn canonical_locales(
        &mut self,
        value: &Value,
    ) -> Result<Vec<LocaleTag>, ScriptError> {
        let mut locales = Vec::new();
        match value {
            Value::Undefined => {}
            Value::Null => {
                return Err(self.type_error("Cannot convert undefined or null to object"));
            }
            Value::String(text) => locales.push(self.parse_locale(text)?),
            value if is_primitive(value) => {}
            value => {
                if let Some(tag) = Self::locale_tag(value) {
                    return Ok(vec![(*tag).clone()]);
                }
                let length = self.get_property(value, "length")?;
                let length = self.coerce_number(length)?;
                let mut index = 0;
                while f64::from(index) < length {
                    let key = index.to_string();
                    index += 1;
                    if !self.has_property(value, &key)? {
                        continue;
                    }
                    let element = self.get_property(value, &key)?;
                    let tag = match Self::locale_tag(&element) {
                        Some(tag) => (*tag).clone(),
                        None if is_primitive(&element) && !matches!(element, Value::String(_)) => {
                            return Err(self.type_error("Language ID should be string or object."));
                        }
                        None => {
                            let text = self.coerce_string(element)?;
                            self.parse_locale(&text)?
                        }
                    };
                    if !locales.contains(&tag) {
                        locales.push(tag);
                    }
                }
            }
        }
        Ok(locales)
    }

    fn parse_locale(&mut self, text: &str) -> Result<LocaleTag, ScriptError> {
        LocaleTag::parse(text).ok_or_else(|| self.invalid_locale())
    }

    pub(super) fn collation(&self) -> &Collation {
        self.collation.get_or_init(|| Collation::of(&self.locale))
    }

    fn collator_choice(
        &mut self,
        options: &Value,
        key: &str,
        allowed: &[&'static str],
    ) -> Result<Option<&'static str>, ScriptError> {
        let Some(text) = self.option_text(options, key)? else {
            return Ok(None);
        };
        match allowed.iter().find(|choice| **choice == text) {
            Some(choice) => Ok(Some(choice)),
            None => Err(self.range_error(format!(
                "Value {text} out of range for Intl.Collator options property {key}"
            ))),
        }
    }

    pub(super) fn collator_options(
        &mut self,
        locales: &Value,
        options: &Value,
    ) -> Result<CollatorOptions, ScriptError> {
        let requested = self.locale_argument(locales)?;
        if matches!(options, Value::Null) {
            return Err(self.type_error("Intl.Collator called on null or undefined"));
        }
        let usage = self
            .collator_choice(options, "usage", &["sort", "search"])?
            .unwrap_or("sort");
        let numeric = match self.option_value(options, "numeric")? {
            Value::Undefined => None,
            value => Some(value.truthy()),
        };
        let first = self.collator_choice(options, "caseFirst", &["upper", "lower", "false"])?;
        let sensitivity = self.collator_choice(
            options,
            "sensitivity",
            &["base", "accent", "case", "variant"],
        )?;
        let ignore = match self.option_value(options, "ignorePunctuation")? {
            Value::Undefined => None,
            value => Some(value.truthy()),
        };

        let tag = LocaleTag::parse(&requested);
        let keyword = |key| tag.as_ref().and_then(|tag| tag.keyword(key));
        let mut locale = tag.as_ref().map_or(requested.clone(), LocaleTag::base_name);
        let mut kept = String::new();
        let asked_first = keyword("kf").filter(|_| first.is_none());
        if let Some(value @ ("upper" | "lower" | "false")) = asked_first {
            kept.push_str("-kf-");
            kept.push_str(value);
        }
        let asked_numeric = keyword("kn").filter(|_| numeric.is_none());
        match asked_numeric {
            Some("") => kept.push_str("-kn"),
            Some("false") => kept.push_str("-kn-false"),
            _ => {}
        }
        let collation = Collation::of(&locale);
        let mut comparison = collation.defaults();
        match first.or(asked_first) {
            Some("upper") => comparison.case_first = CaseFirst::Upper,
            Some("lower") => comparison.case_first = CaseFirst::Lower,
            Some("false") => comparison.case_first = CaseFirst::Off,
            _ => {}
        }
        comparison.numeric = numeric.unwrap_or(asked_numeric == Some(""));
        comparison.sensitivity = match sensitivity {
            Some("base") => Sensitivity::Base,
            Some("accent") => Sensitivity::Accent,
            Some("case") => Sensitivity::Case,
            _ => Sensitivity::Variant,
        };
        if let Some(ignore) = ignore {
            comparison.ignore_punctuation = ignore;
        }
        if !kept.is_empty() {
            locale.push_str("-u");
            locale.push_str(&kept);
        }
        Ok(CollatorOptions {
            locale,
            usage,
            collation,
            comparison,
        })
    }

    pub(super) fn compare_in_locale(
        &mut self,
        left: &str,
        right: &str,
        locales: &Value,
        options: &Value,
    ) -> Result<std::cmp::Ordering, ScriptError> {
        if matches!((locales, options), (Value::Undefined, Value::Undefined)) {
            let collation = self.collation();
            return Ok(collation.compare(left, right, collation.defaults()));
        }
        let options = self.collator_options(locales, options)?;
        Ok(options.collation.compare(left, right, options.comparison))
    }

    fn option_value(&mut self, options: &Value, key: &str) -> Result<Value, ScriptError> {
        if is_primitive(options) {
            return Ok(Value::Undefined);
        }
        self.get_property(options, key)
    }

    pub(super) fn option_text(
        &mut self,
        options: &Value,
        key: &str,
    ) -> Result<Option<String>, ScriptError> {
        if is_primitive(options) {
            return Ok(None);
        }
        match self.get_property(options, key)? {
            Value::Undefined => Ok(None),
            value => Ok(Some(self.coerce_string(value)?)),
        }
    }

    fn option_number(
        &mut self,
        options: &Value,
        key: &str,
        range: (f64, f64),
    ) -> Result<Option<usize>, ScriptError> {
        if is_primitive(options) {
            return Ok(None);
        }
        match self.get_property(options, key)? {
            Value::Undefined => Ok(None),
            value => {
                let number = self.coerce_number(value)?.floor();
                if !(range.0..=range.1).contains(&number) {
                    return Err(self.range_error(format!("{key} value is out of range.")));
                }
                Ok(Some(number as usize))
            }
        }
    }

    // the numbering system asked for by the option or the locale, and the locale with no other
    // extension than the one that names it
    pub(super) fn numbering(
        &mut self,
        locale: &str,
        options: &Value,
    ) -> Result<(String, &'static str), ScriptError> {
        let asked = self.option_text(options, "numberingSystem")?;
        if let Some(name) = &asked
            && !is_type_name(name)
        {
            return Err(self.range_error(format!("Invalid numberingSystem : {name}")));
        }
        let asked = asked.as_deref().and_then(numbering_system);
        let Some(tag) = LocaleTag::parse(locale) else {
            return Err(self.invalid_locale());
        };
        let base = tag.base_name();
        let named = tag.keyword("nu").and_then(numbering_system);
        Ok(
            match named.filter(|named| asked.is_none_or(|asked| asked == *named)) {
                Some(named) => (format!("{base}-u-nu-{named}"), named),
                None => {
                    let system = asked.unwrap_or_else(|| default_numbering(&base));
                    (base, system)
                }
            },
        )
    }

    // the digits a plural is chosen by, from the options that say how many there are
    fn plural_digits(
        &mut self,
        locales: &Value,
        options: &Value,
    ) -> Result<NumberOptions, ScriptError> {
        let mut digits = Vec::new();
        for key in [
            "minimumIntegerDigits",
            "minimumFractionDigits",
            "maximumFractionDigits",
            "minimumSignificantDigits",
            "maximumSignificantDigits",
            "roundingIncrement",
            "roundingMode",
            "roundingPriority",
            "trailingZeroDisplay",
        ] {
            digits.push((key.to_string(), self.option_value(options, key)?));
        }
        let digits = self.object_from_entries(digits);
        let mut number = self.number_options(locales, &digits)?;
        // the plural rules name the language alone, portugal's being the only region with its own
        let locale = number.locale.split("-u-").next().unwrap_or_default();
        number.locale = match locale {
            "pt-PT" => locale,
            _ => locale.split('-').next().unwrap_or_default(),
        }
        .to_string();
        Ok(number)
    }

    pub(super) fn number_options(
        &mut self,
        locales: &Value,
        options: &Value,
    ) -> Result<NumberOptions, ScriptError> {
        let locale = self.locale_argument(locales)?;
        let (locale, numbering) = self.numbering(&locale, options)?;
        let style = match self.option_text(options, "style")?.as_deref() {
            None | Some("decimal") => NumberStyle::Decimal,
            Some("unit") => {
                let Some(unit) = self.option_text(options, "unit")? else {
                    return Err(self.type_error("Unit is required with unit style."));
                };
                if !is_sanctioned_unit(&unit) {
                    return Err(self.range_error(format!(
                        "Invalid unit argument for Intl.NumberFormat() '{unit}'"
                    )));
                }
                let display = match self.option_text(options, "unitDisplay")?.as_deref() {
                    None | Some("short") => "short",
                    Some("long") => "long",
                    Some("narrow") => "narrow",
                    Some(other) => {
                        return Err(self.range_error(format!(
                            "Value {other} out of range for Intl.NumberFormat options property unitDisplay"
                        )));
                    }
                };
                NumberStyle::Unit(unit, display)
            }
            Some("percent") => NumberStyle::Percent,
            Some("currency") => match self.option_text(options, "currency")? {
                Some(code)
                    if code.len() == 3 && code.bytes().all(|byte| byte.is_ascii_alphabetic()) =>
                {
                    NumberStyle::Currency(code.to_ascii_uppercase())
                }
                Some(code) => {
                    return Err(self.range_error(format!("Invalid currency code : {code}")));
                }
                None => {
                    return Err(self.type_error("Currency code is required with currency style."));
                }
            },
            Some(other) => {
                return Err(self.range_error(format!(
                    "Value {other} out of range for Intl.NumberFormat options property style"
                )));
            }
        };
        let notation = self.option_text(options, "notation")?;
        let exponent_step = match notation.as_deref() {
            Some("scientific") => Some(1),
            Some("engineering") => Some(3),
            _ => None,
        };
        let compact = match notation.as_deref() {
            None | Some("standard" | "scientific" | "engineering") => false,
            Some("compact") => true,
            Some(other) => {
                return Err(self.range_error(format!(
                    "Value {other} out of range for Intl.NumberFormat options property notation"
                )));
            }
        };
        let (default_minimum, default_maximum) = match &style {
            NumberStyle::Currency(code) if !compact => {
                let digits = currency_digits(code);
                (digits, digits)
            }
            NumberStyle::Percent => (0, 0),
            NumberStyle::Currency(_) if compact => (0, 0),
            _ => (0, 3),
        };
        let minimum_fraction =
            self.option_number(options, "minimumFractionDigits", (0.0, 100.0))?;
        let maximum_fraction =
            self.option_number(options, "maximumFractionDigits", (0.0, 100.0))?;
        let minimum_significant =
            self.option_number(options, "minimumSignificantDigits", (1.0, 21.0))?;
        let maximum_significant =
            self.option_number(options, "maximumSignificantDigits", (1.0, 21.0))?;
        let increment = self
            .option_number(options, "roundingIncrement", (1.0, 5000.0))?
            .unwrap_or(1);
        if !matches!(
            increment,
            1 | 2 | 5 | 10 | 20 | 25 | 50 | 100 | 200 | 250 | 500 | 1000 | 2000 | 2500 | 5000
        ) {
            return Err(self.range_error("roundingIncrement value is out of range."));
        }
        let priority = match self.option_text(options, "roundingPriority")?.as_deref() {
            None | Some("auto") => "auto",
            Some("morePrecision") => "morePrecision",
            Some("lessPrecision") => "lessPrecision",
            Some(other) => {
                return Err(self.range_error(format!(
                    "Value {other} out of range for Intl.NumberFormat options property roundingPriority"
                )));
            }
        };
        let has_significant = minimum_significant.is_some() || maximum_significant.is_some();
        let has_fraction = minimum_fraction.is_some() || maximum_fraction.is_some();
        // ECMA-402 SetNumberFormatDigitOptions
        let (need_significant, need_fraction) = if priority == "auto" {
            let ignore_fraction = compact && !has_fraction;
            (has_significant, !has_significant && !ignore_fraction)
        } else {
            (true, true)
        };
        let mut significant = None;
        if need_significant {
            let minimum = minimum_significant.unwrap_or(1);
            let maximum = maximum_significant.unwrap_or(21);
            if minimum > maximum {
                return Err(self.range_error("maximumSignificantDigits value is out of range."));
            }
            significant = Some(if has_significant {
                (minimum, maximum)
            } else {
                (1, 21)
            });
        }
        let (mut minimum_fraction_value, mut maximum_fraction_value) = (0, 0);
        if need_fraction {
            minimum_fraction_value = minimum_fraction
                .unwrap_or(default_minimum.min(maximum_fraction.unwrap_or(usize::MAX)));
            maximum_fraction_value =
                maximum_fraction.unwrap_or(default_maximum.max(minimum_fraction_value));
            if minimum_fraction_value > maximum_fraction_value {
                return Err(self.range_error("maximumFractionDigits value is out of range."));
            }
        }
        if increment != 1 {
            if need_significant || !need_fraction {
                return Err(self.type_error("RoundingType is not fractionDigits"));
            }
            if minimum_fraction_value != maximum_fraction_value {
                return Err(self.range_error("maximumFractionDigits value is out of range."));
            }
        }
        let mut priority = priority;
        if !need_significant && !need_fraction {
            significant = Some((1, 2));
            priority = "morePrecision";
        }
        let compact = if compact {
            match self.option_text(options, "compactDisplay")?.as_deref() {
                None | Some("short") => Some(false),
                Some("long") => Some(true),
                Some(other) => {
                    return Err(self.range_error(format!(
                        "Value {other} out of range for Intl.NumberFormat options property compactDisplay"
                    )));
                }
            }
        } else {
            None
        };
        let grouping_value = if is_primitive(options) {
            Value::Undefined
        } else {
            self.get_property(options, "useGrouping")?
        };
        let default_grouping = if compact.is_some() { "min2" } else { "auto" };
        let grouping = match grouping_value {
            Value::Undefined => default_grouping,
            Value::Bool(true) => "always",
            value if !value.truthy() => "false",
            value => match self.coerce_string(value)?.as_str() {
                "min2" => "min2",
                "auto" => "auto",
                "always" => "always",
                "true" | "false" => default_grouping,
                other => {
                    return Err(self.range_error(format!(
                        "Value {other} out of range for Intl.NumberFormat options property useGrouping"
                    )));
                }
            },
        };
        Ok(NumberOptions {
            locale,
            style,
            minimum_fraction: minimum_fraction_value,
            maximum_fraction: maximum_fraction_value,
            minimum_integer: self
                .option_number(options, "minimumIntegerDigits", (1.0, 21.0))?
                .unwrap_or(1),
            numbering,
            grouping,
            significant,
            priority,
            compact,
            exponent_step,
            sign: self.number_choice(
                options,
                "signDisplay",
                &["auto", "never", "always", "exceptZero", "negative"],
            )?,
            rounding: self.number_choice(
                options,
                "roundingMode",
                &[
                    "halfExpand",
                    "ceil",
                    "floor",
                    "expand",
                    "trunc",
                    "halfCeil",
                    "halfFloor",
                    "halfTrunc",
                    "halfEven",
                ],
            )?,
            increment: increment as u32,
            strip_integer_zeros: self.number_choice(
                options,
                "trailingZeroDisplay",
                &["auto", "stripIfInteger"],
            )? == "stripIfInteger",
            accounting: self.number_choice(options, "currencySign", &["standard", "accounting"])?
                == "accounting",
            currency_display: self.number_choice(
                options,
                "currencyDisplay",
                &["symbol", "narrowSymbol", "code", "name"],
            )?,
        })
    }

    // a string option that must be one of the allowed values, the first when it is left out
    fn number_choice(
        &mut self,
        options: &Value,
        key: &str,
        allowed: &[&'static str],
    ) -> Result<&'static str, ScriptError> {
        match self.option_text(options, key)? {
            None => Ok(allowed[0]),
            Some(text) => allowed
                .iter()
                .find(|&&choice| choice == text)
                .copied()
                .ok_or_else(|| {
                    self.range_error(format!(
                        "Value {text} out of range for options property {key}"
                    ))
                }),
        }
    }

    pub(super) fn date_options(
        &mut self,
        locales: &Value,
        options: &Value,
    ) -> Result<DateOptions, ScriptError> {
        let requested = self.locale_argument(locales)?;
        self.date_option(options, "localeMatcher", &["lookup", "best fit"])?;
        let calendar = self.option_text(options, "calendar")?;
        if let Some(name) = &calendar
            && !is_type_name(name)
        {
            return Err(self.range_error(format!("Invalid calendar : {name}")));
        }
        let (locale, numbering) = self.numbering(&requested, options)?;
        let mut result = DateOptions {
            locale,
            numbering,
            ..DateOptions::default()
        };
        let numeric: &[&str] = &["numeric", "2-digit"];
        let text_or_numeric: &[&str] = &["numeric", "2-digit", "narrow", "short", "long"];
        let names: &[&str] = &["narrow", "short", "long"];
        let styles: &[&str] = &["full", "long", "medium", "short"];
        if !is_primitive(options) {
            result.hour12 = match self.get_property(options, "hour12")? {
                Value::Undefined => None,
                value => Some(value.truthy()),
            };
        }
        result.hour_cycle =
            self.date_option(options, "hourCycle", &["h11", "h12", "h23", "h24"])?;
        if let Some(zone) = self.option_text(options, "timeZone")? {
            let Some(zone) = canonical_zone(&zone) else {
                return Err(self.range_error(format!("Invalid time zone specified: {zone}")));
            };
            result.zone = Some(zone);
        }
        result.weekday = self.date_option(options, "weekday", names)?;
        result.era = self.date_option(options, "era", names)?;
        result.year = self.date_option(options, "year", numeric)?;
        result.month = self.date_option(options, "month", text_or_numeric)?;
        result.day = self.date_option(options, "day", numeric)?;
        result.day_period = self.date_option(options, "dayPeriod", names)?;
        result.hour = self.date_option(options, "hour", numeric)?;
        result.minute = self.date_option(options, "minute", numeric)?;
        result.second = self.date_option(options, "second", numeric)?;
        if !is_primitive(options) {
            result.fractional = match self.get_property(options, "fractionalSecondDigits")? {
                Value::Undefined => None,
                value => {
                    let digits = self.coerce_number(value)?;
                    if !(1.0..=3.0).contains(&digits.floor()) {
                        return Err(
                            self.range_error("fractionalSecondDigits value is out of range.")
                        );
                    }
                    Some(digits.floor() as u8)
                }
            };
        }
        result.time_zone_name = self.date_option(
            options,
            "timeZoneName",
            &[
                "short",
                "long",
                "shortOffset",
                "longOffset",
                "shortGeneric",
                "longGeneric",
            ],
        )?;
        self.date_option(options, "formatMatcher", &["basic", "best fit"])?;
        result.date_style = self.date_option(options, "dateStyle", styles)?;
        result.time_style = self.date_option(options, "timeStyle", styles)?;
        let asked = calendar
            .as_deref()
            .and_then(|name| Calendar::named(name, &requested));
        result.calendar = asked.unwrap_or_else(|| Calendar::of_locale(&requested));
        if let Some(tag) = LocaleTag::parse(&requested) {
            let cycle = tag
                .keyword("hc")
                .filter(|cycle| matches!(*cycle, "h11" | "h12" | "h23" | "h24"))
                .filter(|cycle| {
                    result.hour12.is_none()
                        && result
                            .hour_cycle
                            .as_deref()
                            .is_none_or(|held| held == *cycle)
                });
            let mut kept = String::new();
            if let Some(named) = tag
                .keyword("ca")
                .and_then(|name| Calendar::named(name, &requested))
                .filter(|named| calendar.is_none() || asked == Some(*named))
            {
                kept.push_str("-ca-");
                kept.push_str(named.name());
                result.calendar = named;
            }
            if let Some(cycle) = cycle {
                kept.push_str("-hc-");
                kept.push_str(cycle);
                result.hour_cycle = Some(cycle.to_string());
            }
            if !kept.is_empty() {
                let (base, rest) = match result.locale.split_once("-u") {
                    Some((base, rest)) => (base, rest),
                    None => (result.locale.as_str(), ""),
                };
                result.locale = format!("{base}-u{kept}{rest}");
            }
        }
        let components = result.has_date()
            || result.has_time()
            || result.era.is_some()
            || result.time_zone_name.is_some();
        if components && (result.date_style.is_some() || result.time_style.is_some()) {
            return Err(self.type_error(
                "Can't set option dateStyle or timeStyle together with date and time components",
            ));
        }
        Ok(result)
    }

    // a date option, refused unless it is one of the values the option takes
    fn date_option(
        &mut self,
        options: &Value,
        key: &str,
        allowed: &[&str],
    ) -> Result<Option<String>, ScriptError> {
        match self.option_text(options, key)? {
            Some(value) if !allowed.contains(&value.as_str()) => Err(self.range_error(format!(
                "Value {value} out of range for Intl.DateTimeFormat options property {key}"
            ))),
            value => Ok(value),
        }
    }

    // a date's time value in the formatter's zone
    fn zoned(&self, options: &DateOptions, time: f64) -> f64 {
        match &options.zone {
            Some(zone) => time + f64::from(zone_offset(zone, time)) * 1000.0,
            None => time + f64::from(self.time_zone.offset_minutes(time)) * 60_000.0,
        }
    }

    pub(super) fn format_date_with(
        &mut self,
        options: &DateOptions,
        date: &Value,
    ) -> Result<String, ScriptError> {
        let time = match date {
            Value::Undefined => self.now_milliseconds(),
            Value::Object(object) => match object.borrow().class {
                ObjectClass::Date(time) => Some(time),
                _ => None,
            }
            .unwrap_or(f64::NAN),
            other => self.coerce_number(other.clone())?,
        };
        if time.is_nan() {
            return Err(self.range_error("Invalid time value"));
        }
        let (local, offset, zone) = self.zone_view(options, time);
        Ok(date_patterns::format(
            options,
            local,
            offset,
            zone.as_deref(),
        ))
    }

    // the wall clock time a formatter shows for a time value, its offset in seconds and the
    // zone it is in
    fn zone_view(&self, options: &DateOptions, time: f64) -> (f64, i64, Option<String>) {
        let local = self.zoned(options, time);
        let offset = ((local - time) / 1000.0).round() as i64;
        let zone = match &options.zone {
            Some(zone) => Some(zone.clone()),
            None => Some(self.host_zone_identifier()),
        };
        (local, offset, zone)
    }

    // two times as one range the way icu writes it: fields both share above the
    // largest that differs said once, a field the format lacks added when only it differs
    fn date_range_parts(
        &self,
        options: &DateOptions,
        start: f64,
        end: f64,
    ) -> Vec<(&'static str, String, &'static str)> {
        let rank = |kind: &str| match kind {
            "era" | "timeZoneName" => Some(6),
            "year" => Some(5),
            "month" => Some(4),
            "day" | "weekday" => Some(3),
            "hour" => Some(2),
            "minute" => Some(1),
            "second" | "fractionalSecond" => Some(0),
            _ => None,
        };
        let fields = |time: f64| {
            let local = self.zoned(options, time);
            let days = (local / 86_400_000.0).floor();
            let CalendarDay {
                current_era,
                year,
                month,
                day,
            } = options.calendar.day(days);
            let within = local - days * 86_400_000.0;
            [
                if current_era { year } else { 1 - year } as f64,
                month as f64,
                day as f64,
                (within / 3_600_000.0).floor(),
                (within / 60_000.0).floor() % 60.0,
                (within / 1000.0).floor() % 60.0,
            ]
        };
        let eras = |time: f64| {
            let local = self.zoned(options, time);
            options
                .calendar
                .day((local / 86_400_000.0).floor())
                .current_era
        };
        let differs = fields(start)
            .iter()
            .zip(fields(end))
            .position(|(one, other)| *one != other)
            .map(|index| 5 - index as i32);
        let view = |options: &DateOptions, time: f64| {
            let (local, offset, zone) = self.zone_view(options, time);
            date_patterns::format_parts(options, local, offset, zone.as_deref())
        };
        let mut options = options.clone();
        let same_era = eras(start) == eras(end);
        if options.era.is_none() && !same_era {
            options.era = Some("short".to_string());
        }
        let mut ends = [view(&options, start), view(&options, end)];
        let shown = ends[0]
            .iter()
            .filter_map(|part| rank(part.kind))
            .filter(|&rank| rank < 6)
            .max();
        if let (Some(largest), Some(shown)) = (differs, shown)
            && largest > shown
        {
            if shown <= 2 {
                if let Some(style) = options.time_style.take() {
                    options.hour = Some("numeric".to_string());
                    options.minute = Some("2-digit".to_string());
                    if style != "short" {
                        options.second = Some("2-digit".to_string());
                    }
                }
                for field in [&mut options.year, &mut options.month, &mut options.day] {
                    *field = Some("numeric".to_string());
                }
            } else {
                options.year = Some("numeric".to_string());
            }
            ends = [view(&options, start), view(&options, end)];
        }
        let text = |parts: &[date_patterns::Part]| {
            parts
                .iter()
                .map(|part| part.value.as_str())
                .collect::<String>()
        };
        let tag = |parts: &[date_patterns::Part], source: &'static str| {
            parts
                .iter()
                .map(|part| (part.kind, part.value.clone(), source))
                .collect::<Vec<_>>()
        };
        let Some(largest) = differs.filter(|_| text(&ends[0]) != text(&ends[1])) else {
            return tag(&ends[0], "shared");
        };
        let numeric_month = ends[0].iter().any(|part| {
            part.kind == "month" && part.value.bytes().all(|byte| byte.is_ascii_digit())
        });
        let has_time = ends[0].iter().any(|part| part.kind == "hour");
        let separator =
            date_patterns::range_separator(&options, if same_era { largest } else { 6 });
        // hours in the same half of a day name their part of it once
        if options.day_period.is_some()
            && largest <= 2
            && let [one, other] =
                [start, end].map(|time| (self.zoned(&options, time) / 43_200_000.0).floor())
            && one == other
            && let Some(at) = ends[0].iter().position(|part| part.kind == "dayPeriod")
            && ends[1].get(at).is_some_and(|part| part.kind == "dayPeriod")
        {
            let leads = ends[0][at..].iter().any(|part| part.kind == "hour");
            let kept = ends[usize::from(!leads)][at].value.clone();
            ends[usize::from(leads)][at].value = kept;
        }
        let collapses = largest < 3 || !(numeric_month || has_time);
        let same = |one: &date_patterns::Part, other: &date_patterns::Part| {
            one.kind == other.kind && one.value == other.value
        };
        let keeps = |part: &date_patterns::Part, at_end: bool| {
            part.kind == "literal"
                || rank(part.kind).is_some_and(|rank| rank > largest && rank > 2)
                || (at_end && part.kind == "dayPeriod" && largest <= 2)
        };
        let (first, second) = (&ends[0], &ends[1]);
        let mut prefix = 0;
        while collapses
            && prefix < first.len().min(second.len())
            && same(&first[prefix], &second[prefix])
            && keeps(&first[prefix], false)
        {
            prefix += 1;
        }
        let mut suffix = 0;
        while collapses
            && suffix < first.len().min(second.len()) - prefix
            && same(
                &first[first.len() - 1 - suffix],
                &second[second.len() - 1 - suffix],
            )
            && keeps(&first[first.len() - 1 - suffix], true)
        {
            suffix += 1;
        }
        let mut out = tag(&first[..prefix], "shared");
        out.extend(tag(&first[prefix..first.len() - suffix], "startRange"));
        out.push(("literal", separator.to_string(), "shared"));
        out.extend(tag(&second[prefix..second.len() - suffix], "endRange"));
        out.extend(tag(&first[first.len() - suffix..], "shared"));
        out
    }

    fn format_date_parts(
        &mut self,
        options: &DateOptions,
        date: &Value,
    ) -> Result<Value, ScriptError> {
        let time = match date {
            Value::Undefined => self.now_milliseconds(),
            other => self.coerce_number(other.clone())?,
        };
        if time.is_nan() {
            return Err(self.range_error("Invalid time value"));
        }
        let (local, offset, zone) = self.zone_view(options, time);
        let parts = date_patterns::format_parts(options, local, offset, zone.as_deref())
            .into_iter()
            .map(|part| {
                self.object_from_entries(vec![
                    ("type".to_string(), Value::String(part.kind.into())),
                    ("value".to_string(), Value::String(part.value.into())),
                ])
            })
            .collect();
        Ok(Self::new_array(parts))
    }

    fn intl_state(&mut self, this: &Value) -> Result<Rc<IntlState>, ScriptError> {
        if let Value::Object(object) = this
            && let ObjectClass::Intl(state) = &object.borrow().class
        {
            return Ok(state.clone());
        }
        Err(self.type_error("Method called on incompatible receiver"))
    }

    fn intl_object(&self, state: IntlState, prototype: object::ObjectHandle) -> Value {
        Value::Object(new_object(JsObject::with_prototype(
            Some(prototype),
            ObjectClass::Intl(Rc::new(state)),
        )))
    }

    // a number to format, where a bigint reads as its digits
    // a BigInt or a decimal string keeps the digits a double would lose
    pub(super) fn intl_number(&mut self, value: Value) -> Result<Amount, ScriptError> {
        Ok(match self.coerce_primitive(value, Hint::Number)? {
            Value::BigInt(big) => Amount::exact(&big.to_string_radix(10)),
            Value::String(text) => {
                let number = self.coerce_number(Value::String(text.clone()))?;
                let text = text.trim_matches(is_js_whitespace);
                let decimal = text
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'.' | b'+' | b'-' | b'e' | b'E'));
                if decimal && number.is_finite() {
                    Amount::exact(text)
                } else {
                    number.into()
                }
            }
            other => self.coerce_number(other)?.into(),
        })
    }

    pub(super) fn call_intl(
        &mut self,
        method: IntlMethod,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        use IntlMethod as M;
        let first = argument(&arguments, 0);
        let second = argument(&arguments, 1);
        match method {
            M::NumberFormatConstructor => {
                let options = self.number_options(&first, &second)?;
                let prototype = self.intrinsics.intl_prototypes[0].clone();
                Ok(self.intl_object(IntlState::Number(Rc::new(options)), prototype))
            }
            M::DateTimeFormatConstructor => {
                let mut options = self.date_options(&first, &second)?;
                if !options.has_date() && !options.has_time() {
                    options.fill_defaults(true, false);
                }
                let prototype = self.intrinsics.intl_prototypes[1].clone();
                Ok(self.intl_object(IntlState::Date(Rc::new(options)), prototype))
            }
            M::CollatorConstructor => {
                let options = self.collator_options(&first, &second)?;
                let prototype = self.intrinsics.intl_prototypes[2].clone();
                Ok(self.intl_object(IntlState::Collator(Rc::new(options)), prototype))
            }
            M::PluralRulesConstructor => {
                let number = self.plural_digits(&first, &second)?;
                let ordinal = self.option_text(&second, "type")?.as_deref() == Some("ordinal");
                let prototype = self.intrinsics.intl_prototypes[3].clone();
                Ok(self.intl_object(
                    IntlState::Plural(Rc::new(PluralOptions { number, ordinal })),
                    prototype,
                ))
            }
            M::RelativeTimeFormatConstructor => {
                let mut number = self.number_options(&first, &Value::Undefined)?;
                let locale = self.locale_argument(&first)?;
                (number.locale, number.numbering) = self.numbering(&locale, &second)?;
                let style = self.number_choice(&second, "style", &["long", "short", "narrow"])?;
                let auto = self.number_choice(&second, "numeric", &["always", "auto"])? == "auto";
                let prototype = self.intrinsics.intl_prototypes[4].clone();
                Ok(self.intl_object(
                    IntlState::Relative(Rc::new(RelativeOptions {
                        number,
                        style,
                        auto,
                    })),
                    prototype,
                ))
            }
            M::ListFormatConstructor => {
                let locale = self.locale_argument(&first)?;
                let kind = self
                    .option_text(&second, "type")?
                    .unwrap_or_else(|| "conjunction".to_string());
                let style = self
                    .option_text(&second, "style")?
                    .unwrap_or_else(|| "long".to_string());
                if !matches!(kind.as_str(), "conjunction" | "disjunction" | "unit") {
                    return Err(self.range_error(format!(
                        "Value {kind} out of range for Intl.ListFormat options property type"
                    )));
                }
                if !matches!(style.as_str(), "long" | "short" | "narrow") {
                    return Err(self.range_error(format!(
                        "Value {style} out of range for Intl.ListFormat options property style"
                    )));
                }
                let prototype = self.intrinsics.intl_prototypes[5].clone();
                Ok(self.intl_object(
                    IntlState::List(Rc::new(ListOptions {
                        locale,
                        kind,
                        style,
                    })),
                    prototype,
                ))
            }
            M::ListFormat | M::ListFormatToParts => {
                let state = self.intl_state(&this)?;
                let IntlState::List(options) = &*state else {
                    return Err(self.type_error("format is not available on this object"));
                };
                let options = options.clone();
                let values = match &first {
                    Value::Undefined => Vec::new(),
                    _ => self.iterate_to_vec(first.clone())?,
                };
                let mut items = Vec::new();
                for value in values {
                    let Value::String(text) = value.resolve() else {
                        return Err(
                            self.type_error("Iterable yielded a value which is not a string")
                        );
                    };
                    items.push(text.to_string());
                }
                let parts = list_parts(&options.locale, &options.kind, &options.style, &items);
                if matches!(method, M::ListFormat) {
                    let joined: String = parts.into_iter().map(|(_, text)| text).collect();
                    return Ok(Value::String(joined.into()));
                }
                let objects = parts
                    .into_iter()
                    .map(|(kind, text)| {
                        self.object_from_entries(vec![
                            ("type".to_string(), Value::String(kind.into())),
                            ("value".to_string(), Value::String(text.into())),
                        ])
                    })
                    .collect();
                Ok(Self::new_array(objects))
            }
            M::GetCanonicalLocales => {
                let locales = self.canonical_locales(&first)?;
                let tags = locales.iter().map(|tag| Value::String(tag.tag().into()));
                Ok(Self::new_array(tags.collect()))
            }
            M::SupportedLocalesOf(class) => {
                let locales = self.canonical_locales(&first)?;
                if matches!(second, Value::Null) {
                    return Err(self.type_error(format!(
                        "Intl.{class}.supportedLocalesOf called on null or undefined"
                    )));
                }
                if let Some(matcher) = self.option_text(&second, "localeMatcher")?
                    && !matches!(matcher.as_str(), "lookup" | "best fit")
                {
                    return Err(self.range_error(format!(
                        "Value {matcher} out of range for Intl.{class}.supportedLocalesOf options property localeMatcher"
                    )));
                }
                let known = locales.iter().filter(|tag| speaks(&tag.language));
                let tags = known.map(|tag| Value::String(tag.tag().into()));
                Ok(Self::new_array(tags.collect()))
            }
            M::FormatGetter => {
                let state = self.intl_state(&this)?;
                let native = match &*state {
                    IntlState::Number(options) => M::FormatNumber(options.clone()),
                    IntlState::Date(options) => M::FormatDate(options.clone()),
                    _ => return Err(self.type_error("format is not available on this object")),
                };
                Ok(self.native_function(Native::Intl(Rc::new(native)), "", 1))
            }
            M::CompareGetter => {
                let state = self.intl_state(&this)?;
                let IntlState::Collator(options) = &*state else {
                    return Err(self.type_error("compare is not available on this object"));
                };
                Ok(self.native_function(Native::Intl(Rc::new(M::Compare(options.clone()))), "", 2))
            }
            M::FormatNumberRange | M::FormatNumberRangeToParts => {
                let state = self.intl_state(&this)?;
                let IntlState::Number(options) = &*state else {
                    return Err(self.type_error("formatRange is not available on this object"));
                };
                let options = options.clone();
                for (name, value) in [("start", &first), ("end", &second)] {
                    if matches!(value, Value::Undefined) {
                        return Err(self.type_error(format!("Invalid {name} : undefined")));
                    }
                }
                let start = self.intl_number(first.clone())?;
                let end = self.intl_number(second.clone())?;
                for (name, value, amount) in [("start", first, &start), ("end", second, &end)] {
                    if amount.value.is_nan() {
                        let shown = self.coerce_string(value)?;
                        return Err(self.range_error(format!("Invalid {name} : {shown}")));
                    }
                }
                let parts = format_number_range_parts(&options, &start, &end);
                if matches!(method, M::FormatNumberRange) {
                    return Ok(Value::String(
                        parts
                            .into_iter()
                            .map(|(_, value, _)| value)
                            .collect::<String>()
                            .into(),
                    ));
                }
                let parts = parts
                    .into_iter()
                    .map(|(kind, value, source)| {
                        self.object_from_entries(vec![
                            ("type".to_string(), Value::String(kind.into())),
                            ("value".to_string(), Value::String(value.into())),
                            ("source".to_string(), Value::String(source.into())),
                        ])
                    })
                    .collect();
                Ok(Self::new_array(parts))
            }
            M::FormatNumber(options) => {
                let number = self.intl_number(first)?;
                Ok(Value::String(format_number(&options, number).into()))
            }
            M::FormatNumberToParts => {
                let state = self.intl_state(&this)?;
                let IntlState::Number(options) = &*state else {
                    return Err(self.type_error("formatToParts is not available on this object"));
                };
                let options = options.clone();
                let number = self.intl_number(first)?;
                let parts = format_number_parts(&options, number)
                    .into_iter()
                    .map(|(kind, value)| {
                        self.object_from_entries(vec![
                            ("type".to_string(), Value::String(kind.into())),
                            ("value".to_string(), Value::String(value.into())),
                        ])
                    })
                    .collect();
                Ok(Self::new_array(parts))
            }
            M::FormatDateRange | M::FormatDateRangeToParts => {
                let state = self.intl_state(&this)?;
                let IntlState::Date(options) = &*state else {
                    return Err(self.type_error("formatRange is not available on this object"));
                };
                let options = options.clone();
                if matches!(first, Value::Undefined) || matches!(second, Value::Undefined) {
                    return Err(self.type_error("startDate and endDate are required"));
                }
                let mut times = [0.0; 2];
                for (slot, value) in times.iter_mut().zip([first, second]) {
                    *slot = match &value {
                        Value::Object(object) => match object.borrow().class {
                            ObjectClass::Date(time) => Some(time),
                            _ => None,
                        },
                        _ => None,
                    }
                    .map_or_else(|| self.coerce_number(value), Ok)?;
                }
                if times.iter().any(|time| time.is_nan()) {
                    return Err(self.range_error("Invalid time value"));
                }
                let parts = self.date_range_parts(&options, times[0], times[1]);
                if matches!(method, M::FormatDateRange) {
                    return Ok(Value::String(
                        parts
                            .into_iter()
                            .map(|(_, value, _)| value)
                            .collect::<String>()
                            .into(),
                    ));
                }
                let parts = parts
                    .into_iter()
                    .map(|(kind, value, source)| {
                        self.object_from_entries(vec![
                            ("type".to_string(), Value::String(kind.into())),
                            ("value".to_string(), Value::String(value.into())),
                            ("source".to_string(), Value::String(source.into())),
                        ])
                    })
                    .collect();
                Ok(Self::new_array(parts))
            }
            M::FormatDate(options) => Ok(Value::String(
                self.format_date_with(&options, &first)?.into(),
            )),
            M::FormatDateToParts => {
                let state = self.intl_state(&this)?;
                let IntlState::Date(options) = &*state else {
                    return Err(self.type_error("formatToParts is not available on this object"));
                };
                let options = options.clone();
                self.format_date_parts(&options, &first)
            }
            M::Compare(options) => {
                let left = self.coerce_string(first)?;
                let right = self.coerce_string(second)?;
                let order = options.collation.compare(&left, &right, options.comparison);
                Ok(Value::Number(f64::from(order as i8)))
            }
            M::Select => {
                let state = self.intl_state(&this)?;
                let IntlState::Plural(options) = &*state else {
                    return Err(self.type_error("select is not available on this object"));
                };
                let options = options.clone();
                let number = self.coerce_number(first)?;
                Ok(Value::String(
                    plural_category(&options.number, options.ordinal, number).into(),
                ))
            }
            M::SelectRange => {
                let state = self.intl_state(&this)?;
                let IntlState::Plural(options) = &*state else {
                    return Err(self.type_error("selectRange is not available on this object"));
                };
                let options = options.clone();
                for (name, value) in [("startRange", &first), ("endRange", &second)] {
                    if matches!(value, Value::Undefined) {
                        return Err(self.type_error(format!("Invalid {name} : undefined")));
                    }
                }
                let start = self.coerce_number(first)?;
                let end = self.coerce_number(second)?;
                for (name, value) in [("startRange", start), ("endRange", end)] {
                    if value.is_nan() {
                        return Err(self.range_error(format!("Invalid {name} : NaN")));
                    }
                }
                Ok(Value::String(
                    plural_range(&options.number, options.ordinal, start, end).into(),
                ))
            }
            M::RelativeFormat | M::RelativeFormatToParts => {
                let state = self.intl_state(&this)?;
                let IntlState::Relative(options) = &*state else {
                    return Err(self.type_error("format is not available on this object"));
                };
                let options = options.clone();
                let value = self.coerce_number(first)?;
                let unit = self.coerce_string(second)?;
                if !value.is_finite() {
                    return Err(self.range_error("Invalid number value"));
                }
                let Some(parts) = relative_parts(&options, value, &unit) else {
                    return Err(
                        self.range_error(format!("Invalid unit argument for format() '{unit}'"))
                    );
                };
                if matches!(method, M::RelativeFormat) {
                    let text: String = parts.into_iter().map(|(_, text, _)| text).collect();
                    return Ok(Value::String(text.into()));
                }
                let singular = unit.strip_suffix('s').unwrap_or(&unit).to_string();
                let parts = parts
                    .into_iter()
                    .map(|(kind, text, number)| {
                        let mut entries = vec![
                            ("type".to_string(), Value::String(kind.into())),
                            ("value".to_string(), Value::String(text.into())),
                        ];
                        if number {
                            entries.push((
                                "unit".to_string(),
                                Value::String(singular.as_str().into()),
                            ));
                        }
                        self.object_from_entries(entries)
                    })
                    .collect();
                Ok(Self::new_array(parts))
            }
            M::ResolvedOptions => self.call_intl_resolved_options(&this),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_intl_resolved_options(&mut self, this: &Value) -> Result<Value, ScriptError> {
        let state = self.intl_state(this)?;
        let entries = match &*state {
            IntlState::Number(options) => {
                let mut entries = vec![
                    (
                        "locale".to_string(),
                        Value::String(options.locale.as_str().into()),
                    ),
                    (
                        "numberingSystem".to_string(),
                        Value::String(options.numbering.into()),
                    ),
                ];
                let text =
                    |name: &str, value: &str| (name.to_string(), Value::String(value.into()));
                match &options.style {
                    NumberStyle::Decimal => entries.push(text("style", "decimal")),
                    NumberStyle::Percent => entries.push(text("style", "percent")),
                    NumberStyle::Currency(code) => entries.extend([
                        text("style", "currency"),
                        text("currency", code),
                        text("currencyDisplay", options.currency_display),
                        text(
                            "currencySign",
                            if options.accounting {
                                "accounting"
                            } else {
                                "standard"
                            },
                        ),
                    ]),
                    NumberStyle::Unit(unit, display) => entries.extend([
                        text("style", "unit"),
                        text("unit", unit),
                        text("unitDisplay", display),
                    ]),
                }
                let number =
                    |name: &str, value: usize| (name.to_string(), Value::Number(value as f64));
                entries.push(number("minimumIntegerDigits", options.minimum_integer));
                if options.significant.is_none() || options.priority != "auto" {
                    entries.push(number("minimumFractionDigits", options.minimum_fraction));
                    entries.push(number("maximumFractionDigits", options.maximum_fraction));
                }
                if let Some((minimum, maximum)) = options.significant {
                    entries.push(number("minimumSignificantDigits", minimum));
                    entries.push(number("maximumSignificantDigits", maximum));
                }
                let grouping = match options.grouping {
                    "false" => Value::Bool(false),
                    grouping => Value::String(grouping.into()),
                };
                entries.push(("useGrouping".to_string(), grouping));
                let notation = match (options.compact, options.exponent_step) {
                    (Some(_), _) => "compact",
                    (_, Some(1)) => "scientific",
                    (_, Some(_)) => "engineering",
                    _ => "standard",
                };
                entries.push(("notation".to_string(), Value::String(notation.into())));
                if let Some(long) = options.compact {
                    let display = if long { "long" } else { "short" };
                    entries.push(("compactDisplay".to_string(), Value::String(display.into())));
                }
                entries.push(text("signDisplay", options.sign));
                entries.push((
                    "roundingIncrement".to_string(),
                    Value::Number(options.increment.into()),
                ));
                entries.push(text("roundingMode", options.rounding));
                entries.push((
                    "roundingPriority".to_string(),
                    Value::String(options.priority.into()),
                ));
                entries.push(text(
                    "trailingZeroDisplay",
                    if options.strip_integer_zeros {
                        "stripIfInteger"
                    } else {
                        "auto"
                    },
                ));
                entries
            }
            IntlState::Date(options) => {
                let mut entries = vec![
                    (
                        "locale".to_string(),
                        Value::String(options.locale.as_str().into()),
                    ),
                    (
                        "calendar".to_string(),
                        Value::String(options.calendar.name().into()),
                    ),
                    (
                        "numberingSystem".to_string(),
                        Value::String(options.numbering.into()),
                    ),
                    (
                        "timeZone".to_string(),
                        Value::String(match &options.zone {
                            Some(zone) => zone.as_str().into(),
                            None => self.host_zone_identifier().into(),
                        }),
                    ),
                ];
                if options.hour.is_some() || options.time_style.is_some() {
                    let cycle = date_patterns::hour_cycle(options);
                    entries.push(("hourCycle".to_string(), Value::String(cycle.into())));
                    entries.push((
                        "hour12".to_string(),
                        Value::Bool(matches!(cycle, "h11" | "h12")),
                    ));
                }
                let styled = options.date_style.is_some() || options.time_style.is_some();
                let components = if styled {
                    Vec::new()
                } else {
                    date_patterns::components(options)
                };
                let shown = |name| {
                    let found = components.iter().find(|(found, _)| *found == name);
                    found.map(|(_, style)| *style)
                };
                let fields = [
                    ("weekday", shown("weekday")),
                    ("era", options.era.as_deref()),
                    ("year", shown("year")),
                    ("month", shown("month")),
                    ("day", shown("day")),
                    ("dayPeriod", shown("dayPeriod")),
                    ("hour", shown("hour")),
                    ("minute", shown("minute")),
                    ("second", shown("second")),
                    ("fractionalSecondDigits", None),
                    ("timeZoneName", options.time_zone_name.as_deref()),
                    ("dateStyle", options.date_style.as_deref()),
                    ("timeStyle", options.time_style.as_deref()),
                ];
                for (name, style) in fields {
                    if let Some(style) = style {
                        entries.push((name.to_string(), Value::String(style.into())));
                    } else if name == "fractionalSecondDigits"
                        && let Some(digits) = options.fractional
                    {
                        entries.push((name.to_string(), Value::Number(f64::from(digits))));
                    }
                }
                entries
            }
            IntlState::List(options) => vec![
                (
                    "locale".to_string(),
                    Value::String(options.locale.as_str().into()),
                ),
                (
                    "type".to_string(),
                    Value::String(options.kind.as_str().into()),
                ),
                (
                    "style".to_string(),
                    Value::String(options.style.as_str().into()),
                ),
            ],
            IntlState::Relative(options) => vec![
                (
                    "locale".to_string(),
                    Value::String(options.number.locale.as_str().into()),
                ),
                ("style".to_string(), Value::String(options.style.into())),
                (
                    "numeric".to_string(),
                    Value::String(if options.auto { "auto" } else { "always" }.into()),
                ),
                (
                    "numberingSystem".to_string(),
                    Value::String(options.number.numbering.into()),
                ),
            ],
            IntlState::Collator(options) => {
                let text = |name: &str, value: &str| (name.into(), Value::String(value.into()));
                let comparison = &options.comparison;
                vec![
                    text("locale", &options.locale),
                    text("usage", options.usage),
                    text(
                        "sensitivity",
                        match comparison.sensitivity {
                            Sensitivity::Base => "base",
                            Sensitivity::Accent => "accent",
                            Sensitivity::Case => "case",
                            Sensitivity::Variant => "variant",
                        },
                    ),
                    (
                        "ignorePunctuation".into(),
                        Value::Bool(comparison.ignore_punctuation),
                    ),
                    text("collation", "default"),
                    ("numeric".into(), Value::Bool(comparison.numeric)),
                    text(
                        "caseFirst",
                        match comparison.case_first {
                            CaseFirst::Upper => "upper",
                            CaseFirst::Lower => "lower",
                            CaseFirst::Off => "false",
                        },
                    ),
                ]
            }
            IntlState::Plural(options) => {
                let text =
                    |name: &str, value: &str| (name.to_string(), Value::String(value.into()));
                let number =
                    |name: &str, value: usize| (name.to_string(), Value::Number(value as f64));
                let digits = &options.number;
                let mut entries = vec![
                    text("locale", &digits.locale),
                    text(
                        "type",
                        if options.ordinal {
                            "ordinal"
                        } else {
                            "cardinal"
                        },
                    ),
                    number("minimumIntegerDigits", digits.minimum_integer),
                ];
                if digits.significant.is_none() || digits.priority != "auto" {
                    entries.push(number("minimumFractionDigits", digits.minimum_fraction));
                    entries.push(number("maximumFractionDigits", digits.maximum_fraction));
                }
                if let Some((minimum, maximum)) = digits.significant {
                    entries.push(number("minimumSignificantDigits", minimum));
                    entries.push(number("maximumSignificantDigits", maximum));
                }
                let categories = Texts::formats(&digits.locale).counts(options.ordinal);
                let categories = categories
                    .into_iter()
                    .map(|name| Value::String(name.into()));
                entries.extend([
                    (
                        "pluralCategories".to_string(),
                        Self::new_array(categories.collect()),
                    ),
                    number("roundingIncrement", digits.increment as usize),
                    text("roundingMode", digits.rounding),
                    text("roundingPriority", digits.priority),
                    text(
                        "trailingZeroDisplay",
                        if digits.strip_integer_zeros {
                            "stripIfInteger"
                        } else {
                            "auto"
                        },
                    ),
                ]);
                entries
            }
        };
        Ok(self.object_from_entries(entries))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(locale: &str, style: NumberStyle, minimum: usize, maximum: usize) -> NumberOptions {
        NumberOptions {
            locale: locale.to_string(),
            style,
            minimum_fraction: minimum,
            maximum_fraction: maximum,
            minimum_integer: 1,
            numbering: default_numbering(locale),
            grouping: "auto",
            significant: None,
            priority: "auto",
            compact: None,
            exponent_step: None,
            sign: "auto",
            rounding: "halfExpand",
            increment: 1,
            strip_integer_zeros: false,
            accounting: false,
            currency_display: "symbol",
        }
    }

    #[test]
    fn time_zone_names_follow_the_zones_history() {
        struct Paris;
        impl crate::script::dates::TimeZone for Paris {
            fn offset_minutes(&self, _: f64) -> i32 {
                60
            }
            fn name(&self, _: f64) -> Option<String> {
                Some("Europe/Paris".to_string())
            }
        }
        let document = crate::dom::Document::parse_markup("").unwrap();
        let mut runtime =
            crate::script::ScriptRuntime::new(std::rc::Rc::new(std::cell::RefCell::new(document)));
        runtime.set_time_zone(std::rc::Rc::new(Paris));
        let names = runtime
            .evaluate_script(
                r#"
                const names = (locale, timeZone, ...date) => ["long", "short", "longGeneric", "shortGeneric"]
                    .map((timeZoneName) => new Intl.DateTimeFormat(locale, { timeZone, timeZoneName })
                        .formatToParts(Date.UTC(...date)).find((part) => part.type === "timeZoneName").value)
                    .join("|");
                [
                    names("en-GB", "Asia/Tehran", 2020, 6),
                    names("en-GB", "Europe/Moscow", 2012, 6),
                    names("en-GB", "Europe/Istanbul", 2010, 6),
                    names("en-GB", "America/Sao_Paulo", 2018, 0),
                    names("en-GB", "Africa/Casablanca", 2026, 1, 25),
                    names("en-GB", "Europe/Dublin", 2026, 6),
                    names("en-GB", "Africa/Algiers", 2026, 6),
                    names("en-GB", "Asia/Kolkata", 1900, 6),
                    names("en-GB", "Etc/GMT+5", 2026, 0),
                    names("de", "America/New_York", 2026, 0),
                    names("ja", "UTC", 2026, 0),
                    names("da", "Asia/Kolkata", 2026, 0),
                    names("he", "Asia/Dubai", 2026, 0),
                    new Intl.DateTimeFormat("de", { timeStyle: "full", timeZone: "UTC" }).format(0),
                    new Date(0).toString(),
                ].join("\n")
                "#,
            )
            .unwrap();
        assert_eq!(
            names.lines().collect::<Vec<_>>(),
            [
                "Iran Daylight Time|GMT+4:30|Iran Time|Iran Time",
                "Moscow Standard Time|GMT+4|Moscow Standard Time|Moscow Time",
                "Eastern European Summer Time|EEST|Eastern European Time|EET",
                "Brasilia Summer Time|GMT-2|Brasilia Time|São Paulo Time",
                "GMT+00:00|GMT+0|Morocco Time|Morocco Time",
                "Irish Standard Time|GMT+1|Ireland Time|Ireland Time",
                "Central European Standard Time|CET|Central European Standard Time|CET (Algiers)",
                "GMT+05:21:10|GMT+5:21:10|India Time|India Time",
                "GMT-05:00|GMT-5|GMT-05:00|GMT-5",
                "Nordamerikanische Ostküsten-Normalzeit|GMT-5|Nordamerikanische Ostküstenzeit|New York (Ortszeit)",
                "協定世界時|UTC|GMT+00:00|GMT+0",
                "Indisk normaltid|GMT+5.30|Indisk normaltid|Indien-tid",
                "שעון מדינות המפרץ|GMT\u{200e}+4\u{200e}|שעון מדינות המפרץ|שעון איחוד האמירויות הערביות",
                "00:00:00 Koordinierte Weltzeit",
                "Thu Jan 01 1970 01:00:00 GMT+0100 (Central European Standard Time)",
            ]
        );
    }

    #[test]
    fn time_zones_resolve_and_offset_as_chrome_reports_them() {
        let resolved: Vec<Option<String>> = [
            "asia/kolkata",
            "US/Eastern",
            "Etc/GMT",
            "utc",
            "-0800",
            "+05:30",
            "Mars/Olympus",
            "+25:00",
        ]
        .into_iter()
        .map(canonical_zone)
        .collect();
        assert_eq!(
            resolved,
            [
                Some("Asia/Calcutta".to_string()),
                Some("America/New_York".to_string()),
                Some("UTC".to_string()),
                Some("UTC".to_string()),
                Some("-08:00".to_string()),
                Some("+05:30".to_string()),
                None,
                None,
            ]
        );
        let summer = 1_720_107_000_000.0;
        let winter = 1_705_332_600_000.0;
        assert_eq!(zone_offset("America/New_York", summer), -4 * 3600);
        assert_eq!(zone_offset("America/New_York", winter), -5 * 3600);
        assert_eq!(zone_offset("Asia/Calcutta", winter), 19_800);
        assert_eq!(zone_offset("-08:00", winter), -8 * 3600);
        assert_eq!(zone_offset("America/St_Johns", summer), -9000);
    }

    #[test]
    fn numbers_format_per_locale() {
        assert_eq!(
            format_number(&options("en-US", NumberStyle::Decimal, 0, 3), 1234567.8912),
            "1,234,567.891"
        );
        assert_eq!(
            format_number(&options("de-DE", NumberStyle::Decimal, 0, 3), 1234.5),
            "1.234,5"
        );
        assert_eq!(
            format_number(
                &options("en-US", NumberStyle::Currency("USD".into()), 2, 2),
                -5.5
            ),
            "-$5.50"
        );
        assert_eq!(
            format_number(
                &options("de-DE", NumberStyle::Currency("EUR".into()), 2, 2),
                9.99
            ),
            "9,99\u{a0}€"
        );
        assert_eq!(
            format_number(&options("en-US", NumberStyle::Percent, 0, 0), 0.256),
            "26%"
        );
        assert_eq!(
            format_number_parts(&options("en-US", NumberStyle::Decimal, 0, 2), 12345.6),
            vec![
                ("integer", "12".to_string()),
                ("group", ",".to_string()),
                ("integer", "345".to_string()),
                ("decimal", ".".to_string()),
                ("fraction", "6".to_string()),
            ]
        );
        assert_eq!(
            format_number_parts(
                &options("de-DE", NumberStyle::Currency("EUR".to_string()), 2, 2),
                -9.5
            ),
            vec![
                ("minusSign", "-".to_string()),
                ("integer", "9".to_string()),
                ("decimal", ",".to_string()),
                ("fraction", "50".to_string()),
                ("literal", "\u{a0}".to_string()),
                ("currency", "€".to_string()),
            ]
        );
    }

    // expected values are those of ICU 78
    #[test]
    fn numbers_past_a_double_keep_their_digits_and_round_to_an_increment() {
        let document = Document::parse_markup("<p>x</p>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        for (source, expected) in [
            (
                "12345678901234567890123n.toLocaleString('de')",
                "12.345.678.901.234.567.890.123",
            ),
            (
                "(-12345678901234567890123n).toLocaleString('en', {style: 'percent'})",
                "-1,234,567,890,123,456,789,012,300%",
            ),
            (
                "new Intl.NumberFormat('en').format('12345678901234567890.123456789')",
                "12,345,678,901,234,567,890.123",
            ),
            ("(10n ** 400n).toLocaleString('en').length", "534"),
            ("new Intl.NumberFormat('en').format('1e400')", "\u{221e}"),
            ("new Intl.NumberFormat('en').format('0x10')", "16"),
            ("new Intl.NumberFormat('en').format('1_0')", "NaN"),
            (
                "['12.525', '25.4', '-0.024'].map(value => new Intl.NumberFormat('en', {roundingIncrement: 5, minimumFractionDigits: 2, maximumFractionDigits: 2}).format(value)).join()",
                "12.55,25.40,-0.00",
            ),
            (
                "['25', '25.4', '-125'].map(value => new Intl.NumberFormat('en', {roundingIncrement: 50, roundingMode: 'halfEven', maximumFractionDigits: 0}).format(value)).join()",
                "0,50,-100",
            ),
            (
                "(() => { try { new Intl.NumberFormat('en', {roundingIncrement: 3}) } catch (error) { return String(error) } })()",
                "RangeError: roundingIncrement value is out of range.",
            ),
        ] {
            assert_eq!(
                runtime.evaluate_script(source).unwrap(),
                expected,
                "{source}"
            );
        }
    }

    #[test]
    fn numbers_lists_dates_and_names_follow_each_language() {
        let document = crate::dom::Document::parse("").expect("document should parse");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        let seen = runtime.evaluate_script(
            r#"
            const n = (locale, options, value) => new Intl.NumberFormat(locale, options).format(value);
            const seen = [
              n("de", { style: "unit", unit: "kilometer-per-hour", unitDisplay: "long" }, 2.5),
              n("pl", { style: "unit", unit: "day", unitDisplay: "long" }, 3),
              n("he", { style: "unit", unit: "day", unitDisplay: "long" }, 2),
              n("ar-EG", {}, 1234.5), n("en-u-nu-deva", {}, 12), n("hi", { numberingSystem: "deva" }, 1234567),
              n("de", { notation: "compact", compactDisplay: "long" }, 2e6),
              n("en", { notation: "compact", style: "currency", currency: "USD" }, 1.5e6),
              n("ja", { style: "currency", currency: "JPY" }, -5),
              new Intl.NumberFormat("de", { notation: "compact" }).formatRange(2e6, 3e6),
              new Intl.ListFormat("es").format(["a", "hijo"]), new Intl.ListFormat("es").format(new Set(["a", "hielo"])),
              new Intl.ListFormat("ja").format(["a", "b", "c"]),
              new Intl.PluralRules("ru").select(3), new Intl.PluralRules("uk", { type: "ordinal" }).selectRange(1, 3),
              new Intl.RelativeTimeFormat("fr", { numeric: "auto" }).format(-1, "day"),
              new Intl.RelativeTimeFormat("pl").format(3, "week"),
              new Intl.DateTimeFormat("en-u-nu-deva", { timeZone: "UTC" }).format(0),
              new Intl.DateTimeFormat("en-u-hc-h23", { hour: "numeric", timeZone: "UTC" }).format(46800000),
              new Intl.DateTimeFormat("en-u-hc-h23", { hour: "numeric", hour12: true, timeZone: "UTC" }).format(46800000),
              new Intl.DateTimeFormat("en-u-hc-h23", { hour: "numeric" }).resolvedOptions().locale,
              new Intl.DisplayNames("fr", { type: "region" }).of("DE"),
              new Intl.DisplayNames("ja", { type: "currency" }).of("EUR"),
              new Intl.DisplayNames("de", { type: "language" }).of("en-GB"),
              new Intl.DisplayNames("en", { type: "language" }).of("de-1996"),
              new Intl.Locale("fa").getNumberingSystems().join(),
              Intl.supportedValuesOf("numberingSystem").length, Intl.supportedValuesOf("unit").length,
              Intl.supportedValuesOf("timeZone").length,
            ];
            for (const make of [() => n("en", { style: "currency", currency: "EURO" }, 1),
                                () => new Intl.PluralRules("en").selectRange(1, NaN)]) {
              try { make(); } catch (error) { seen.push(error.name); }
            }
            seen.join("|")
            "#,
        );
        let expected = [
            "2,5 Kilometer pro Stunde",
            "3 dni",
            "יומיים",
            "١٬٢٣٤٫٥",
            "१२",
            "१२,३४,५६७",
            "2 Millionen",
            "$1.5M",
            "-￥5",
            "2\u{2013}3\u{a0}Mio.",
            "a e hijo",
            "a y hielo",
            "a、b、c",
            "few",
            "few",
            "hier",
            "za 3 tygodnie",
            "१/१/१९७०",
            "13",
            "1 PM",
            "en-u-hc-h23",
            "Allemagne",
            "ユーロ",
            "Englisch (Vereinigtes Königreich)",
            "German (German orthography of 1996)",
            "arabext",
            "78",
            "45",
            "418",
            "RangeError",
            "RangeError",
        ];
        assert_eq!(seen.unwrap().split('|').collect::<Vec<_>>(), expected);
    }

    #[test]
    fn dates_follow_calendars_eras_and_day_periods() {
        let document = Rc::new(RefCell::new(
            crate::dom::Document::parse_markup("").unwrap(),
        ));
        let mut runtime = ScriptRuntime::new(document);
        let source = r#"
            const T = Date.UTC(2026, 11, 23, 15, 4, 5);
            const show = (locale, options, ...times) => {
                const format = new Intl.DateTimeFormat(locale, { timeZone: "UTC", ...options });
                return times.length ? format.formatRange(...times) : format.format(T);
            };
            const zone = { timeZone: "UTC" };
            [
                show("fa"), show("th"), show("zh-TW-u-ca-roc"), show("fa", { calendar: "gregory" }),
                show("en", { era: "short" }), show("en", { timeZoneName: "short" }),
                show("en", { fractionalSecondDigits: 2 }), show("en", { hour: "numeric", dayPeriod: "long" }),
                show("en", { weekday: "long", hour: "numeric", minute: "numeric" }),
                show("en", { year: "numeric" }, Date.UTC(-300, 0), T),
                show("en", { hour: "numeric", dayPeriod: "long" }, T, T + 3 * 3600000),
                show("fa", { year: "numeric" }, Date.UTC(-300, 6), T),
                new Date(T).toLocaleTimeString("en", { ...zone, era: "short" }),
                new Intl.DateTimeFormat("fa", zone).resolvedOptions().calendar,
                new Intl.DateTimeFormat("th-u-ca-gregory", zone).resolvedOptions().locale,
                Intl.supportedValuesOf("calendar").join(),
            ].join("\n")
        "#;
        let shown = runtime.evaluate_script(source).unwrap();
        let expected = [
            "\u{6f1}\u{6f4}\u{6f0}\u{6f5}/\u{6f1}\u{6f0}/\u{6f2}",
            "23/12/2569",
            "\u{6c11}\u{570b}115/12/23",
            "\u{6f2}\u{6f0}\u{6f2}\u{6f6}/\u{6f1}\u{6f2}/\u{6f2}\u{6f3}",
            "12/23/2026 AD",
            "12/23/2026, UTC",
            "00",
            "3 in the afternoon",
            "Wednesday 3:04 PM",
            "301 BC \u{2013} 2026 AD",
            "3 \u{2013} 6 in the evening",
            "\u{200e}\u{2212}\u{6f9}\u{6f2}\u{6f1} \u{62a}\u{627} \u{6f1}\u{6f4}\u{6f0}\u{6f5}",
            "AD, 3:04:05 PM",
            "persian",
            "th-u-ca-gregory",
            "buddhist,gregory,persian,roc",
        ];
        assert_eq!(shown.lines().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn dates_plurals_and_relative_times_format() {
        let local = 1_705_331_045_000.0;
        let format_date = |options: &DateOptions, local: f64| {
            date_patterns::format(options, local, 0, Some("UTC"))
        };
        let mut date = DateOptions {
            locale: "en-US".to_string(),
            ..DateOptions::default()
        };
        assert_eq!(format_date(&date, local), "1/15/2024");
        date.date_style = Some("full".to_string());
        date.time_style = Some("short".to_string());
        assert_eq!(
            format_date(&date, local),
            "Monday, January 15, 2024 at 3:04 PM"
        );
        let padded = DateOptions {
            locale: "en-US".to_string(),
            hour: Some("2-digit".into()),
            minute: Some("2-digit".into()),
            ..DateOptions::default()
        };
        assert_eq!(format_date(&padded, local - 28_800_000.0), "07:04 AM");
        let german = DateOptions {
            locale: "de-DE".to_string(),
            month: Some("long".into()),
            day: Some("numeric".into()),
            year: Some("numeric".into()),
            ..DateOptions::default()
        };
        assert_eq!(format_date(&german, local), "15. Januar 2024");
        let plural = options("en", NumberStyle::Decimal, 0, 3);
        assert_eq!(
            [1.0, 2.0, 3.0, 11.0, 22.0].map(|n| plural_category(&plural, true, n)),
            ["one", "two", "few", "other", "two"]
        );
        let relative = RelativeOptions {
            number: options("en", NumberStyle::Decimal, 0, 3),
            style: "long",
            auto: true,
        };
        let text = |value, unit| {
            relative_parts(&relative, value, unit).map(|parts| {
                parts
                    .into_iter()
                    .map(|(_, text, _)| text)
                    .collect::<String>()
            })
        };
        assert_eq!(text(-1.0, "day").as_deref(), Some("yesterday"));
        assert_eq!(text(3.0, "hours").as_deref(), Some("in 3 hours"));
        assert_eq!(text(3.0, "decade"), None);
    }

    #[test]
    fn texts_that_start_alike_still_sort_by_their_whole_letters_and_numbers() {
        let mut runtime = ScriptRuntime::with_resources(
            Rc::new(RefCell::new(Document::parse_markup("").unwrap())),
            ResourceBundle::default(),
            AppUrl::parse("https://app.ceri.invalid/").unwrap(),
        );
        runtime
            .execute(
                r#"const order = (locale, options, ...words) =>
                    console.log(words.sort(new Intl.Collator(locale, options).compare).join());
                order('en', {numeric: true}, 'v19', 'v2', 'é110', 'é19');
                order('en', {}, 'ae\u0301', 'aez', 'ae');
                order('zh', {}, 'ze', 'zé');
                console.log(/^\p{Nd}+$/u.test('7٣๔'), /\p{Nd}/u.test('²'));"#,
            )
            .unwrap();
        assert_eq!(
            runtime.logs(),
            ["é19,é110,v2,v19", "ae,ae\u{301},aez", "zé,ze", "true false"]
        );
    }

    #[test]
    fn collators_and_locale_compare_share_locales_and_options() {
        let document = crate::dom::Document::parse_markup("<p></p>").expect("markup parses");
        let mut runtime = ScriptRuntime::with_resources(
            std::rc::Rc::new(std::cell::RefCell::new(document)),
            Default::default(),
            crate::AppUrl::parse("https://app.ceri.invalid/").expect("base URL"),
        );
        runtime.execute(
            r#"
            const text = f => { try { return String(f()); } catch (e) { return `${e.name}: ${e.message}`; } };
            const shown = (...a) => JSON.stringify(new Intl.Collator(...a).resolvedOptions());
            console.log(text(() => ['z', 'ä', 'a'].sort((a, b) => a.localeCompare(b, 'sv'))));
            console.log(text(() => ['z', 'ä', 'a'].sort((a, b) => a.localeCompare(b))));
            console.log('a'.localeCompare('Á', undefined, { sensitivity: 'base' }));
            console.log(shown('sv', { numeric: true, caseFirst: 'upper', sensitivity: 'base' }));
            console.log(shown('de-u-kn'));
            console.log(text(() => new Intl.Collator('en', { sensitivity: 'x' })));
            console.log(text(() => 'a'.localeCompare('b', 'x_')));
            let order = 0;
            for (let i = 0; i < 5000; i++) order += 'item10'.localeCompare('item9', 'en', { numeric: true });
            console.log(order);
            "#,
        )
        .expect("script runs");
        assert_eq!(
            runtime.logs(),
            [
                "a,z,ä",
                "a,ä,z",
                "0",
                r#"{"locale":"sv","usage":"sort","sensitivity":"base","ignorePunctuation":false,"collation":"default","numeric":true,"caseFirst":"upper"}"#,
                r#"{"locale":"de-u-kn","usage":"sort","sensitivity":"variant","ignorePunctuation":false,"collation":"default","numeric":true,"caseFirst":"false"}"#,
                "RangeError: Value x out of range for Intl.Collator options property sensitivity",
                "RangeError: Incorrect locale information provided",
                "5000",
            ]
        );
    }
}
