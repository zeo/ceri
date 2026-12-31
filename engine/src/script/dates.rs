// Date: time values in milliseconds since the epoch, the spec's day and time arithmetic,
// ISO and RFC 2822 style parsing, and local time through an embedder time zone seam

use super::object::{JsObject, ObjectClass, new_object};
use super::*;

const MS_PER_DAY: f64 = 86_400_000.0;
const MAX_TIME: f64 = 8.64e15;

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

// the local time zone, supplied by the embedder; without one, local time is UTC
pub trait TimeZone {
    // minutes to add to UTC for local time at the given instant
    fn offset_minutes(&self, utc_milliseconds: f64) -> i32;
    // the zone's identifier, such as "Europe/Berlin", or where only that is known its display
    // name at the given instant, such as "Central European Standard Time"
    fn name(&self, _utc_milliseconds: f64) -> Option<String> {
        None
    }

    // a worker owns its clock on another thread, embedders without a portable clock keep utc there
    fn worker_copy(&self) -> Option<Box<dyn TimeZone + Send>> {
        None
    }
}

pub(super) struct Utc;

impl TimeZone for Utc {
    fn offset_minutes(&self, _utc_milliseconds: f64) -> i32 {
        0
    }

    fn name(&self, _utc_milliseconds: f64) -> Option<String> {
        Some("Coordinated Universal Time".to_string())
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum DateMethod {
    Constructor,
    Now,
    Parse,
    Utc,
    GetTime,
    Get(Field, bool),
    Set(Field, bool),
    GetDay(bool),
    GetTimezoneOffset,
    SetTime,
    GetYear,
    SetYear,
    ToIsoString,
    ToJson,
    ToString,
    ToDateString,
    ToTimeString,
    ToUtcString,
    ToLocaleString,
    ToLocaleDateString,
    ToLocaleTimeString,
    ToPrimitive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Field {
    FullYear,
    Month,
    Date,
    Hours,
    Minutes,
    Seconds,
    Milliseconds,
}

pub(super) const DATE_METHODS: &[(&str, DateMethod, u32)] = &[
    ("getTime", DateMethod::GetTime, 0),
    ("valueOf", DateMethod::GetTime, 0),
    ("getFullYear", DateMethod::Get(Field::FullYear, false), 0),
    ("getUTCFullYear", DateMethod::Get(Field::FullYear, true), 0),
    ("getMonth", DateMethod::Get(Field::Month, false), 0),
    ("getUTCMonth", DateMethod::Get(Field::Month, true), 0),
    ("getDate", DateMethod::Get(Field::Date, false), 0),
    ("getUTCDate", DateMethod::Get(Field::Date, true), 0),
    ("getDay", DateMethod::GetDay(false), 0),
    ("getUTCDay", DateMethod::GetDay(true), 0),
    ("getHours", DateMethod::Get(Field::Hours, false), 0),
    ("getUTCHours", DateMethod::Get(Field::Hours, true), 0),
    ("getMinutes", DateMethod::Get(Field::Minutes, false), 0),
    ("getUTCMinutes", DateMethod::Get(Field::Minutes, true), 0),
    ("getSeconds", DateMethod::Get(Field::Seconds, false), 0),
    ("getUTCSeconds", DateMethod::Get(Field::Seconds, true), 0),
    (
        "getMilliseconds",
        DateMethod::Get(Field::Milliseconds, false),
        0,
    ),
    (
        "getUTCMilliseconds",
        DateMethod::Get(Field::Milliseconds, true),
        0,
    ),
    ("getTimezoneOffset", DateMethod::GetTimezoneOffset, 0),
    ("getYear", DateMethod::GetYear, 0),
    ("setTime", DateMethod::SetTime, 1),
    ("setFullYear", DateMethod::Set(Field::FullYear, false), 3),
    ("setUTCFullYear", DateMethod::Set(Field::FullYear, true), 3),
    ("setMonth", DateMethod::Set(Field::Month, false), 2),
    ("setUTCMonth", DateMethod::Set(Field::Month, true), 2),
    ("setDate", DateMethod::Set(Field::Date, false), 1),
    ("setUTCDate", DateMethod::Set(Field::Date, true), 1),
    ("setHours", DateMethod::Set(Field::Hours, false), 4),
    ("setUTCHours", DateMethod::Set(Field::Hours, true), 4),
    ("setMinutes", DateMethod::Set(Field::Minutes, false), 3),
    ("setUTCMinutes", DateMethod::Set(Field::Minutes, true), 3),
    ("setSeconds", DateMethod::Set(Field::Seconds, false), 2),
    ("setUTCSeconds", DateMethod::Set(Field::Seconds, true), 2),
    (
        "setMilliseconds",
        DateMethod::Set(Field::Milliseconds, false),
        1,
    ),
    (
        "setUTCMilliseconds",
        DateMethod::Set(Field::Milliseconds, true),
        1,
    ),
    ("setYear", DateMethod::SetYear, 1),
    ("toISOString", DateMethod::ToIsoString, 0),
    ("toJSON", DateMethod::ToJson, 1),
    ("toString", DateMethod::ToString, 0),
    ("toDateString", DateMethod::ToDateString, 0),
    ("toTimeString", DateMethod::ToTimeString, 0),
    ("toUTCString", DateMethod::ToUtcString, 0),
    ("toGMTString", DateMethod::ToUtcString, 0),
    ("toLocaleString", DateMethod::ToLocaleString, 0),
    ("toLocaleDateString", DateMethod::ToLocaleDateString, 0),
    ("toLocaleTimeString", DateMethod::ToLocaleTimeString, 0),
];

// ---- the spec's date arithmetic ----

fn day(t: f64) -> f64 {
    (t / MS_PER_DAY).floor()
}

fn time_within_day(t: f64) -> f64 {
    t.rem_euclid(MS_PER_DAY)
}

// days since the epoch for a proleptic Gregorian date, month zero based and unbounded
pub(super) fn days_from_civil(year: f64, month: f64, date: f64) -> f64 {
    let year = year + (month / 12.0).floor();
    let month = month.rem_euclid(12.0) + 1.0;
    let y = if month <= 2.0 { year - 1.0 } else { year };
    let era = (y / 400.0).floor();
    let yoe = y - era * 400.0;
    let mp = (month + 9.0) % 12.0;
    let doy = ((153.0 * mp + 2.0) / 5.0).floor();
    let doe = yoe * 365.0 + (yoe / 4.0).floor() - (yoe / 100.0).floor() + doy;
    era * 146_097.0 + doe - 719_468.0 + (date - 1.0)
}

// (year, zero-based month, date) for a day number since the epoch
pub(super) fn civil_from_days(days: f64) -> (f64, f64, f64) {
    let z = days + 719_468.0;
    let era = (z / 146_097.0).floor();
    let doe = z - era * 146_097.0;
    let yoe = ((doe - (doe / 1460.0).floor() + (doe / 36_524.0).floor()
        - (doe / 146_096.0).floor())
        / 365.0)
        .floor();
    let y = yoe + era * 400.0;
    let doy = doe - (365.0 * yoe + (yoe / 4.0).floor() - (yoe / 100.0).floor());
    let mp = ((5.0 * doy + 2.0) / 153.0).floor();
    let date = doy - ((153.0 * mp + 2.0) / 5.0).floor() + 1.0;
    let month = if mp < 10.0 { mp + 3.0 } else { mp - 9.0 };
    let year = if month <= 2.0 { y + 1.0 } else { y };
    (year, month - 1.0, date)
}

fn make_time(hour: f64, minute: f64, second: f64, ms: f64) -> f64 {
    if !(hour.is_finite() && minute.is_finite() && second.is_finite() && ms.is_finite()) {
        return f64::NAN;
    }
    hour.trunc() * 3_600_000.0 + minute.trunc() * 60_000.0 + second.trunc() * 1000.0 + ms.trunc()
}

fn make_day(year: f64, month: f64, date: f64) -> f64 {
    if !(year.is_finite() && month.is_finite() && date.is_finite()) {
        return f64::NAN;
    }
    days_from_civil(year.trunc(), month.trunc(), date.trunc())
}

fn make_date(day: f64, time: f64) -> f64 {
    if !(day.is_finite() && time.is_finite()) {
        return f64::NAN;
    }
    day * MS_PER_DAY + time
}

pub(super) fn time_clip(time: f64) -> f64 {
    if !time.is_finite() || time.abs() > MAX_TIME {
        return f64::NAN;
    }
    time.trunc() + 0.0
}

struct Parts {
    year: f64,
    month: f64,
    date: f64,
    hours: f64,
    minutes: f64,
    seconds: f64,
    ms: f64,
    weekday: usize,
}

fn parts(t: f64) -> Parts {
    let (year, month, date) = civil_from_days(day(t));
    let within = time_within_day(t);
    Parts {
        year,
        month,
        date,
        hours: (within / 3_600_000.0).floor(),
        minutes: (within / 60_000.0).floor() % 60.0,
        seconds: (within / 1000.0).floor() % 60.0,
        ms: within % 1000.0,
        weekday: (day(t) + 4.0).rem_euclid(7.0) as usize,
    }
}

fn year_text(year: f64) -> String {
    if year >= 0.0 {
        format!("{:04}", year as i64)
    } else {
        format!("-{:04}", (-year) as i64)
    }
}

fn offset_text(offset_minutes: i32, colon: bool) -> String {
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let absolute = offset_minutes.abs();
    if colon {
        format!("{sign}{:02}:{:02}", absolute / 60, absolute % 60)
    } else {
        format!("{sign}{:02}{:02}", absolute / 60, absolute % 60)
    }
}

pub(super) fn iso_string(t: f64) -> String {
    let p = parts(t);
    let year = if (0.0..=9999.0).contains(&p.year) {
        format!("{:04}", p.year as i64)
    } else if p.year < 0.0 {
        format!("-{:06}", (-p.year) as i64)
    } else {
        format!("+{:06}", p.year as i64)
    };
    format!(
        "{year}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        p.month as i64 + 1,
        p.date as i64,
        p.hours as i64,
        p.minutes as i64,
        p.seconds as i64,
        p.ms as i64
    )
}

fn utc_string(t: f64) -> String {
    let p = parts(t);
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[p.weekday],
        p.date as i64,
        MONTHS[p.month as usize],
        year_text(p.year),
        p.hours as i64,
        p.minutes as i64,
        p.seconds as i64
    )
}

fn date_text(local: f64) -> String {
    let p = parts(local);
    format!(
        "{} {} {:02} {}",
        WEEKDAYS[p.weekday],
        MONTHS[p.month as usize],
        p.date as i64,
        year_text(p.year)
    )
}

fn time_text(local: f64, offset: i32, zone: Option<String>) -> String {
    let p = parts(local);
    let zone = zone.map(|name| format!(" ({name})")).unwrap_or_default();
    format!(
        "{:02}:{:02}:{:02} GMT{}{zone}",
        p.hours as i64,
        p.minutes as i64,
        p.seconds as i64,
        offset_text(offset, false)
    )
}

// the en-US formats toLocaleString uses: 1/15/2024, 3:04:05 PM
// ---- parsing ----

fn digits(text: &[u8], position: &mut usize, count: usize) -> Option<f64> {
    let slice = text.get(*position..*position + count)?;
    if !slice.iter().all(u8::is_ascii_digit) {
        return None;
    }
    *position += count;
    std::str::from_utf8(slice).ok()?.parse().ok()
}

// the ISO 8601 subset the spec defines; Ok(None) means the text is not in that format
fn parse_iso(text: &str, local_offset: &dyn Fn(f64) -> f64) -> Option<f64> {
    let bytes = text.as_bytes();
    let mut position = 0;
    let year = match bytes.first()? {
        b'+' | b'-' => {
            let negative = bytes[0] == b'-';
            position = 1;
            let value = digits(bytes, &mut position, 6)?;
            if negative && value == 0.0 {
                return None;
            }
            if negative { -value } else { value }
        }
        _ => digits(bytes, &mut position, 4)?,
    };
    let mut month = 1.0;
    let mut date = 1.0;
    if bytes.get(position) == Some(&b'-') {
        position += 1;
        month = digits(bytes, &mut position, 2)?;
        if bytes.get(position) == Some(&b'-') {
            position += 1;
            date = digits(bytes, &mut position, 2)?;
        }
    }
    let (mut hours, mut minutes, mut seconds, mut ms) = (0.0, 0.0, 0.0, 0.0);
    let mut has_time = false;
    let mut offset: Option<f64> = None;
    if matches!(bytes.get(position), Some(b'T' | b't' | b' ')) && position + 1 < bytes.len() {
        position += 1;
        has_time = true;
        hours = digits(bytes, &mut position, 2)?;
        if bytes.get(position) != Some(&b':') {
            return None;
        }
        position += 1;
        minutes = digits(bytes, &mut position, 2)?;
        if bytes.get(position) == Some(&b':') {
            position += 1;
            seconds = digits(bytes, &mut position, 2)?;
            if matches!(bytes.get(position), Some(b'.' | b',')) {
                position += 1;
                let start = position;
                while bytes.get(position).is_some_and(u8::is_ascii_digit) {
                    position += 1;
                }
                if position == start {
                    return None;
                }
                let fraction = &text[start..position.min(start + 3)];
                ms = fraction.parse::<f64>().ok()? * 10f64.powi(3 - fraction.len() as i32);
            }
        }
        match bytes.get(position) {
            Some(b'Z' | b'z') => {
                offset = Some(0.0);
                position += 1;
            }
            Some(b'+' | b'-') => {
                let sign = if bytes[position] == b'-' { -1.0 } else { 1.0 };
                position += 1;
                let offset_hours = digits(bytes, &mut position, 2)?;
                if bytes.get(position) == Some(&b':') {
                    position += 1;
                }
                let offset_minutes = digits(bytes, &mut position, 2)?;
                offset = Some(sign * (offset_hours * 60.0 + offset_minutes));
            }
            _ => {}
        }
    }
    if position != bytes.len() {
        return None;
    }
    if !(1.0..=12.0).contains(&month)
        || !(1.0..=31.0).contains(&date)
        || hours > 24.0
        || minutes > 59.0
        || seconds > 59.0
    {
        return Some(f64::NAN);
    }
    if hours == 24.0 && (minutes != 0.0 || seconds != 0.0 || ms != 0.0) {
        return Some(f64::NAN);
    }
    let local = make_date(
        make_day(year, month - 1.0, date),
        make_time(hours, minutes, seconds, ms),
    );
    // date-only forms are UTC; date-time forms without an offset are local time
    let utc = match offset {
        Some(offset) => local - offset * 60_000.0,
        None if has_time => local - local_offset(local),
        None => local,
    };
    Some(time_clip(utc))
}

// the pieces a loosely written date falls into
#[derive(Clone, Copy, PartialEq)]
enum DatePiece {
    // a number and how many digits it was written with
    Number(f64, usize),
    Month(f64),
    Zone(f64),
    // the hours to add for the half of the day
    Half(f64),
    Word,
    Space,
    Symbol(char),
}

const ZONES: [(&str, f64); 12] = [
    ("ut", 0.0),
    ("utc", 0.0),
    ("gmt", 0.0),
    ("z", 0.0),
    ("est", -5.0),
    ("edt", -4.0),
    ("cst", -6.0),
    ("cdt", -5.0),
    ("mst", -7.0),
    ("mdt", -6.0),
    ("pst", -8.0),
    ("pdt", -7.0),
];

fn date_pieces(text: &str) -> Vec<DatePiece> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        let run = |keep: &dyn Fn(char) -> bool| rest.find(|c| !keep(c)).unwrap_or(rest.len());
        let (length, piece) = if first.is_ascii_digit() {
            let length = run(&|c| c.is_ascii_digit());
            // past nine digits a number is as good as any other that is too large
            let number = rest[..length].parse::<f64>().unwrap_or(f64::MAX);
            (length, DatePiece::Number(number, length))
        } else if first.is_whitespace() {
            (run(&char::is_whitespace), DatePiece::Space)
        } else if first == '(' {
            let mut depth = 0;
            let end = rest.char_indices().find(|&(_, c)| {
                depth += i32::from(c == '(') - i32::from(c == ')');
                depth == 0
            });
            (end.map_or(rest.len(), |(at, _)| at + 1), DatePiece::Space)
        } else if first >= 'A' {
            let length = run(&|c| c >= 'A');
            let word = rest[..length].to_ascii_lowercase();
            let month = MONTHS
                .iter()
                .position(|name| word.starts_with(&name.to_ascii_lowercase()));
            let piece = match (month, word.as_str()) {
                (Some(month), _) => DatePiece::Month(month as f64 + 1.0),
                (_, "am") => DatePiece::Half(0.0),
                (_, "pm") => DatePiece::Half(12.0),
                (_, word) => ZONES
                    .iter()
                    .find(|(name, _)| *name == word)
                    .map_or(DatePiece::Word, |(_, hours)| DatePiece::Zone(*hours)),
            };
            (length, piece)
        } else {
            (first.len_utf8(), DatePiece::Symbol(first))
        };
        pieces.push(piece);
        rest = &rest[length..];
    }
    pieces
}

