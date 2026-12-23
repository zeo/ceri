// a compact Intl: number, date, plural, relative-time and collation formatting for English
// and the common European locales, enough for apps that format dates, money and counts

use super::locale::LocaleTag;
use super::numbers::{round_digits, shortest_digits};
use super::object::{JsObject, ObjectClass, new_object};
use super::operations::is_primitive;
use super::*;

mod collation;
mod collation_data;
mod compact_patterns_data;
mod date_patterns;
mod date_patterns_data;
mod relative_patterns_data;

pub(super) use collation::{CaseFirst, Collation, Comparison, Sensitivity, decimal_digit};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Language {
    English,
    German,
    French,
    Spanish,
    Italian,
    Portuguese,
    Dutch,
    Russian,
    Polish,
    Japanese,
    Chinese,
}

fn language(locale: &str) -> Language {
    match locale
        .split(['-', '_'])
        .next()
        .unwrap_or("en")
        .to_ascii_lowercase()
        .as_str()
    {
        "de" => Language::German,
        "fr" => Language::French,
        "es" => Language::Spanish,
        "it" => Language::Italian,
        "pt" => Language::Portuguese,
        "nl" => Language::Dutch,
        "ru" | "uk" => Language::Russian,
        "pl" => Language::Polish,
        "ja" => Language::Japanese,
        "zh" => Language::Chinese,
        _ => Language::English,
    }
}

// the decimal separator a locale writes
pub(super) fn decimal_separator(locale: &str) -> &'static str {
    separators(language(locale)).1
}

// group separator, decimal separator, and whether currency follows the number
fn separators(language: Language) -> (&'static str, &'static str, bool) {
    match language {
        Language::German
        | Language::Spanish
        | Language::Italian
        | Language::Portuguese
        | Language::Dutch => (".", ",", true),
        Language::French => ("\u{202f}", ",", true),
        Language::Russian | Language::Polish => ("\u{a0}", ",", true),
        _ => (",", ".", false),
    }
}

fn currency_symbol(code: &str) -> (String, usize) {
    let (symbol, digits) = match code {
        "USD" => ("$", 2),
        "EUR" => ("€", 2),
        "GBP" => ("£", 2),
        "JPY" => ("¥", 0),
        "CNY" => ("CN¥", 2),
        "INR" => ("₹", 2),
        "KRW" => ("₩", 0),
        "CAD" => ("CA$", 2),
        "AUD" => ("A$", 2),
        "BRL" => ("R$", 2),
        "MXN" => ("MX$", 2),
        "CHF" => ("CHF", 2),
        "SEK" => ("SEK", 2),
        "RUB" => ("RUB", 2),
        "PLN" => ("PLN", 2),
        other => (other, 2),
    };
    (symbol.to_string(), digits)
}

