// Intl.DateTimeFormat's patterns: the options become a CLDR skeleton the way V8 builds one,
// the skeleton's best pattern comes from the tables tools/date_patterns.py takes from ICU, and
// the pattern formats a wall clock time into typed parts

use super::DateOptions;
use super::date_patterns_data::{DATE_LOCALES, DATE_SKELETONS, STRINGS, TIME_SKELETONS};
use super::number_format::{digits_in, minus_sign};

const WEEKDAY_STYLES: [&str; 4] = ["", "narrow", "short", "long"];
const YEAR_STYLES: [&str; 3] = ["", "2-digit", "numeric"];
const MONTH_STYLES: [&str; 6] = ["", "2-digit", "numeric", "narrow", "short", "long"];
const DAY_STYLES: [&str; 3] = ["", "2-digit", "numeric"];
const NAME_STYLES: [&str; 3] = ["narrow", "short", "long"];
const ZONE_STYLES: [&str; 7] = [
    "",
    "short",
    "long",
    "shortOffset",
    "longOffset",
    "shortGeneric",
    "longGeneric",
];

// where each kind of string starts in a locale's row
const TIMES: usize = DATE_SKELETONS;
const GLUE: usize = TIMES + TIME_SKELETONS;
const DEFAULT_HOUR: usize = GLUE + 6;
const DATE_STYLES: usize = DEFAULT_HOUR + 1;
const TIME_STYLES: usize = DATE_STYLES + 4;
const MONTHS: usize = TIME_STYLES + 4;
const WEEKDAYS: usize = MONTHS + 6 * 12;
const PERIODS: usize = WEEKDAYS + 8 * 7;
const DAY_PERIODS: usize = PERIODS + 2;
const ERAS: usize = DAY_PERIODS + 3 * 26;
const DIGITS: usize = ERAS + 6;
const GMT: usize = DIGITS + 1;
const RANGES: usize = GMT + 10;

use super::zone_names::zone_name;

pub(super) struct Part {
    pub(super) kind: &'static str,
    pub(super) value: String,
}

thread_local! {
    static SPLIT: Vec<&'static str> = STRINGS.split('\u{1f}').collect();
}

struct Locale {
    row: &'static [u16],
}

impl Locale {
    fn text(&self, index: usize) -> &'static str {
        SPLIT.with(|strings| strings[usize::from(self.row[index])])
    }
}

// the generated gregorian row closest to a requested tag: the same language and region, then
// the language's first listed region, then American English
fn closest(requested: &str) -> &'static str {
    let requested = requested.split("-u-").next().unwrap_or("en");
    let mut parts = requested.split(['-', '_']);
    let language = parts.next().unwrap_or("en").to_ascii_lowercase();
    let mut script = String::new();
    let mut region = String::new();
    for part in parts {
        if part.len() == 4 && part.chars().all(|c| c.is_ascii_alphabetic()) {
            script = part.to_ascii_lowercase();
        } else if part.len() == 2 || (part.len() == 3 && part.chars().all(|c| c.is_ascii_digit())) {
            region = part.to_ascii_uppercase();
        }
    }
    if language == "zh" && region.is_empty() && script == "hant" {
        region = "TW".to_string();
    }
    let wanted = format!("{language}-{region}");
    DATE_LOCALES
        .iter()
        .find(|(id, _)| *id == wanted)
        .or_else(|| {
            DATE_LOCALES
                .iter()
                .find(|(id, _)| id.split('-').next() == Some(language.as_str()))
        })
        .unwrap_or(&DATE_LOCALES[0])
        .0
}

fn row(id: &str, calendar: &str) -> Option<&'static [u16]> {
    let matches = |found: &str| match found.split_once("-u-ca-") {
        Some((base, named)) => base == id && named == calendar,
        None => found == id && calendar == "gregory",
    };
    DATE_LOCALES
        .iter()
        .find(|(found, _)| matches(found))
        .map(|(_, row)| *row)
}