// how v8 reads what is not in the format of the standard, which is what pages were written for:
// numbers followed by a colon make up the time and any others the day, as year, month and day where
// the first is no day of a month, and otherwise as month, day and year
fn parse_legacy(text: &str, local_offset: &dyn Fn(f64) -> f64) -> f64 {
    loose_date(text, local_offset).unwrap_or(f64::NAN)
}

fn loose_date(text: &str, local_offset: &dyn Fn(f64) -> f64) -> Option<f64> {
    let pieces = date_pieces(text);
    let symbol = |at: usize, wanted: char| pieces.get(at) == Some(&DatePiece::Symbol(wanted));
    let mut day: Vec<f64> = Vec::new();
    let mut time: Vec<f64> = Vec::new();
    let mut month = None;
    let mut half = None;
    let mut read_number = false;
    // the sign, hours and minutes of the zone
    let (mut sign, mut zone_hours, mut zone_minutes) = (1.0, None, None);
    let fits_time = |time: &[f64], number: f64| match time.len() {
        1 | 2 => number < 60.0,
        3 => number < 1000.0,
        _ => false,
    };
    let mut at = 0;
    while let Some(&piece) = pieces.get(at) {
        at += 1;
        match piece {
            DatePiece::Number(number, _) => {
                read_number = true;
                if symbol(at, ':') {
                    at += 1;
                    if symbol(at, ':') {
                        at += 1;
                        if !time.is_empty() {
                            return None;
                        }
                        time.extend([number, 0.0]);
                    } else {
                        if time.len() == 4 {
                            return None;
                        }
                        time.push(number);
                        if symbol(at, '.') {
                            at += 1;
                        }
                    }
                } else if symbol(at, '.') && fits_time(&time, number) {
                    let Some(&DatePiece::Number(fraction, digits)) = pieces.get(at + 1) else {
                        return None;
                    };
                    at += 2;
                    let thousandths = (fraction * 10f64.powi(3 - digits as i32)).floor();
                    time.push(number);
                    time.resize(3, 0.0);
                    time.push(thousandths);
                } else if zone_hours.is_some() && zone_minutes.is_none() && number < 60.0 {
                    zone_minutes = Some(number);
                } else if fits_time(&time, number) {
                    time.push(number);
                    time.resize(4, 0.0);
                    if !matches!(
                        pieces.get(at),
                        None | Some(DatePiece::Space | DatePiece::Symbol('+' | '-'))
                    ) && pieces.get(at) != Some(&DatePiece::Zone(0.0))
                    {
                        return None;
                    }
                } else {
                    if day.len() == 3 {
                        return None;
                    }
                    day.push(number);
                    at += usize::from(symbol(at, '-'));
                }
            }
            DatePiece::Half(hours) if !time.is_empty() => half = Some(hours),
            DatePiece::Month(named) => {
                month = Some(named);
                at += usize::from(symbol(at, '-'));
            }
            DatePiece::Zone(hours) if read_number => {
                sign = if hours < 0.0 { -1.0 } else { 1.0 };
                (zone_hours, zone_minutes) = (Some(hours.abs()), Some(0.0));
            }
            DatePiece::Half(_) | DatePiece::Zone(_) | DatePiece::Word => {
                if read_number || matches!(pieces.get(at), Some(DatePiece::Number(..))) {
                    return None;
                }
            }
            DatePiece::Symbol(mark @ ('+' | '-'))
                if !time.is_empty() || (zone_hours, zone_minutes) == (Some(0.0), Some(0.0)) =>
            {
                sign = if mark == '-' { -1.0 } else { 1.0 };
                let (number, digits) = match pieces.get(at) {
                    Some(&DatePiece::Number(number, digits)) => {
                        at += 1;
                        (number, digits)
                    }
                    _ => (0.0, 0),
                };
                read_number = true;
                (zone_hours, zone_minutes) = match digits {
                    _ if symbol(at, ':') => (Some(number), None),
                    1 | 2 => (Some(number), Some(0.0)),
                    3 | 4 => (Some((number / 100.0).floor()), Some(number % 100.0)),
                    _ => return None,
                };
            }
            DatePiece::Symbol('+' | '-' | ')') if read_number => return None,
            DatePiece::Symbol(_) | DatePiece::Space => {}
        }
    }
    if day.is_empty() {
        return None;
    }
    let is_day = |number: f64| (1.0..=31.0).contains(&number);
    let given = day.len();
    day.resize(3, 1.0);
    let (mut year, month, date) = match month {
        None if !is_day(day[0]) => (day[0], day[1], day[2]),
        None => (day[2], day[0], day[1]),
        Some(month) if given == 1 && is_day(day[0]) => (1.0, month, day[0]),
        Some(month) if !is_day(day[0]) => (day[0], month, day[1]),
        Some(month) => (day[1], month, day[0]),
    };
    if year < 50.0 {
        year += 2000.0;
    } else if year < 100.0 {
        year += 1900.0;
    }
    if !(1.0..=12.0).contains(&month) || !is_day(date) || year > 1e9 {
        return None;
    }
    time.resize(4, 0.0);
    let [mut hours, minutes, seconds, thousandths] = time[..] else {
        return None;
    };
    if let Some(half) = half {
        if !(0.0..=12.0).contains(&hours) {
            return None;
        }
        hours = hours % 12.0 + half;
    }
    let in_day = hours < 24.0 && minutes < 60.0 && seconds < 60.0 && thousandths < 1000.0;
    if !in_day && (hours, minutes, seconds, thousandths) != (24.0, 0.0, 0.0, 0.0) {
        return None;
    }
    let local = make_date(
        make_day(year, month - 1.0, date),
        make_time(hours, minutes, seconds, thousandths),
    );
    Some(time_clip(match zone_hours {
        Some(zone) => local - sign * (zone * 60.0 + zone_minutes.unwrap_or(0.0)) * 60_000.0,
        None => local - local_offset(local),
    }))
}