#[derive(Clone, Debug)]
pub(super) enum NumberStyle {
    Decimal,
    Percent,
    Currency(String),
    // a sanctioned unit or two joined by -per-, and short, long or narrow
    Unit(String, &'static str),
}

// english forms of the sanctioned units: short for one and other, long for one and other, then
// narrow
const UNITS: &[(&str, [&str; 5])] = &[
    (
        "acre",
        ["{0} ac", "{0} ac", "{0} acre", "{0} acres", "{0}ac"],
    ),
    (
        "bit",
        ["{0} bit", "{0} bit", "{0} bit", "{0} bits", "{0}bit"],
    ),
    (
        "byte",
        ["{0} byte", "{0} byte", "{0} byte", "{0} bytes", "{0}B"],
    ),
    (
        "celsius",
        [
            "{0}\u{b0}C",
            "{0}\u{b0}C",
            "{0} degree Celsius",
            "{0} degrees Celsius",
            "{0}\u{b0}C",
        ],
    ),
    (
        "centimeter",
        [
            "{0} cm",
            "{0} cm",
            "{0} centimeter",
            "{0} centimeters",
            "{0}cm",
        ],
    ),
    (
        "day",
        ["{0} day", "{0} days", "{0} day", "{0} days", "{0}d"],
    ),
    (
        "degree",
        [
            "{0} deg",
            "{0} deg",
            "{0} degree",
            "{0} degrees",
            "{0}\u{b0}",
        ],
    ),
    (
        "fahrenheit",
        [
            "{0}\u{b0}F",
            "{0}\u{b0}F",
            "{0} degree Fahrenheit",
            "{0} degrees Fahrenheit",
            "{0}\u{b0}",
        ],
    ),
    (
        "fluid-ounce",
        [
            "{0} fl oz",
            "{0} fl oz",
            "{0} fluid ounce",
            "{0} fluid ounces",
            "{0}fl oz",
        ],
    ),
    (
        "foot",
        ["{0} ft", "{0} ft", "{0} foot", "{0} feet", "{0}\u{2032}"],
    ),
    (
        "gallon",
        ["{0} gal", "{0} gal", "{0} gallon", "{0} gallons", "{0}gal"],
    ),
    (
        "gigabit",
        ["{0} Gb", "{0} Gb", "{0} gigabit", "{0} gigabits", "{0}Gb"],
    ),
    (
        "gigabyte",
        ["{0} GB", "{0} GB", "{0} gigabyte", "{0} gigabytes", "{0}GB"],
    ),
    ("gram", ["{0} g", "{0} g", "{0} gram", "{0} grams", "{0}g"]),
    (
        "hectare",
        ["{0} ha", "{0} ha", "{0} hectare", "{0} hectares", "{0}ha"],
    ),
    (
        "hour",
        ["{0} hr", "{0} hr", "{0} hour", "{0} hours", "{0}h"],
    ),
    (
        "inch",
        ["{0} in", "{0} in", "{0} inch", "{0} inches", "{0}\u{2033}"],
    ),
    (
        "kilobit",
        ["{0} kb", "{0} kb", "{0} kilobit", "{0} kilobits", "{0}kb"],
    ),
    (
        "kilobyte",
        ["{0} kB", "{0} kB", "{0} kilobyte", "{0} kilobytes", "{0}kB"],
    ),
    (
        "kilogram",
        ["{0} kg", "{0} kg", "{0} kilogram", "{0} kilograms", "{0}kg"],
    ),
    (
        "kilometer",
        [
            "{0} km",
            "{0} km",
            "{0} kilometer",
            "{0} kilometers",
            "{0}km",
        ],
    ),
    (
        "liter",
        ["{0} L", "{0} L", "{0} liter", "{0} liters", "{0}L"],
    ),
    (
        "megabit",
        ["{0} Mb", "{0} Mb", "{0} megabit", "{0} megabits", "{0}Mb"],
    ),
    (
        "megabyte",
        ["{0} MB", "{0} MB", "{0} megabyte", "{0} megabytes", "{0}MB"],
    ),
    (
        "meter",
        ["{0} m", "{0} m", "{0} meter", "{0} meters", "{0}m"],
    ),
    (
        "microsecond",
        [
            "{0} \u{3bc}s",
            "{0} \u{3bc}s",
            "{0} microsecond",
            "{0} microseconds",
            "{0}\u{3bc}s",
        ],
    ),
    (
        "mile",
        ["{0} mi", "{0} mi", "{0} mile", "{0} miles", "{0}mi"],
    ),
    (
        "mile-scandinavian",
        [
            "{0} smi",
            "{0} smi",
            "{0} mile-scandinavian",
            "{0} miles-scandinavian",
            "{0}smi",
        ],
    ),
    (
        "milliliter",
        [
            "{0} mL",
            "{0} mL",
            "{0} milliliter",
            "{0} milliliters",
            "{0}mL",
        ],
    ),
    (
        "millimeter",
        [
            "{0} mm",
            "{0} mm",
            "{0} millimeter",
            "{0} millimeters",
            "{0}mm",
        ],
    ),
    (
        "millisecond",
        [
            "{0} ms",
            "{0} ms",
            "{0} millisecond",
            "{0} milliseconds",
            "{0}ms",
        ],
    ),
    (
        "minute",
        ["{0} min", "{0} min", "{0} minute", "{0} minutes", "{0}m"],
    ),
    (
        "month",
        ["{0} mth", "{0} mths", "{0} month", "{0} months", "{0}m"],
    ),
    (
        "nanosecond",
        [
            "{0} ns",
            "{0} ns",
            "{0} nanosecond",
            "{0} nanoseconds",
            "{0}ns",
        ],
    ),
    (
        "ounce",
        ["{0} oz", "{0} oz", "{0} ounce", "{0} ounces", "{0}oz"],
    ),
    (
        "percent",
        ["{0}%", "{0}%", "{0} percent", "{0} percent", "{0}%"],
    ),
    (
        "petabyte",
        ["{0} PB", "{0} PB", "{0} petabyte", "{0} petabytes", "{0}PB"],
    ),
    (
        "pound",
        ["{0} lb", "{0} lb", "{0} pound", "{0} pounds", "{0}#"],
    ),
    (
        "second",
        ["{0} sec", "{0} sec", "{0} second", "{0} seconds", "{0}s"],
    ),
    (
        "stone",
        ["{0} st", "{0} st", "{0} stone", "{0} stones", "{0}st"],
    ),
    (
        "terabit",
        ["{0} Tb", "{0} Tb", "{0} terabit", "{0} terabits", "{0}Tb"],
    ),
    (
        "terabyte",
        ["{0} TB", "{0} TB", "{0} terabyte", "{0} terabytes", "{0}TB"],
    ),
    (
        "week",
        ["{0} wk", "{0} wks", "{0} week", "{0} weeks", "{0}w"],
    ),
    (
        "yard",
        ["{0} yd", "{0} yd", "{0} yard", "{0} yards", "{0}yd"],
    ),
    (
        "year",
        ["{0} yr", "{0} yrs", "{0} year", "{0} years", "{0}y"],
    ),
];

fn unit_forms(unit: &str) -> Option<&'static [&'static str; 5]> {
    UNITS
        .iter()
        .find(|(name, _)| *name == unit)
        .map(|(_, forms)| forms)
}

fn is_sanctioned_unit(unit: &str) -> bool {
    unit_forms(unit).is_some()
        || unit
            .split_once("-per-")
            .is_some_and(|(over, under)| unit_forms(over).is_some() && unit_forms(under).is_some())
}

// the pattern a unit formats with, {0} standing for the number
fn unit_pattern(unit: &str, display: &str, one: bool) -> String {
    if let Some(forms) = unit_forms(unit) {
        return match display {
            "long" => forms[2 + usize::from(!one)],
            "narrow" => forms[4],
            _ => forms[usize::from(!one)],
        }
        .to_string();
    }
    let Some((over, under)) = unit.split_once("-per-") else {
        return "{0}".to_string();
    };
    let symbol = |unit: &str| {
        unit_forms(unit).map_or(String::new(), |forms| {
            forms[1].trim_start_matches("{0}").trim_start().to_string()
        })
    };
    let per = match under {
        "hour" => "h".to_string(),
        "minute" => "min".to_string(),
        "second" => "s".to_string(),
        "day" => "d".to_string(),
        "week" => "w".to_string(),
        "month" => "m".to_string(),
        "year" => "y".to_string(),
        other => symbol(other),
    };
    let short = match unit {
        "mile-per-hour" => "mph".to_string(),
        "mile-per-gallon" => "mpg".to_string(),
        _ => format!("{}/{per}", symbol(over)),
    };
    match display {
        "long" => format!(
            "{} per {}",
            unit_pattern(over, "long", one),
            unit_pattern(under, "long", true).trim_start_matches("{0} ")
        ),
        "narrow" => format!("{{0}}{short}"),
        _ => format!("{{0}} {short}"),
    }
}