fn locale(options: &DateOptions) -> Locale {
    let id = closest(&options.locale);
    let row = row(id, options.calendar.name()).or_else(|| row(id, "gregory"));
    Locale {
        row: row.unwrap_or(DATE_LOCALES[0].1),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::script) enum Calendar {
    #[default]
    Gregory,
    Buddhist,
    Persian,
    Roc,
}

// a day in a calendar, its month counted from 0
pub(super) struct CalendarDay {
    pub(super) current_era: bool,
    pub(super) year: i64,
    pub(super) month: usize,
    pub(super) day: i64,
}

impl Calendar {
    pub(in crate::script) const ALL: [Self; 4] =
        [Self::Buddhist, Self::Gregory, Self::Persian, Self::Roc];

    pub(in crate::script) fn name(self) -> &'static str {
        match self {
            Self::Gregory => "gregory",
            Self::Buddhist => "buddhist",
            Self::Persian => "persian",
            Self::Roc => "roc",
        }
    }

    // the calendar of a name, where the locale has patterns for it
    pub(super) fn named(name: &str, locale: &str) -> Option<Self> {
        let id = closest(locale);
        Self::ALL.into_iter().find(|calendar| {
            calendar.name().eq_ignore_ascii_case(name) && row(id, calendar.name()).is_some()
        })
    }

    pub(in crate::script) fn of_locale(locale: &str) -> Self {
        match closest(locale).split('-').next() {
            Some("fa") => Self::Persian,
            Some("th") => Self::Buddhist,
            _ => Self::Gregory,
        }
    }

    // the day a count of days since 1970 falls on
    pub(super) fn day(self, days: f64) -> CalendarDay {
        if self == Self::Persian {
            return persian_day(days as i64);
        }
        // icu keeps these two julian up to october 1582, and the gregorian calendar proleptic
        let julian = self != Self::Gregory && days < -141_427.0;
        let (year, month, day) = if julian {
            julian_day(days as i64)
        } else {
            let (year, month, day) = super::super::dates::civil_from_days(days);
            (year as i64, month as usize, day as i64)
        };
        let since = match self {
            Self::Buddhist => year + 543,
            Self::Roc => year - 1911,
            _ => year,
        };
        let current_era = since > 0 || self == Self::Buddhist;
        CalendarDay {
            current_era,
            year: if current_era { since } else { 1 - since },
            month,
            day,
        }
    }
}

fn julian_day(days: i64) -> (i64, usize, i64) {
    // days since 1 march of the year 0
    let days = days + 719_470;
    let cycle = days.div_euclid(1461);
    let within = days.rem_euclid(1461);
    let year = (within - within / 1460) / 365;
    let of_year = within - 365 * year;
    let shifted = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted + 2) / 5 + 1;
    let month = (shifted + 2) % 12;
    let year = cycle * 4 + year + i64::from(month < 2);
    (year, month as usize, day)
}

// the leap years the 33-year rule puts one year late, from icu's persian calendar
const PERSIAN_COMMON: [i64; 78] = [
    1502, 1601, 1634, 1667, 1700, 1733, 1766, 1799, 1832, 1865, 1898, 1931, 1964, 1997, 2030, 2059,
    2063, 2096, 2129, 2158, 2162, 2191, 2195, 2224, 2228, 2257, 2261, 2290, 2294, 2323, 2327, 2356,
    2360, 2389, 2393, 2422, 2426, 2455, 2459, 2488, 2492, 2521, 2525, 2554, 2558, 2587, 2591, 2620,
    2624, 2653, 2657, 2686, 2690, 2719, 2723, 2748, 2752, 2756, 2781, 2785, 2789, 2818, 2822, 2847,
    2851, 2855, 2880, 2884, 2888, 2913, 2917, 2921, 2946, 2950, 2954, 2979, 2983, 2987,
];