fn argument(arguments: &[Value], index: usize) -> Value {
    arguments.get(index).cloned().unwrap_or(Value::Undefined)
}

pub(super) fn system_milliseconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_millis() as f64)
}

// the page clock as script reads it, which goes on while a script runs: where the clock was
// last moved to, and the real time gone since
pub(super) struct PageTime {
    pub(super) reached: u64,
    since: std::time::Instant,
    live_origin: Option<std::time::Instant>,
    // a window moves the clock by the time that has gone, where a host that steps it decides
    // what time it is
    pub(super) live: bool,
    // how far ahead of a stepped clock the running of scripts has taken the time they read
    ahead: f64,
    // the latest time read, which no later read comes before
    read: std::cell::Cell<f64>,
    // when the last input came, by the host's clock and by this one
    input: std::cell::Cell<Option<(std::time::Instant, f64)>>,
}

impl PageTime {
    pub(super) fn new() -> Self {
        Self {
            reached: 0,
            since: std::time::Instant::now(),
            live_origin: None,
            live: false,
            ahead: 0.0,
            read: std::cell::Cell::new(0.0),
            input: std::cell::Cell::new(None),
        }
    }

    pub(super) fn follow_real_time(&mut self) {
        self.live = true;
        self.live_origin.get_or_insert(self.since);
    }