#[derive(Clone, Debug)]
pub(super) struct NumberOptions {
    locale: String,
    style: NumberStyle,
    minimum_fraction: usize,
    maximum_fraction: usize,
    minimum_integer: usize,
    grouping: bool,
    // integer digits a number needs before it is grouped at all: 4 always, 5 for min2
    grouping_from: usize,
    significant: Option<(usize, usize)>,
    priority: &'static str,
    // Some(true) for long compact names, Some(false) for short ones
    compact: Option<bool>,
    // the power an exponent steps by: 1 for scientific notation, 3 for engineering
    exponent_step: Option<i32>,
    sign: &'static str,
    rounding: &'static str,
    // trailingZeroDisplay: stripIfInteger
    strip_integer_zeros: bool,
    // currencySign: accounting, negatives in parentheses where the locale writes them so
    accounting: bool,
    currency_display: &'static str,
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

// a time zone as a formatter resolves it: UTC for its aliases, a link by the zone it names,
// in CLDR's spelling
pub(super) fn canonical_zone(zone: &str) -> Option<String> {
    if let Some(offset) = offset_zone(zone) {
        return Some(offset);
    }
    let primary = super::tz::primary(zone)?;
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

impl ScriptRuntime {
    // the embedder's zone as an identifier a page can hand back as a timeZone option: its
    // name where that is a zone's, and its offset from UTC now where it is a display name
    fn host_zone_identifier(&self) -> String {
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

#[derive(Clone, Debug, Default)]
pub(super) struct DateOptions {
    locale: String,
    date_style: Option<String>,
    time_style: Option<String>,
    weekday: Option<String>,
    year: Option<String>,
    month: Option<String>,
    day: Option<String>,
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
    // no component or style was asked for
    pub(super) fn is_empty(&self) -> bool {
        self.date_style.is_none()
            && self.time_style.is_none()
            && self.weekday.is_none()
            && self.year.is_none()
            && self.month.is_none()
            && self.day.is_none()
            && self.hour.is_none()
            && self.minute.is_none()
            && self.second.is_none()
            && self.time_zone_name.is_none()
            && self.fractional.is_none()
    }

    // the components toLocaleString and its siblings show by default
    pub(super) fn fill_defaults(&mut self, date: bool, time: bool) {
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
    locale: String,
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

// the pieces a list is joined with: what goes between two items, between the earlier ones of
// more, and before the last of more
fn list_joints(options: &ListOptions) -> (String, String, String) {
    let language = options
        .locale
        .split(['-', '_'])
        .next()
        .unwrap_or("en")
        .to_ascii_lowercase();
    let narrow = options.style == "narrow";
    if options.kind == "unit" {
        return match (language.as_str(), narrow) {
            ("en", true) => (" ".into(), " ".into(), " ".into()),
            _ => (", ".into(), ", ".into(), ", ".into()),
        };
    }
    let disjunction = options.kind == "disjunction";
    let word = match (language.as_str(), disjunction) {
        ("en", false) if options.style == "short" => "&",
        ("en", false) => "and",
        ("en", true) => "or",
        ("de", false) => "und",
        ("de", true) => "oder",
        ("fr", false) => "et",
        ("fr", true) => "ou",
        ("es", false) => "y",
        ("es", true) => "o",
        ("it", false) => "e",
        ("it", true) => "o",
        ("nl", false) => "en",
        ("nl", true) => "of",
        ("pt", false) => "e",
        ("pt", true) => "ou",
        ("pl", false) => "i",
        ("pl", true) => "lub",
        ("uk", false) => "\u{456}",
        ("uk", true) => "\u{430}\u{431}\u{43e}",
        ("ru", false) => "\u{438}",
        ("ru", true) => "\u{438}\u{43b}\u{438}",
        (_, false) => "and",
        (_, true) => "or",
    };
    if language == "en" && narrow && !disjunction {
        return (", ".into(), ", ".into(), ", ".into());
    }
    let pair = format!(" {word} ");
    // english puts a comma before the last item of three or more
    let last = if language == "en" {
        format!(", {word} ")
    } else {
        pair.clone()
    };
    (pair, ", ".into(), last)
}

// the list as pieces of text: each item and the joints between them
fn list_parts(options: &ListOptions, items: &[String]) -> Vec<(&'static str, String)> {
    let (pair, middle, last) = list_joints(options);
    let mut parts = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            let joint = match (items.len(), index == items.len() - 1) {
                (2, _) => &pair,
                (_, true) => &last,
                _ => &middle,
            };
            parts.push(("literal", joint.clone()));
        }
        parts.push(("element", item.clone()));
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
    SupportedLocalesOf,
    // getters that hand back a bound format or compare function
    FormatGetter,
    CompareGetter,
    Select,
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
    let above_half = first > 5 || (first == 5 && rest);
    let half = first == 5 && !rest;
    let last_odd = count
        .checked_sub(1)
        .and_then(|index| digits.get(index))
        .is_some_and(|digit| digit % 2 == 1);
    let up = match mode {
        "ceil" => inexact && !negative,
        "floor" => inexact && negative,
        "expand" => inexact,
        "trunc" => false,
        "halfCeil" => above_half || (half && !negative),
        "halfFloor" => above_half || (half && negative),
        "halfTrunc" => above_half,
        "halfEven" => above_half || (half && last_odd),
        _ => first >= 5,
    };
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
) -> (String, String) {
    let (digits, exponent) = match usize::try_from(exponent - position + 1) {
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
        )
    };
    let Some((minimum, maximum)) = options.significant else {
        return fixed();
    };
    let (digits, exponent) = round_digits_by(digits, exponent, maximum, options.rounding, negative);
    let position = exponent - maximum as i32 + 1;
    let keep = usize::try_from(minimum as i32 - 1 - exponent).unwrap_or(0);
    let significant = || decimal_at(&digits, exponent, position, keep, how);
    match options.priority {
        "morePrecision" if position > fixed_position => fixed(),
        "lessPrecision" if position <= fixed_position => fixed(),
        _ => significant(),
    }
}

// the CLDR compact pattern for a number of 10^power and the first plural count it has, by the
// locale's own rows, its CLDR parent's, its language's or English's
fn compact_pattern(locale: &str, long: bool, power: i32, counts: &[&str]) -> Option<&'static str> {
    use compact_patterns_data::{COMPACT_PARENTS, COMPACT_PATTERNS};
    let subtags: Vec<&str> = locale.split(['-', '_']).take(3).collect();
    let tags = (1..=subtags.len())
        .rev()
        .map(|count| subtags[..count].join("-"));
    let known = |tag: &str| {
        COMPACT_PATTERNS
            .iter()
            .any(|row| row.0.eq_ignore_ascii_case(tag))
    };
    let parent = |tag: &str| {
        COMPACT_PARENTS
            .iter()
            .find(|(child, _)| child.eq_ignore_ascii_case(tag))
            .map(|(_, parent)| parent.to_string())
    };
    let table = tags
        .flat_map(|tag| {
            let parent = parent(&tag);
            [Some(tag), parent]
        })
        .flatten()
        .find(|tag| known(tag))
        .unwrap_or_else(|| "en".to_string());
    let power = u8::try_from(power.min(14)).ok()?;
    let rows: Vec<_> = COMPACT_PATTERNS
        .iter()
        .filter(|row| row.0.eq_ignore_ascii_case(&table) && row.2 == power)
        .collect();
    let display = if long && rows.iter().any(|row| row.1 == "long") {
        "long"
    } else {
        "short"
    };
    counts
        .iter()
        .find_map(|count| rows.iter().find(|row| row.1 == display && row.3 == *count))
        .map(|row| row.4)
}

// a compact pattern's text beside the number: the spaces at its ends as literals and the name
// between them, spaces and all, as the compact part
fn push_compact_affix(affix: &str, parts: &mut Vec<(&'static str, String)>) {
    let name = affix.trim();
    let start = affix.find(name).unwrap_or(0);
    let pieces = [
        ("literal", &affix[..start]),
        ("compact", name),
        ("literal", &affix[start + name.len()..]),
    ];
    for (kind, text) in pieces.into_iter().filter(|(_, text)| !text.is_empty()) {
        parts.push((kind, text.to_string()));
    }
}

// a currency as the display option names it
fn currency_text(code: &str, display: &str) -> String {
    let symbol = currency_symbol(code).0;
    match display {
        "code" => code.to_string(),
        "narrowSymbol" => match symbol.as_str() {
            "CA$" | "A$" | "MX$" | "US$" => "$".to_string(),
            "CN\u{a5}" => "\u{a5}".to_string(),
            _ => symbol,
        },
        _ => symbol,
    }
}

fn push_grouped_integer(
    integer: &str,
    separator: &str,
    indian: bool,
    parts: &mut Vec<(&'static str, String)>,
) {
    // indian grouping keeps three digits at the end and pairs before them
    if indian && integer.len() > 3 {
        let (head, tail) = integer.split_at(integer.len() - 3);
        let first = head.len() % 2;
        let mut start = 0;
        if first > 0 {
            parts.push(("integer", head[..first].to_string()));
            start = first;
        }
        while start < head.len() {
            if start > 0 {
                parts.push(("group", separator.to_string()));
            }
            parts.push(("integer", head[start..start + 2].to_string()));
            start += 2;
        }
        parts.push(("group", separator.to_string()));
        parts.push(("integer", tail.to_string()));
        return;
    }
    let mut start = 0;
    let first_len = integer.len() % 3;
    if first_len > 0 {
        parts.push(("integer", integer[..first_len].to_string()));
        start = first_len;
    }
    while start < integer.len() {
        if start > 0 {
            parts.push(("group", separator.to_string()));
        }
        parts.push(("integer", integer[start..start + 3].to_string()));
        start += 3;
    }
}

pub(super) fn format_number_parts(
    options: &NumberOptions,
    value: f64,
) -> Vec<(&'static str, String)> {
    let language = language(&options.locale);
    let (group_separator, decimal, currency_after) = separators(language);
    if value.is_nan() {
        return vec![("nan", "NaN".to_string())];
    }
    let scaled = if matches!(options.style, NumberStyle::Percent) {
        value * 100.0
    } else {
        value
    };
    let mut body_parts = Vec::new();
    let mut exponent_parts = None;
    if scaled.is_infinite() {
        body_parts.push(("infinity", "∞".to_string()));
    } else {
        let (digits, exponent) = if scaled == 0.0 {
            (vec![0], 0)
        } else {
            shortest_digits(scaled.abs())
        };
        let below_zero = scaled.is_sign_negative();
        let (mut integer, mut fraction) = rounded(options, &digits, exponent, below_zero);
        if let Some(step) = options.exponent_step {
            let mut power = if scaled == 0.0 {
                0
            } else {
                exponent - exponent.rem_euclid(step)
            };
            (integer, fraction) = rounded(options, &digits, exponent - power, below_zero);
            // a carry such as 9.9999 to 10 moves the exponent on
            if scaled != 0.0 && integer.len() as i32 > exponent - power + 1 {
                power = exponent + 1 - (exponent + 1).rem_euclid(step);
                (integer, fraction) = rounded(options, &digits, exponent - power, below_zero);
            }
            exponent_parts = Some(power);
        }
        let mut affixes = None;
        if let (Some(long), false) = (options.compact, scaled == 0.0) {
            let mut magnitude = exponent;
            let mut carried = false;
            loop {
                let pattern = compact_pattern(&options.locale, long, magnitude, &["other"])
                    .filter(|pattern| *pattern != "0");
                let shift = pattern.map_or(0, |pattern| {
                    magnitude.min(14) - pattern.matches('0').count() as i32 + 1
                });
                (integer, fraction) = rounded(options, &digits, exponent - shift, below_zero);
                // rounding can carry into the next size up, 999,999 becoming 1M and not 1000K
                let rounded_magnitude = integer.len() as i32 - 1 + shift;
                if !carried && integer != "0" && rounded_magnitude > magnitude {
                    magnitude = rounded_magnitude;
                    carried = true;
                    continue;
                }
                let Some(pattern) = pattern else {
                    break;
                };
                let shown: f64 = format!("{integer}.{fraction}0").parse().unwrap_or(0.0);
                let plural = PluralOptions {
                    locale: options.locale.clone(),
                    ordinal: false,
                };
                let category = plural_category(&plural, shown);
                let counts: &[&str] = if shown == 1.0 && fraction.is_empty() {
                    &["1", category, "other"]
                } else {
                    &[category, "other"]
                };
                let pattern =
                    compact_pattern(&options.locale, long, magnitude, counts).unwrap_or(pattern);
                affixes = Some(match (pattern.find('0'), pattern.rfind('0')) {
                    (Some(start), Some(end)) => (&pattern[..start], &pattern[end + 1..], true),
                    _ => ("", pattern, false),
                });
                break;
            }
        }
        if options.strip_integer_zeros && fraction.bytes().all(|digit| digit == b'0') {
            fraction.clear();
        }
        let shows_number = affixes.is_none_or(|(_, _, number)| number);
        if let Some((prefix, _, _)) = affixes {
            push_compact_affix(prefix, &mut body_parts);
        }
        let integer = format!("{integer:0>width$}", width = options.minimum_integer);
        if shows_number && options.grouping && integer.len() >= options.grouping_from {
            let mut subtags = options.locale.split(['-', '_']);
            let indian = subtags
                .next()
                .is_some_and(|language| language.eq_ignore_ascii_case("hi"))
                || subtags.any(|subtag| subtag.eq_ignore_ascii_case("in"));
            push_grouped_integer(&integer, group_separator, indian, &mut body_parts);
        } else if shows_number {
            body_parts.push(("integer", integer));
        }
        if shows_number && !fraction.is_empty() {
            body_parts.push(("decimal", decimal.to_string()));
            body_parts.push(("fraction", fraction));
        }
        if let Some((_, suffix, _)) = affixes {
            push_compact_affix(suffix, &mut body_parts);
        }
        if let Some(power) = exponent_parts {
            body_parts.push(("exponentSeparator", "E".to_string()));
            if power < 0 {
                body_parts.push(("exponentMinusSign", "-".to_string()));
            }
            body_parts.push(("exponentInteger", power.unsigned_abs().to_string()));
        }
    }
    let has_nonzero = body_parts.iter().any(|(kind, part)| {
        matches!(*kind, "integer" | "fraction" | "infinity")
            && part.bytes().any(|byte| byte != b'0')
    });
    let negative = scaled.is_sign_negative();
    let sign = match options.sign {
        "never" => None,
        "always" => Some(negative),
        "exceptZero" => has_nonzero.then_some(negative),
        "negative" => (negative && has_nonzero).then_some(true),
        _ => negative.then_some(true),
    };
    let parenthesized = sign == Some(true)
        && options.accounting
        && matches!(options.style, NumberStyle::Currency(_))
        && matches!(language, Language::English);
    let mut parts = Vec::with_capacity(body_parts.len() + 4);
    match sign {
        _ if parenthesized => parts.push(("literal", "(".to_string())),
        Some(true) => parts.push(("minusSign", "-".to_string())),
        Some(false) => parts.push(("plusSign", "+".to_string())),
        None => {}
    }
    if let NumberStyle::Currency(code) = &options.style
        && !currency_after
    {
        let text = currency_text(code, options.currency_display);
        // a currency that ends in a letter is spaced from the digits
        let spaced = text.chars().last().is_some_and(char::is_alphabetic);
        parts.push(("currency", text));
        if spaced {
            parts.push(("literal", "\u{a0}".to_string()));
        }
    }
    parts.extend(body_parts);
    match &options.style {
        NumberStyle::Decimal => {}
        NumberStyle::Percent => match language {
            Language::English | Language::Japanese | Language::Chinese => {
                parts.push(("percentSign", "%".to_string()));
            }
            Language::French => {
                parts.push(("literal", "\u{202f}".to_string()));
                parts.push(("percentSign", "%".to_string()));
            }
            _ => {
                parts.push(("literal", "\u{a0}".to_string()));
                parts.push(("percentSign", "%".to_string()));
            }
        },
        NumberStyle::Currency(code) if currency_after => {
            parts.push(("literal", "\u{a0}".to_string()));
            parts.push(("currency", currency_text(code, options.currency_display)));
        }
        NumberStyle::Currency(_) => {}
        NumberStyle::Unit(unit, display) => {
            let one = !parts.iter().any(|(kind, _)| *kind == "fraction")
                && parts
                    .iter()
                    .filter(|(kind, _)| matches!(*kind, "integer" | "group"))
                    .map(|(_, text)| text.as_str())
                    .eq(["1"]);
            let pattern = unit_pattern(unit, display, one);
            let suffix = pattern.trim_start_matches("{0}");
            if let Some(name) = suffix.strip_prefix(' ') {
                parts.push(("literal", " ".to_string()));
                parts.push(("unit", name.to_string()));
            } else if !suffix.is_empty() {
                parts.push(("unit", suffix.to_string()));
            }
        }
    }
    if parenthesized {
        parts.push(("literal", ")".to_string()));
    }
    parts
}

// both ends with their source, an affix they share past one character said once as icu does,
// and spaces around the dash when an affix repeats
fn format_number_range_parts(
    options: &NumberOptions,
    start: f64,
    end: f64,
) -> Vec<(&'static str, String, &'static str)> {
    let ends = [start, end].map(|value| format_number_parts(options, value));
    let text = |parts: &[(&'static str, String)]| {
        parts
            .iter()
            .map(|(_, value)| value.as_str())
            .collect::<String>()
    };
    if text(&ends[0]) == text(&ends[1]) {
        return std::iter::once(("approximatelySign", "~".to_string(), "shared"))
            .chain(
                ends[0]
                    .iter()
                    .map(|(kind, value)| (*kind, value.clone(), "shared")),
            )
            .collect();
    }
    let core = |kind: &str| {
        !matches!(
            kind,
            "minusSign" | "plusSign" | "currency" | "percentSign" | "unit" | "literal"
        )
    };
    let split = |parts: &[(&'static str, String)]| {
        let first = parts
            .iter()
            .position(|(kind, _)| core(kind))
            .unwrap_or(parts.len());
        let last = parts
            .iter()
            .rposition(|(kind, _)| core(kind))
            .map_or(first, |last| last + 1);
        (first, last.max(first))
    };
    let [(start_first, start_last), (end_first, end_last)] = [split(&ends[0]), split(&ends[1])];
    let shared = |one: &[(&'static str, String)], other: &[(&'static str, String)]| {
        text(one) == text(other) && text(one).chars().count() > 1
    };
    let shared_prefix = shared(&ends[0][..start_first], &ends[1][..end_first]);
    let shared_suffix = shared(&ends[0][start_last..], &ends[1][end_last..]);
    let repeats = |range: &[(&'static str, String)]| !range.is_empty();
    let spaced = (!shared_prefix
        && (repeats(&ends[0][..start_first]) || repeats(&ends[1][..end_first])))
        || (!shared_suffix && (repeats(&ends[0][start_last..]) || repeats(&ends[1][end_last..])))
        || ends
            .iter()
            .flatten()
            .any(|(kind, _)| matches!(*kind, "compact" | "exponentSeparator"));
    let tag = |parts: &[(&'static str, String)], source: &'static str| {
        parts
            .iter()
            .map(move |(kind, value)| (*kind, value.clone(), source))
            .collect::<Vec<_>>()
    };
    let mut out = Vec::new();
    out.extend(tag(
        &ends[0][..start_first],
        if shared_prefix {
            "shared"
        } else {
            "startRange"
        },
    ));
    out.extend(tag(&ends[0][start_first..start_last], "startRange"));
    if !shared_suffix {
        out.extend(tag(&ends[0][start_last..], "startRange"));
    }
    out.push((
        "literal",
        if spaced { " \u{2013} " } else { "\u{2013}" }.to_string(),
        "shared",
    ));
    if !shared_prefix {
        out.extend(tag(&ends[1][..end_first], "endRange"));
    }
    out.extend(tag(&ends[1][end_first..end_last], "endRange"));
    out.extend(tag(
        &ends[1][end_last..],
        if shared_suffix { "shared" } else { "endRange" },
    ));
    out
}

pub(super) fn format_number(options: &NumberOptions, value: f64) -> String {
    let mut text = String::new();
    for (_, part) in format_number_parts(options, value) {
        text.push_str(&part);
    }
    text
}

fn plural_category(options: &PluralOptions, value: f64) -> &'static str {
    let integer = value.fract() == 0.0;
    let n = value.abs();
    if options.ordinal {
        if language(&options.locale) != Language::English {
            return "other";
        }
        let (ten, hundred) = (n % 10.0, n % 100.0);
        return if ten == 1.0 && hundred != 11.0 {
            "one"
        } else if ten == 2.0 && hundred != 12.0 {
            "two"
        } else if ten == 3.0 && hundred != 13.0 {
            "few"
        } else {
            "other"
        };
    }
    // CLDR gives pt-PT the English rule and Brazilian Portuguese the French one
    let portugal = options.locale.to_ascii_lowercase().starts_with("pt-pt");
    match language(&options.locale) {
        Language::French | Language::Portuguese if !portugal => {
            if n < 2.0 {
                "one"
            } else {
                "other"
            }
        }
        Language::Japanese | Language::Chinese => "other",
        Language::Russian if integer => {
            let (ten, hundred) = (n % 10.0, n % 100.0);
            if ten == 1.0 && hundred != 11.0 {
                "one"
            } else if (2.0..=4.0).contains(&ten) && !(12.0..=14.0).contains(&hundred) {
                "few"
            } else {
                "many"
            }
        }
        Language::Polish if integer => {
            let (ten, hundred) = (n % 10.0, n % 100.0);
            if n == 1.0 {
                "one"
            } else if (2.0..=4.0).contains(&ten) && !(12.0..=14.0).contains(&hundred) {
                "few"
            } else {
                "many"
            }
        }
        Language::Russian | Language::Polish => "other",
        _ => {
            if n == 1.0 && integer {
                "one"
            } else {
                "other"
            }
        }
    }
}

// a value said relative to now, as parts whose flag marks the number; none for an unknown unit
fn relative_parts(
    options: &RelativeOptions,
    value: f64,
    unit: &str,
) -> Option<Vec<(&'static str, String, bool)>> {
    use relative_patterns_data::{RELATIVE_PATTERNS, RELATIVE_PHRASES};
    let unit = unit.strip_suffix('s').unwrap_or(unit);
    if !matches!(
        unit,
        "second" | "minute" | "hour" | "day" | "week" | "month" | "quarter" | "year"
    ) {
        return None;
    }
    let locale = &options.number.locale;
    let language = locale.split(['-', '_']).next().unwrap_or("en");
    // the locale itself, then its language, then english
    let chain = [locale.as_str(), language, "en"];
    let style = options.style;
    if options.auto && value.fract() == 0.0 && (-2.0..=2.0).contains(&value) {
        let wanted = value as i8;
        let phrase = chain.iter().find_map(|tag| {
            RELATIVE_PHRASES
                .iter()
                .find(|row| {
                    row.0.eq_ignore_ascii_case(tag)
                        && (row.1, row.2, row.3) == (style, unit, wanted)
                })
                .map(|row| row.4)
        });
        if let Some(phrase) = phrase {
            return Some(vec![("literal", phrase.to_string(), false)]);
        }
    }
    let future = !value.is_sign_negative();
    let plural = PluralOptions {
        locale: locale.clone(),
        ordinal: false,
    };
    let category = plural_category(&plural, value.abs());
    let pattern = [category, "other"].iter().find_map(|count| {
        chain.iter().find_map(|tag| {
            RELATIVE_PATTERNS
                .iter()
                .find(|row| {
                    row.0.eq_ignore_ascii_case(tag)
                        && (row.1, row.2, row.3, row.4) == (style, unit, future, *count)
                })
                .map(|row| row.5)
        })
    })?;
    let (before, after) = pattern.split_once("{0}").unwrap_or((pattern, ""));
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
        let text = match value {
            Value::Undefined => return Ok(self.locale.clone()),
            Value::String(text) => text.to_string(),
            Value::Number(_) | Value::Bool(_) => return Ok(self.locale.clone()),
            Value::Array(list) => {
                let Some(first) = list.borrow().first().cloned() else {
                    return Ok(self.locale.clone());
                };
                self.coerce_string(first)?.to_string()
            }
            other => self.coerce_string(other.clone())?,
        };
        match LocaleTag::parse(&text) {
            Some(tag) => Ok(tag.tag()),
            None => Err(self.invalid_locale()),
        }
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

    pub(super) fn number_options(
        &mut self,
        locales: &Value,
        options: &Value,
    ) -> Result<NumberOptions, ScriptError> {
        let locale = self.locale_argument(locales)?;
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
                Some(code) => NumberStyle::Currency(code.to_ascii_uppercase()),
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
                let digits = currency_symbol(code).1;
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
        let default_grouping = (true, compact.is_some());
        let (grouping, min2) = match grouping_value {
            Value::Undefined => default_grouping,
            Value::Bool(true) => (true, false),
            value if !value.truthy() => (false, false),
            value => match self.coerce_string(value)?.as_str() {
                "min2" => (true, true),
                "auto" | "always" => (true, false),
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
            grouping,
            grouping_from: if min2 { 5 } else { 4 },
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
        let mut result = DateOptions {
            locale: self.locale_argument(locales)?,
            ..DateOptions::default()
        };
        let numeric: &[&str] = &["numeric", "2-digit"];
        let text_or_numeric: &[&str] = &["numeric", "2-digit", "narrow", "short", "long"];
        let styles: &[&str] = &["full", "long", "medium", "short"];
        result.weekday = self.date_option(options, "weekday", &["narrow", "short", "long"])?;
        result.year = self.date_option(options, "year", numeric)?;
        result.month = self.date_option(options, "month", text_or_numeric)?;
        result.day = self.date_option(options, "day", numeric)?;
        result.hour = self.date_option(options, "hour", numeric)?;
        result.minute = self.date_option(options, "minute", numeric)?;
        result.second = self.date_option(options, "second", numeric)?;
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
        result.date_style = self.date_option(options, "dateStyle", styles)?;
        result.time_style = self.date_option(options, "timeStyle", styles)?;
        if !is_primitive(options) {
            result.hour12 = match self.get_property(options, "hour12")? {
                Value::Undefined => None,
                value => Some(value.truthy()),
            };
            result.hour_cycle =
                self.date_option(options, "hourCycle", &["h11", "h12", "h23", "h24"])?;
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
            if let Some(zone) = self.option_text(options, "timeZone")? {
                result.zone = Some(match canonical_zone(&zone) {
                    Some(zone) => zone,
                    None => {
                        return Err(
                            self.range_error(format!("Invalid time zone specified: {zone}"))
                        );
                    }
                });
            }
        }
        let components = result.weekday.is_some()
            || result.year.is_some()
            || result.month.is_some()
            || result.day.is_some()
            || result.hour.is_some()
            || result.minute.is_some()
            || result.second.is_some()
            || result.time_zone_name.is_some()
            || result.fractional.is_some();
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
            None => self.time_zone.name(time),
        };
        (local, offset, zone)
    }

    // two times as one range the way icu writes it in english: fields both share above the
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
            let (year, month, day) = super::dates::civil_from_days(days);
            let within = local - days * 86_400_000.0;
            [
                year,
                month,
                day,
                (within / 3_600_000.0).floor(),
                (within / 60_000.0).floor() % 60.0,
                (within / 1000.0).floor() % 60.0,
            ]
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
        out.push(("literal", " \u{2013} ".to_string(), "shared"));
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
    fn intl_number(&mut self, value: Value) -> Result<f64, ScriptError> {
        match value {
            Value::BigInt(big) => Ok(big.to_string_radix(10).parse().unwrap_or(f64::NAN)),
            other => self.coerce_number(other),
        }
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
                let options = self.date_options(&first, &second)?;
                let prototype = self.intrinsics.intl_prototypes[1].clone();
                Ok(self.intl_object(IntlState::Date(Rc::new(options)), prototype))
            }
            M::CollatorConstructor => {
                let options = self.collator_options(&first, &second)?;
                let prototype = self.intrinsics.intl_prototypes[2].clone();
                Ok(self.intl_object(IntlState::Collator(Rc::new(options)), prototype))
            }
            M::PluralRulesConstructor => {
                let locale = self.locale_argument(&first)?;
                let ordinal = self.option_text(&second, "type")?.as_deref() == Some("ordinal");
                let prototype = self.intrinsics.intl_prototypes[3].clone();
                Ok(self.intl_object(
                    IntlState::Plural(Rc::new(PluralOptions { locale, ordinal })),
                    prototype,
                ))
            }
            M::RelativeTimeFormatConstructor => {
                let number = self.number_options(&first, &Value::Undefined)?;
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
                    Value::Array(list) => list.borrow().to_vec(),
                    _ => {
                        return Err(
                            self.type_error("Iterable yielded a value which is not a string")
                        );
                    }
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
                let parts = list_parts(&options, &items);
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
            M::GetCanonicalLocales | M::SupportedLocalesOf => {
                let list = match &first {
                    Value::Undefined => Vec::new(),
                    Value::Array(list) => list.borrow().to_vec(),
                    other => vec![other.clone()],
                };
                let mut locales = Vec::new();
                for value in list {
                    locales.push(Value::String(self.coerce_string(value)?.into()));
                }
                Ok(Self::new_array(locales))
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
                if matches!(first, Value::Undefined) || matches!(second, Value::Undefined) {
                    return Err(self.type_error("start and end are required"));
                }
                let start = self.intl_number(first)?;
                let end = self.intl_number(second)?;
                if start.is_nan() || end.is_nan() {
                    return Err(self.range_error("Invalid range"));
                }
                let parts = format_number_range_parts(&options, start, end);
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
                Ok(Value::String(plural_category(&options, number).into()))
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
                    ("numberingSystem".to_string(), Value::String("latn".into())),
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
                let grouping = match (options.grouping, options.grouping_from) {
                    (false, _) => Value::Bool(false),
                    (true, 5) => Value::String("min2".into()),
                    (true, _) => Value::String("auto".into()),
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
                entries.push(("roundingIncrement".to_string(), Value::Number(1.0)));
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
                    ("calendar".to_string(), Value::String("gregory".into())),
                    ("numberingSystem".to_string(), Value::String("latn".into())),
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
                let defaulted = options.is_empty();
                let fields = [
                    ("weekday", &options.weekday),
                    ("year", &options.year),
                    ("month", &options.month),
                    ("day", &options.day),
                    ("hour", &options.hour),
                    ("minute", &options.minute),
                    ("second", &options.second),
                    ("timeZoneName", &options.time_zone_name),
                    ("dateStyle", &options.date_style),
                    ("timeStyle", &options.time_style),
                ];
                for (name, value) in fields {
                    let shown = match value {
                        Some(value) => Some(value.clone()),
                        None if defaulted && matches!(name, "year" | "month" | "day") => {
                            Some("numeric".to_string())
                        }
                        None => None,
                    };
                    if let Some(shown) = shown {
                        entries.push((name.to_string(), Value::String(shown.into())));
                    }
                }
                if let Some(digits) = options.fractional {
                    entries.push((
                        "fractionalSecondDigits".to_string(),
                        Value::Number(f64::from(digits)),
                    ));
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
                ("numberingSystem".to_string(), Value::String("latn".into())),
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
            _ => vec![(
                "locale".to_string(),
                Value::String(self.locale.as_str().into()),
            )],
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
            grouping: true,
            grouping_from: 4,
            significant: None,
            priority: "auto",
            compact: None,
            exponent_step: None,
            sign: "auto",
            rounding: "halfExpand",
            strip_integer_zeros: false,
            accounting: false,
            currency_display: "symbol",
        }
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
        let plural = PluralOptions {
            locale: "en".to_string(),
            ordinal: true,
        };
        assert_eq!(
            [1.0, 2.0, 3.0, 11.0, 22.0].map(|n| plural_category(&plural, n)),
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