fn persian_day(days: i64) -> CalendarDay {
    // 1 farvardin of the year 1 is julian day 1948320
    let since = days + 2_440_588 - 1_948_320;
    let corrected = |year: i64| PERSIAN_COMMON.binary_search(&year).is_ok();
    let mut year = (33 * since + 3).div_euclid(12_053) + 1;
    let first = 365 * (year - 1) + (8 * year + 21).div_euclid(33);
    let mut of_year = since - first + i64::from(corrected(year - 1));
    if of_year == 365 && corrected(year) {
        year += 1;
        of_year = 0;
    }
    let (month, day) = if of_year < 216 {
        (of_year / 31, of_year % 31 + 1)
    } else {
        ((of_year - 6) / 30, (of_year - 6) % 30 + 1)
    };
    CalendarDay {
        current_era: true,
        year,
        month: month as usize,
        day,
    }
}

fn position<const N: usize>(styles: [&str; N], value: Option<&str>) -> usize {
    value
        .and_then(|value| styles.iter().position(|style| *style == value))
        .unwrap_or(0)
}

fn default_letter(locale: &Locale) -> char {
    locale
        .text(DEFAULT_HOUR)
        .chars()
        .find(|c| matches!(c, 'h' | 'H' | 'K' | 'k'))
        .unwrap_or('h')
}

// whether a request's hours are on a twelve-hour clock: hour12 decides, then hourCycle, then
// the locale
fn twelve_hour(options: &DateOptions, locale: &Locale) -> bool {
    match (options.hour12, options.hour_cycle.as_deref()) {
        (Some(twelve), _) => twelve,
        (None, Some(cycle)) => matches!(cycle, "h11" | "h12"),
        (None, None) => matches!(default_letter(locale), 'h' | 'K'),
    }
}

// the hour letter an explicit hourCycle asks for, which replaces the pattern's own
fn cycle_letter(options: &DateOptions) -> Option<char> {
    if options.hour12.is_some() {
        return None;
    }
    match options.hour_cycle.as_deref() {
        Some("h11") => Some('K'),
        Some("h12") => Some('h'),
        Some("h23") => Some('H'),
        Some("h24") => Some('k'),
        _ => None,
    }
}

fn hour_letter(options: &DateOptions, locale: &Locale) -> char {
    if let Some(letter) = cycle_letter(options) {
        return letter;
    }
    let default = default_letter(locale);
    match (twelve_hour(options, locale), default) {
        (true, 'h' | 'K') | (false, 'H' | 'k') => default,
        (true, _) => 'h',
        (false, _) => 'H',
    }
}

// the components the locale's pattern shows and their styles, for resolvedOptions
pub(super) fn components(options: &DateOptions) -> Vec<(&'static str, &'static str)> {
    let pattern = pattern(options, &locale(options));
    let mut found = Vec::new();
    for (index, run) in pattern.split('\'').enumerate() {
        if index % 2 == 1 {
            continue;
        }
        for letters in run.as_bytes().chunk_by(|one, other| one == other) {
            let name = match letters[0] {
                b'E' | b'c' => "weekday",
                b'y' => "year",
                b'M' | b'L' => "month",
                b'd' => "day",
                b'B' => "dayPeriod",
                b'h' | b'H' | b'k' | b'K' => "hour",
                b'm' => "minute",
                b's' => "second",
                _ => continue,
            };
            let style = match (name, letters.len()) {
                ("dayPeriod", _) => options.day_period.as_deref().map_or("short", |style| {
                    NAME_STYLES[position(NAME_STYLES, Some(style))]
                }),
                ("weekday", 1..=3) | (_, 3) => "short",
                (_, 1) => "numeric",
                (_, 2) => "2-digit",
                (_, 4) => "long",
                _ => "narrow",
            };
            found.push((name, style));
        }
    }
    found
}