    // where the clock gets to from `clock` by a step of some milliseconds
    pub(super) fn step(&mut self, clock: u64, milliseconds: u64, live: bool) -> u64 {
        let mut target = clock.saturating_add(milliseconds);
        self.reached = clock;
        if live {
            // a worker can skip ticks before first paint without a script reading the time
            if let Some(origin) = self.live_origin {
                target = target.max(origin.elapsed().as_millis() as u64);
            }
            target = target.max(self.read.get() as u64);
            self.reached = target;
        } else {
            self.ahead = self.ahead.max(self.read.get() - clock as f64);
        }
        self.live = live;
        self.since = std::time::Instant::now();
        target
    }

    pub(super) fn gone(&self) -> f64 {
        self.since.elapsed().as_micros() as f64 / 1000.0
    }

    pub(super) fn now(&self) -> f64 {
        let now = (self.reached as f64 + self.ahead + self.gone()).max(self.read.get());
        self.read.set(now);
        now
    }
}

impl ScriptRuntime {
    pub(super) fn now_milliseconds(&self) -> f64 {
        if self.page_time.live {
            system_milliseconds()
        } else {
            self.time_origin + self.page_time.now().floor()
        }
    }

    // what a timer set now counts its delay from: the script setting it in a window may have
    // run for a while
    pub(super) fn event_time(&self, input: bool) -> f64 {
        if !self.page_time.live {
            return self.clock as f64;
        }
        let now = self.page_time.now();
        // a pointer event and its mouse event share the input time even across a slow listener
        let time = if input
            && let Some(start) = self.page_time.live_origin
            && let Some(at) = crate::host::INPUT_TIME.get()
        {
            let known = self.page_time.input.get().filter(|(last, _)| *last == at);
            let (_, time) = known.unwrap_or_else(|| {
                let since = at.saturating_duration_since(start).as_micros() as f64 / 1000.0;
                (at, now.min(since))
            });
            self.page_time.input.set(Some((at, time)));
            time
        } else {
            now
        };
        let scale = if self.isolated() { 200.0 } else { 10.0 };
        (time * scale).floor() / scale
    }