// what stands between the ends of a range whose largest different field is an era (6) down to
// a second (0)
pub(super) fn range_separator(options: &DateOptions, largest: i32) -> &'static str {
    let shown = components(options);
    let style = |name| {
        let found = shown.iter().find(|(found, _)| *found == name);
        found.map(|(_, style)| *style)
    };
    let (year, day) = (style("year").is_some(), style("day").is_some());
    let dated = year || day || style("month").is_some() || style("weekday").is_some();
    let kind = if style("hour").is_some() && !(dated && largest > 2) {
        if style("minute").is_some() { 10 } else { 9 }
    } else if style("hour").is_some() {
        11
    } else {
        match (year, style("month"), day) {
            (true, None, _) => 5,
            (false, None, _) => 4,
            (true, Some("numeric" | "2-digit"), _) => 0,
            (false, Some("numeric" | "2-digit"), _) => 3,
            (true, Some("long"), true) => 2,
            (true, Some(_), true) => 1,
            (true, Some("long"), false) => 7,
            (true, Some(_), false) => 6,
            (false, Some(_), true) => 4,
            (false, Some(_), false) => 8,
        }
    };
    let locale = locale(options);
    let place = if largest > 5 || style("second").is_some() {
        11 * 5
    } else {
        kind * 5 + (5 - largest.clamp(1, 5)) as usize
    };
    match locale.text(RANGES + place) {
        "" => locale.text(RANGES + 11 * 5),
        separator => separator,
    }
}

// the resolved hour cycle, for resolvedOptions
pub(super) fn hour_cycle(options: &DateOptions) -> &'static str {
    match hour_letter(options, &locale(options)) {
        'K' => "h11",
        'h' => "h12",
        'k' => "h24",
        _ => "h23",
    }
}

fn swap_hours(pattern: &str, letter: Option<char>) -> String {
    let Some(letter) = letter else {
        return pattern.to_string();
    };
    let mut quoted = false;
    pattern
        .chars()
        .map(|c| {
            if c == '\'' {
                quoted = !quoted;
            }
            if !quoted && matches!(c, 'h' | 'H' | 'K' | 'k') {
                letter
            } else {
                c
            }
        })
        .collect()
}

// the pattern for a request, as V8 and ICU would pick it
fn pattern(options: &DateOptions, locale: &Locale) -> String {
    let swap =
        cycle_letter(options).or_else(|| options.hour12.map(|_| hour_letter(options, locale)));
    let style_index = |style: Option<&str>| -> Option<usize> {
        style.map(|style| match style {
            "full" => 0,
            "long" => 1,
            "medium" => 2,
            _ => 3,
        })
    };
    if options.date_style.is_some() || options.time_style.is_some() {
        let date = style_index(options.date_style.as_deref())
            .map(|index| locale.text(DATE_STYLES + index));
        let time = style_index(options.time_style.as_deref())
            .map(|index| swap_hours(locale.text(TIME_STYLES + index), swap));
        return match (date, time) {
            (Some(date), Some(time)) => {
                let glue =
                    locale.text(GLUE + style_index(options.date_style.as_deref()).unwrap_or(3));
                glue.replace("{1}", date).replace("{0}", &time)
            }
            (Some(date), None) => date.to_string(),
            (None, Some(time)) => time,
            (None, None) => String::new(),
        };
    }
    let weekday = position(WEEKDAY_STYLES, options.weekday.as_deref());
    let year = position(YEAR_STYLES, options.year.as_deref());
    let month = position(MONTH_STYLES, options.month.as_deref());
    let day = position(DAY_STYLES, options.day.as_deref());
    let days = ((weekday * 3 + year) * 6 + month) * 3 + day;
    let era = usize::from(options.era.is_some());
    let day_period = options.day_period.is_some();
    let hour = match options.hour.as_deref() {
        None if day_period => 7,
        None => 0,
        Some(style) => {
            let double = usize::from(style == "2-digit");
            if twelve_hour(options, locale) {
                1 + double + if day_period { 4 } else { 0 }
            } else {
                3 + double
            }
        }
    };
    let two_or_one = |style: Option<&str>| match style {
        None => 0,
        Some("2-digit") => 2,
        Some(_) => 1,
    };
    let minute = two_or_one(options.minute.as_deref());
    let second = two_or_one(options.second.as_deref());
    let zone = position(ZONE_STYLES, options.time_zone_name.as_deref());
    let time_index = ((hour * 3 + minute) * 3 + second) * 7 + zone;
    let date = if era == 1 && days == 0 {
        "G"
    } else {
        locale.text(era * DATE_SKELETONS / 2 + days)
    };
    let mut time = swap_hours(locale.text(TIMES + time_index), cycle_letter(options));
    if let Some(digits) = options.fractional.filter(|digits| *digits > 0) {
        time = insert_fraction(&time, digits, super::decimal_separator(&options.locale));
    }
    match (date.is_empty(), time.is_empty()) {
        (false, false) => {
            let glue = match (month, weekday) {
                (0, 1..) if days == weekday * 54 && !matches!(hour, 0 | 7) => {
                    if minute == 0 {
                        5
                    } else {
                        4
                    }
                }
                (5, 3) => 0,
                (5, _) => 1,
                (4, _) => 2,
                _ => 3,
            };
            locale
                .text(GLUE + glue)
                .replace("{1}", date)
                .replace("{0}", &time)
        }
        (false, true) => date.to_string(),
        (true, false) => time,
        // numeric year, month and day
        (true, true) => locale.text(((2 * 6) + 2) * 3 + 2).to_string(),
    }
}

// a fraction of a second after the seconds field, as ICU adds S to a skeleton
fn insert_fraction(pattern: &str, digits: u8, separator: &str) -> String {
    let digits = "S".repeat(usize::from(digits));
    if pattern.is_empty() {
        return digits;
    }
    let fraction = format!("{separator}{digits}");
    let mut quoted = false;
    let characters: Vec<char> = pattern.chars().collect();
    let mut output = String::new();
    let mut index = 0;
    let mut inserted = false;
    while index < characters.len() {
        let c = characters[index];
        if c == '\'' {
            quoted = !quoted;
        }
        output.push(c);
        if !quoted && c == 's' && characters.get(index + 1) != Some(&'s') && !inserted {
            output.push_str(&fraction.replace('.', "'.'").replace(',', "','"));
            inserted = true;
        }
        index += 1;
    }
    if !inserted {
        output.push_str(&fraction);
    }
    output
}

fn numbering(options: &DateOptions) -> &'static str {
    if options.numbering.is_empty() {
        super::default_numbering(&options.locale)
    } else {
        options.numbering
    }
}

fn padded(value: i64, width: usize) -> String {
    format!("{value:0width$}")
}

// an offset in the locale's GMT format
fn offset_text(locale: &Locale, digits: &str, long: bool, offset_seconds: i64) -> String {
    let base = GMT + if long { 5 } else { 0 };
    if offset_seconds == 0 {
        return locale.text(base).to_string();
    }
    let prefix = locale.text(base + if offset_seconds < 0 { 1 } else { 2 });
    let separator = locale.text(base + 4);
    let (minutes, seconds) = (offset_seconds.abs() / 60, offset_seconds.abs() % 60);
    let (hours, minutes) = (minutes / 60, minutes % 60);
    let mut number = if long {
        format!("{hours:02}{separator}{minutes:02}")
    } else if minutes == 0 && seconds == 0 {
        hours.to_string()
    } else {
        format!("{hours}{separator}{minutes:02}")
    };
    if seconds != 0 {
        number.push_str(&format!("{separator}{seconds:02}"));
    }
    format!(
        "{prefix}{}{}",
        digits_in(&number, digits),
        locale.text(base + 3)
    )
}