    pub(super) fn timers_from(&self) -> u64 {
        if self.page_time.live {
            self.page_time.now() as u64
        } else {
            self.clock
        }
    }

    fn offset_ms(&self, utc: f64) -> f64 {
        f64::from(self.time_zone.offset_minutes(utc)) * 60_000.0
    }

    // LocalTime(t)
    fn local(&self, utc: f64) -> f64 {
        utc + self.offset_ms(utc)
    }

    // UTC(t) for a local time value; the offset is taken at the guessed instant
    fn to_utc(&self, local: f64) -> f64 {
        if !local.is_finite() {
            return f64::NAN;
        }
        let guess = local - self.offset_ms(local);
        local - self.offset_ms(guess)
    }

    pub(super) fn parse_date(&self, text: &str) -> f64 {
        let text = text.trim();
        let offset = |local: f64| {
            let guess = local - self.offset_ms(local);
            self.offset_ms(guess)
        };
        parse_iso(text, &offset).unwrap_or_else(|| parse_legacy(text, &offset))
    }

    pub(crate) fn set_last_modified(&mut self, header: Option<&str>) {
        self.last_modified = header
            .map(|text| self.parse_date(text))
            .filter(|time| time.is_finite());
    }

    // a document the server gave no time for was modified now
    pub(super) fn last_modified_text(&self, page: bool) -> String {
        let served = self.last_modified.filter(|_| page);
        let at = parts(self.local(served.unwrap_or_else(|| self.now_milliseconds())));
        format!(
            "{:02}/{:02}/{:04} {:02}:{:02}:{:02}",
            at.month + 1.0,
            at.date,
            at.year,
            at.hours,
            at.minutes,
            at.seconds
        )
    }

    pub(super) fn date_value(&self, time: f64, prototype: Option<object::ObjectHandle>) -> Value {
        let prototype = prototype.unwrap_or_else(|| self.intrinsics.date_prototype.clone());
        Value::Object(new_object(JsObject::with_prototype(
            Some(prototype),
            ObjectClass::Date(time_clip(time)),
        )))
    }

    fn this_time(&mut self, this: &Value) -> Result<f64, ScriptError> {
        if let Value::Object(object) = this
            && let ObjectClass::Date(time) = object.borrow().class
        {
            return Ok(time);
        }
        Err(self.type_error("this is not a Date object."))
    }

    fn set_this_time(&mut self, this: &Value, time: f64) -> f64 {
        let time = time_clip(time);
        if let Value::Object(object) = this {
            object.borrow_mut().set_class(ObjectClass::Date(time));
        }
        time
    }

    fn date_string(&self, time: f64) -> String {
        if time.is_nan() {
            return "Invalid Date".to_string();
        }
        let offset = self.time_zone.offset_minutes(time);
        let local = self.local(time);
        format!(
            "{} {}",
            date_text(local),
            time_text(local, offset, self.zone_text(time))
        )
    }

    fn zone_text(&self, time: f64) -> Option<String> {
        let name = self.time_zone.name(time)?;
        Some(super::intl::date_zone_name(name, time))
    }

    fn numbers(&mut self, arguments: &[Value], count: usize) -> Result<Vec<f64>, ScriptError> {
        let mut numbers = Vec::with_capacity(count);
        for value in arguments.iter().take(count) {
            numbers.push(self.coerce_number(value.clone())?);
        }
        Ok(numbers)
    }