// a wall clock time, in milliseconds as if it were UTC, formatted into parts
pub(super) fn format_parts(
    options: &DateOptions,
    local: f64,
    offset_seconds: i64,
    zone: Option<&str>,
) -> Vec<Part> {
    let locale = locale(options);
    let pattern = pattern(options, &locale);
    let days = (local / 86_400_000.0).floor();
    let CalendarDay {
        current_era,
        year,
        month,
        day,
    } = options.calendar.day(days);
    let within = local.rem_euclid(86_400_000.0) as i64;
    let (hour, minute, second, millisecond) = (
        within / 3_600_000,
        within / 60_000 % 60,
        within / 1000 % 60,
        within % 1000,
    );
    let weekday = (days + 4.0).rem_euclid(7.0) as usize;
    let digits = numbering(options);
    let numeric = |value: i64, width: usize| digits_in(&padded(value, width), digits);
    let mut parts: Vec<Part> = Vec::new();
    let mut push = |kind: &'static str, value: String| {
        if kind == "literal"
            && let Some(last) = parts.last_mut()
            && last.kind == "literal"
        {
            last.value.push_str(&value);
            return;
        }
        parts.push(Part { kind, value });
    };
    let characters: Vec<char> = pattern.chars().collect();
    let mut index = 0;
    while index < characters.len() {
        let c = characters[index];
        if c == '\'' {
            let mut literal = String::new();
            index += 1;
            while index < characters.len() {
                if characters[index] == '\'' {
                    if characters.get(index + 1) == Some(&'\'') {
                        literal.push('\'');
                        index += 2;
                        continue;
                    }
                    index += 1;
                    break;
                }
                literal.push(characters[index]);
                index += 1;
            }
            if literal.is_empty() {
                literal.push('\'');
            }
            push("literal", literal);
            continue;
        }
        if !c.is_ascii_alphabetic() {
            push("literal", c.to_string());
            index += 1;
            continue;
        }
        let mut count = 1;
        while characters.get(index + count) == Some(&c) {
            count += 1;
        }
        index += count;
        match c {
            'G' => {
                let width = match options.era.as_deref() {
                    Some(style) => position(NAME_STYLES, Some(style)),
                    None if count == 4 => 2,
                    None => 1,
                };
                let era = ERAS + width * 2 + usize::from(current_era);
                push("era", locale.text(era).to_string());
            }
            'y' | 'Y' | 'u' => {
                let text = if count == 2 {
                    numeric(year.rem_euclid(100), 2)
                } else if year < 0 {
                    format!(
                        "{}{}",
                        minus_sign(&options.locale, digits),
                        numeric(-year, count)
                    )
                } else {
                    numeric(year, count)
                };
                push("year", text);
            }
            'M' | 'L' => {
                let standalone = if c == 'L' { 3 } else { 0 };
                let text = match count {
                    1 => numeric(month as i64 + 1, 1),
                    2 => numeric(month as i64 + 1, 2),
                    3 => locale
                        .text(MONTHS + (standalone + 1) * 12 + month)
                        .to_string(),
                    4 => locale.text(MONTHS + standalone * 12 + month).to_string(),
                    _ => locale
                        .text(MONTHS + (standalone + 2) * 12 + month)
                        .to_string(),
                };
                push("month", text);
            }
            'd' => push("day", numeric(day, count)),
            'E' | 'c' | 'e' => {
                let standalone = if c == 'c' { 4 } else { 0 };
                let form = match count {
                    1..=3 => 1,
                    4 => 0,
                    5 => 3,
                    _ => 2,
                };
                push(
                    "weekday",
                    locale
                        .text(WEEKDAYS + (standalone + form) * 7 + weekday)
                        .to_string(),
                );
            }
            'B' if options.day_period.is_some() => {
                let exact = (!characters.contains(&'m') || minute == 0)
                    && (!characters.contains(&'s') || second == 0);
                let word = match hour {
                    0 if exact => 24,
                    12 if exact => 25,
                    _ => hour as usize,
                };
                let width = position(NAME_STYLES, options.day_period.as_deref());
                push(
                    "dayPeriod",
                    locale.text(DAY_PERIODS + width * 26 + word).to_string(),
                );
            }
            'a' | 'b' | 'B' => push(
                "dayPeriod",
                locale.text(PERIODS + usize::from(hour >= 12)).to_string(),
            ),
            'h' => push(
                "hour",
                numeric(if hour % 12 == 0 { 12 } else { hour % 12 }, count),
            ),
            'K' => push("hour", numeric(hour % 12, count)),
            'H' => push("hour", numeric(hour, count)),
            'k' => push("hour", numeric(if hour == 0 { 24 } else { hour }, count)),
            'm' => push("minute", numeric(minute, count)),
            's' => push("second", numeric(second, count)),
            'S' => {
                let text: String = padded(millisecond, 3)
                    .chars()
                    .chain(std::iter::repeat('0'))
                    .take(count)
                    .collect();
                push("fractionalSecond", digits_in(&text, digits));
            }
            'z' | 'v' | 'V' | 'O' | 'Z' | 'X' | 'x' => {
                let long = count >= 4;
                let name = zone.filter(|_| matches!(c, 'z' | 'v')).and_then(|zone| {
                    let instant = (local / 1000.0).floor() as i64 - offset_seconds;
                    zone_name(&options.locale, zone, instant, long, c == 'v')
                });
                push(
                    "timeZoneName",
                    name.unwrap_or_else(|| offset_text(&locale, digits, long, offset_seconds)),
                );
            }
            _ => push("literal", c.to_string().repeat(count)),
        }
    }
    parts
}

pub(super) fn format(
    options: &DateOptions,
    local: f64,
    offset_seconds: i64,
    zone: Option<&str>,
) -> String {
    format_parts(options, local, offset_seconds, zone)
        .into_iter()
        .map(|part| part.value)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(locale: &str, fields: &[(&str, &str)]) -> DateOptions {
        let mut options = DateOptions {
            locale: locale.to_string(),
            ..DateOptions::default()
        };
        for &(name, value) in fields {
            let slot = match name {
                "weekday" => &mut options.weekday,
                "year" => &mut options.year,
                "month" => &mut options.month,
                "day" => &mut options.day,
                "hour" => &mut options.hour,
                "minute" => &mut options.minute,
                "second" => &mut options.second,
                _ => &mut options.time_zone_name,
            };
            *slot = Some(value.to_string());
        }
        options
    }

    #[test]
    fn skeletons_pick_each_locales_pattern() {
        // 2024-07-04T09:05:07 as a wall clock time
        let local = 1_720_083_907_000.0;
        let cases = [
            (
                "en-US",
                vec![("year", "numeric"), ("month", "numeric")],
                "7/2024",
            ),
            (
                "en-US",
                vec![("month", "2-digit"), ("day", "2-digit")],
                "07/04",
            ),
            (
                "en-GB",
                vec![
                    ("year", "numeric"),
                    ("month", "numeric"),
                    ("day", "numeric"),
                ],
                "04/07/2024",
            ),
            (
                "de-DE",
                vec![("month", "numeric"), ("day", "numeric")],
                "4.7.",
            ),
            (
                "es-ES",
                vec![("month", "2-digit"), ("day", "2-digit")],
                "4/7",
            ),
            ("ja-JP", vec![("year", "numeric")], "2024年"),
            (
                "en-US",
                vec![("hour", "2-digit"), ("minute", "2-digit")],
                "09:05 AM",
            ),
            (
                "en-US",
                vec![("weekday", "long"), ("month", "long"), ("day", "numeric")],
                "Thursday, July 4",
            ),
            ("ar-EG", vec![("day", "numeric")], "٤"),
            (
                "en-US",
                vec![("hour", "numeric"), ("time_zone_name", "short")],
                "9 AM EDT",
            ),
        ];
        for (locale, fields, expected) in cases {
            let zone_offset = if locale == "en-US" { -4 * 3600 } else { 0 };
            assert_eq!(
                format(
                    &options(locale, &fields),
                    local,
                    zone_offset,
                    Some("America/New_York")
                ),
                expected,
                "{locale} {fields:?}"
            );
        }
        let mut defaulted = options("de-DE", &[]);
        defaulted.fill_defaults(true, true);
        assert_eq!(format(&defaulted, local, 0, None), "4.7.2024, 09:05:07");
        let parts: Vec<String> = format_parts(
            &options("en-US", &[("month", "short"), ("day", "numeric")]),
            local,
            0,
            None,
        )
        .into_iter()
        .map(|part| format!("{}:{}", part.kind, part.value))
        .collect();
        assert_eq!(parts, ["month:Jul", "literal: ", "day:4"]);
    }
}