    pub(super) fn call_date(
        &mut self,
        method: DateMethod,
        this: Value,
        arguments: Vec<Value>,
        new_target: Option<Value>,
    ) -> Result<Value, ScriptError> {
        use DateMethod as M;
        match method {
            M::Constructor => {
                let Some(new_target) = new_target else {
                    let now = self.now_milliseconds();
                    return Ok(Value::String(self.date_string(time_clip(now)).into()));
                };
                let prototype = match &new_target {
                    Value::Object(_) => Some(self.prototype_from_constructor_or(
                        &new_target,
                        &self.intrinsics.date_prototype.clone(),
                    )?),
                    _ => None,
                };
                let time = match arguments.len() {
                    0 => self.now_milliseconds(),
                    1 => {
                        let value = arguments[0].clone();
                        let existing = match &value {
                            Value::Object(object) => match object.borrow().class {
                                ObjectClass::Date(time) => Some(time),
                                _ => None,
                            },
                            _ => None,
                        };
                        match existing {
                            Some(time) => time,
                            None => {
                                match self.coerce_primitive(value, operations::Hint::Default)? {
                                    Value::String(text) => self.parse_date(&text),
                                    other => self.coerce_number(other)?,
                                }
                            }
                        }
                    }
                    _ => {
                        let numbers = self.numbers(&arguments, 7)?;
                        let year = numbers[0];
                        let year = if (0.0..=99.0).contains(&year.trunc()) {
                            1900.0 + year.trunc()
                        } else {
                            year
                        };
                        let get = |index: usize, default: f64| {
                            numbers.get(index).copied().unwrap_or(default)
                        };
                        let local = make_date(
                            make_day(year, get(1, 0.0), get(2, 1.0)),
                            make_time(get(3, 0.0), get(4, 0.0), get(5, 0.0), get(6, 0.0)),
                        );
                        self.to_utc(local)
                    }
                };
                Ok(self.date_value(time, prototype))
            }
            M::Now => Ok(Value::Number(time_clip(self.now_milliseconds()))),
            M::Parse => {
                let text = self.coerce_string(argument(&arguments, 0))?;
                Ok(Value::Number(self.parse_date(&text)))
            }
            M::Utc => {
                let numbers = self.numbers(&arguments, 7)?;
                let year = numbers.first().copied().unwrap_or(f64::NAN);
                let year = if (0.0..=99.0).contains(&year.trunc()) {
                    1900.0 + year.trunc()
                } else {
                    year
                };
                let get =
                    |index: usize, default: f64| numbers.get(index).copied().unwrap_or(default);
                Ok(Value::Number(time_clip(make_date(
                    make_day(year, get(1, 0.0), get(2, 1.0)),
                    make_time(get(3, 0.0), get(4, 0.0), get(5, 0.0), get(6, 0.0)),
                ))))
            }
            M::GetTime => Ok(Value::Number(self.this_time(&this)?)),
            M::Get(field, utc) => {
                let time = self.this_time(&this)?;
                if time.is_nan() {
                    return Ok(Value::Number(f64::NAN));
                }
                let p = parts(if utc { time } else { self.local(time) });
                Ok(Value::Number(match field {
                    Field::FullYear => p.year,
                    Field::Month => p.month,
                    Field::Date => p.date,
                    Field::Hours => p.hours,
                    Field::Minutes => p.minutes,
                    Field::Seconds => p.seconds,
                    Field::Milliseconds => p.ms,
                }))
            }
            M::GetDay(utc) => {
                let time = self.this_time(&this)?;
                if time.is_nan() {
                    return Ok(Value::Number(f64::NAN));
                }
                Ok(Value::Number(
                    parts(if utc { time } else { self.local(time) }).weekday as f64,
                ))
            }
            M::GetYear => {
                let time = self.this_time(&this)?;
                if time.is_nan() {
                    return Ok(Value::Number(f64::NAN));
                }
                Ok(Value::Number(parts(self.local(time)).year - 1900.0))
            }
            M::GetTimezoneOffset => {
                let time = self.this_time(&this)?;
                if time.is_nan() {
                    return Ok(Value::Number(f64::NAN));
                }
                Ok(Value::Number(f64::from(
                    -self.time_zone.offset_minutes(time),
                )))
            }
            M::SetTime => {
                self.this_time(&this)?;
                let time = self.coerce_number(argument(&arguments, 0))?;
                Ok(Value::Number(self.set_this_time(&this, time)))
            }
            M::SetYear => {
                let time = self.this_time(&this)?;
                let year = self.coerce_number(argument(&arguments, 0))?;
                let year = if (0.0..=99.0).contains(&year.trunc()) {
                    1900.0 + year.trunc()
                } else {
                    year
                };
                let base = if time.is_nan() { 0.0 } else { self.local(time) };
                let p = parts(base);
                let local = make_date(make_day(year, p.month, p.date), time_within_day(base));
                let utc = self.to_utc(local);
                Ok(Value::Number(self.set_this_time(&this, utc)))
            }
            M::Set(field, utc) => {
                let time = self.this_time(&this)?;
                let numbers = self.numbers(&arguments, 4)?;
                let first = numbers.first().copied().unwrap_or(f64::NAN);
                // setFullYear on an invalid date starts from +0
                let base = if time.is_nan() {
                    if field == Field::FullYear {
                        0.0
                    } else {
                        return Ok(Value::Number(f64::NAN));
                    }
                } else if utc {
                    time
                } else {
                    self.local(time)
                };
                let p = parts(base);
                let get =
                    |index: usize, default: f64| numbers.get(index).copied().unwrap_or(default);
                let (year, month, date, hours, minutes, seconds, ms) = match field {
                    Field::FullYear => (
                        first,
                        get(1, p.month),
                        get(2, p.date),
                        p.hours,
                        p.minutes,
                        p.seconds,
                        p.ms,
                    ),
                    Field::Month => (
                        p.year,
                        first,
                        get(1, p.date),
                        p.hours,
                        p.minutes,
                        p.seconds,
                        p.ms,
                    ),
                    Field::Date => (p.year, p.month, first, p.hours, p.minutes, p.seconds, p.ms),
                    Field::Hours => (
                        p.year,
                        p.month,
                        p.date,
                        first,
                        get(1, p.minutes),
                        get(2, p.seconds),
                        get(3, p.ms),
                    ),
                    Field::Minutes => (
                        p.year,
                        p.month,
                        p.date,
                        p.hours,
                        first,
                        get(1, p.seconds),
                        get(2, p.ms),
                    ),
                    Field::Seconds => (
                        p.year,
                        p.month,
                        p.date,
                        p.hours,
                        p.minutes,
                        first,
                        get(1, p.ms),
                    ),
                    Field::Milliseconds => (
                        p.year, p.month, p.date, p.hours, p.minutes, p.seconds, first,
                    ),
                };
                let composed = make_date(
                    make_day(year, month, date),
                    make_time(hours, minutes, seconds, ms),
                );
                let new_time = if utc { composed } else { self.to_utc(composed) };
                Ok(Value::Number(self.set_this_time(&this, new_time)))
            }
            M::ToIsoString => {
                let time = self.this_time(&this)?;
                if time.is_nan() {
                    return Err(self.range_error("Invalid time value"));
                }
                Ok(Value::String(iso_string(time).into()))
            }
            M::ToJson => {
                let primitive = self.coerce_primitive(this.clone(), operations::Hint::Number)?;
                if let Value::Number(number) = primitive
                    && !number.is_finite()
                {
                    return Ok(Value::Null);
                }
                let method = self.get_property(&this, "toISOString")?;
                self.call_function(method, this, Vec::new())
            }
            M::ToString => {
                let time = self.this_time(&this)?;
                Ok(Value::String(self.date_string(time).into()))
            }
            M::ToDateString
            | M::ToTimeString
            | M::ToUtcString
            | M::ToLocaleString
            | M::ToLocaleDateString
            | M::ToLocaleTimeString => {
                let time = self.this_time(&this)?;
                if time.is_nan() {
                    return Ok(Value::String("Invalid Date".into()));
                }
                let text = match method {
                    M::ToDateString => date_text(self.local(time)),
                    M::ToTimeString => time_text(
                        self.local(time),
                        self.time_zone.offset_minutes(time),
                        self.zone_text(time),
                    ),
                    M::ToUtcString => utc_string(time),
                    _ => {
                        let mut options =
                            self.date_options(&argument(&arguments, 0), &argument(&arguments, 1))?;
                        let date = !matches!(method, M::ToLocaleTimeString);
                        let time = !matches!(method, M::ToLocaleDateString);
                        let refused = match (date, time) {
                            (true, false) if options.time_style.is_some() => Some("timeStyle"),
                            (false, true) if options.date_style.is_some() => Some("dateStyle"),
                            _ => None,
                        };
                        if let Some(name) = refused {
                            return Err(self.type_error(format!("Invalid option : {name}")));
                        }
                        if !(date && options.has_date() || time && options.has_time()) {
                            options.fill_defaults(date, time);
                        }
                        self.format_date_with(&options, &this)?
                    }
                };
                Ok(Value::String(text.into()))
            }
            M::ToPrimitive => {
                if super::operations::is_primitive(&this) {
                    return Err(
                        self.type_error("Date.prototype[Symbol.toPrimitive] called on non-object")
                    );
                }
                let hint = match argument(&arguments, 0) {
                    Value::String(hint) => hint.to_string(),
                    _ => return Err(self.type_error("Invalid hint")),
                };
                let order: [&str; 2] = match hint.as_str() {
                    "string" | "default" => ["toString", "valueOf"],
                    "number" => ["valueOf", "toString"],
                    _ => return Err(self.type_error(format!("Invalid hint: {hint}"))),
                };
                for name in order {
                    let method = self.get_property(&this, name)?;
                    if super::operations::is_callable(&method) {
                        let result = self.call_function(method, this.clone(), Vec::new())?;
                        if super::operations::is_primitive(&result) {
                            return Ok(result);
                        }
                    }
                }
                Err(self.type_error("Cannot convert object to primitive value"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_live_page_counts_time_between_unobserved_ticks() {
        let delay = std::time::Duration::from_millis(300);
        let mut page = PageTime::new();
        page.since -= delay;
        page.follow_real_time();
        assert!(page.step(0, 10, true) >= 300);

        let mut driven = PageTime::new();
        driven.since -= delay;
        assert_eq!(driven.step(0, 10, true), 10);
        assert_eq!(driven.step(10, 5, false), 15);
    }

    #[test]
    fn civil_dates_round_trip_across_eras() {
        for (year, month, date) in [
            (1970.0, 0.0, 1.0),
            (2000.0, 1.0, 29.0),
            (1900.0, 2.0, 1.0),
            (-1.0, 11.0, 31.0),
            (275_760.0, 8.0, 13.0),
        ] {
            let days = days_from_civil(year, month, date);
            assert_eq!(civil_from_days(days), (year, month, date));
        }
        assert_eq!(days_from_civil(1970.0, 0.0, 1.0), 0.0);
        assert_eq!(
            days_from_civil(2024.0, 12.0, 1.0),
            days_from_civil(2025.0, 0.0, 1.0)
        );
    }

    #[test]
    fn iso_and_legacy_formats_parse() {
        let utc = |_: f64| 0.0;
        assert_eq!(
            parse_iso("2024-01-15T10:30:00Z", &utc),
            Some(1_705_314_600_000.0)
        );
        assert_eq!(parse_iso("2024-01-15", &utc), Some(1_705_276_800_000.0));
        assert_eq!(
            parse_iso("2024-01-15T10:30:00.5+01:00", &utc),
            Some(1_705_311_000_500.0)
        );
        assert_eq!(
            parse_iso("+002024-01-15T00:00:00Z", &utc),
            Some(1_705_276_800_000.0)
        );
        assert!(parse_iso("2024-13-01", &utc).unwrap().is_nan());
        assert_eq!(parse_iso("Jan 15 2024", &utc), None);
        assert_eq!(
            parse_legacy(
                "Mon Jan 15 2024 10:30:00 GMT+0000 (Coordinated Universal Time)",
                &utc
            ),
            1_705_314_600_000.0
        );
        assert_eq!(
            parse_legacy("Mon, 15 Jan 2024 10:30:00 GMT", &utc),
            1_705_314_600_000.0
        );
        assert_eq!(
            parse_legacy("January 15, 2024 10:30 PM", &utc),
            1_705_357_800_000.0
        );
        assert_eq!(parse_legacy("1/15/2024", &utc), 1_705_276_800_000.0);
        assert!(parse_legacy("not a date", &utc).is_nan());
        assert_eq!(iso_string(1_705_314_600_123.0), "2024-01-15T10:30:00.123Z");
        assert_eq!(
            utc_string(1_705_314_600_000.0),
            "Mon, 15 Jan 2024 10:30:00 GMT"
        );
    }

    #[test]
    fn loosely_written_dates_read_as_in_browsers() {
        let utc = |_: f64| 0.0;
        for (text, expected) in [
            ("2020/1/5", Some(1578182400000.0)),
            ("2020/01/05", Some(1578182400000.0)),
            ("2020/1/5 10:00", Some(1578218400000.0)),
            ("2020/1/5 10:00:30", Some(1578218430000.0)),
            ("2020-1-5", Some(1578182400000.0)),
            ("2020-1-5 9:5", Some(1578215100000.0)),
            ("2020.1.5", Some(1578182400000.0)),
            ("1/5/2020", Some(1578182400000.0)),
            ("1/5/20", Some(1578182400000.0)),
            ("1/5/70", Some(345600000.0)),
            ("13/5/2020", None),
            ("1/5", Some(978652800000.0)),
            ("5 Jan", Some(978652800000.0)),
            ("Jan 5", Some(978652800000.0)),
            ("Jan 5 2020", Some(1578182400000.0)),
            ("5 Jan 2020", Some(1578182400000.0)),
            ("2020 Jan 5", Some(1578182400000.0)),
            ("Jan 2020", Some(1577836800000.0)),
            ("January 2020", Some(1577836800000.0)),
            ("5-Jan-2020", Some(1578182400000.0)),
            ("5-Jan-20", Some(1578182400000.0)),
            ("Jan-05-2020", Some(1578182400000.0)),
            ("20200105", None),
            ("1/5/2020 10:00 PM", Some(1578261600000.0)),
            ("1/5/2020 10:00PM", None),
            ("1/5/2020 12:00 AM", Some(1578182400000.0)),
            ("1/5/2020 13:00 PM", None),
            ("1/5/2020 10 PM", None),
            ("10:00 1/5/2020", Some(1578218400000.0)),
            ("2020/1/5 24:00", Some(1578268800000.0)),
            ("2020/1/5 24:01", None),
            ("2020/1/5 10:60", None),
            ("2020/1/5 10:00:00.5", Some(1578218400500.0)),
            ("2020/1/5 10:00:00.1234", Some(1578218400123.0)),
            ("2020/1/5 10:00 GMT", Some(1578218400000.0)),
            ("2020/1/5 10:00 UTC+2", Some(1578211200000.0)),
            ("2020/1/5 10:00 GMT+0200", Some(1578211200000.0)),
            ("2020/1/5 10:00 +0200", Some(1578211200000.0)),
            ("2020/1/5 10:00 +02:00", Some(1578211200000.0)),
            ("2020/1/5 10:00 -0530", Some(1578238200000.0)),
            ("2020/1/5 10:00 EST", Some(1578236400000.0)),
            ("2020/1/5 10:00 PDT", Some(1578243600000.0)),
            ("2020/1/5 10:00 CET", None),
            ("2020/1/5 10:00Z", Some(1578218400000.0)),
            (
                "Sun Jan 05 2020 10:00:00 GMT+0200 (Eastern European Standard Time)",
                Some(1578211200000.0),
            ),
            ("Sunday, January 5, 2020 10:00:00", Some(1578218400000.0)),
            ("Sun, 05 Jan 2020 10:00:00 GMT", Some(1578218400000.0)),
            ("foo 1/5/2020", Some(1578182400000.0)),
            ("1/5/2020 foo", None),
            ("foo", None),
            ("", None),
            ("2020", Some(1577836800000.0)),
            ("2020-01", Some(1577836800000.0)),
            ("2020-01-05T10:00", Some(1578218400000.0)),
            ("2020-01-05T10:00:00+0200", Some(1578211200000.0)),
            ("2020-01-05T10:00:00 +0200", None),
            ("2020-01-05T1:00", None),
            ("2020-01-05 10:00:00", Some(1578218400000.0)),
            ("2020-01-05 1:00", Some(1578186000000.0)),
            ("2020-02-30", Some(1583020800000.0)),
            ("2020/2/30", Some(1583020800000.0)),
            ("2020/2/32", None),
            ("0", Some(946684800000.0)),
            ("1", Some(978307200000.0)),
            ("12", Some(1007164800000.0)),
            ("13", None),
            ("32", Some(1956528000000.0)),
            ("99", Some(915148800000.0)),
            ("100", Some(-59011459200000.0)),
            ("-1", Some(978307200000.0)),
            ("2020-", Some(1577836800000.0)),
            ("1/2/3/4", None),
            ("1 2 3", Some(1041465600000.0)),
            ("Mon 5", Some(988675200000.0)),
            ("(x) 1/5/2020", Some(1578182400000.0)),
            ("1/5/2020 (x", Some(1578182400000.0)),
            ("1/5/2020)", None),
            ("5th January 2020", None),
            ("January 5th, 2020", None),
            ("Dec 25, 1995", Some(819849600000.0)),
            ("2020年1月5日", None),
            ("2020/1/5, 10:00:00 AM", Some(1578218400000.0)),
            ("1.5.2020", Some(1578182400000.0)),
            ("1/5/2020 10:00:00:5", Some(1578218400005.0)),
            ("T10:00", None),
            ("10:00", None),
            ("2020-01-05T10:00:00.123456789Z", Some(1578218400123.0)),
            ("+2020-01-05", Some(1578182400000.0)),
            ("1/5/0020", Some(1578182400000.0)),
            ("Jan 5, 2020, 3:04 pm", Some(1578236640000.0)),
            ("Sat Aug 09 6 00:12:13 GMT-0500 2008", Some(1155100333000.0)),
            ("2020-W05", None),
            ("12:30 PM", None),
        ] {
            let read = parse_iso(text, &utc).unwrap_or_else(|| parse_legacy(text, &utc));
            let read = Some(read).filter(|time| !time.is_nan());
            assert_eq!(read, expected, "{text}");
        }
    }
}
