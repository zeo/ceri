// the date and time input types, and the numbers their values stand for

use super::dates::{civil_from_days, days_from_civil};

const DAY: f64 = 86_400_000.0;
const WEEK: f64 = 7.0 * DAY;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum TimeKind {
    Date,
    Month,
    Week,
    Time,
    Local,
}

impl TimeKind {
    pub(super) fn of(kind: &str) -> Option<Self> {
        Some(match kind.trim().to_ascii_lowercase().as_str() {
            "date" => Self::Date,
            "month" => Self::Month,
            "week" => Self::Week,
            "time" => Self::Time,
            "datetime-local" => Self::Local,
            _ => return None,
        })
    }

    // the number valueAsNumber gives: months since 1970 for a month, milliseconds otherwise
    pub(super) fn parse(self, text: &str) -> Option<f64> {
        match self {
            Self::Date => date(text),
            Self::Month => {
                let (year, month) = year_month(text)?;
                Some((year - 1970.0) * 12.0 + month)
            }
            Self::Week => week(text),
            Self::Time => time(text),
            Self::Local => {
                let (day, clock) = text.split_once(['T', ' '])?;
                Some(date(day)? + time(clock)?)
            }
        }
    }

    pub(super) fn serialize(self, number: f64) -> Option<String> {
        if !number.is_finite() {
            return None;
        }
        Some(match self {
            Self::Date => date_text(number),
            Self::Month => {
                let months = number.floor();
                format!(
                    "{}-{:02}",
                    year_text(1970.0 + (months / 12.0).floor()),
                    months.rem_euclid(12.0) as u32 + 1
                )
            }
            Self::Week => week_text(number),
            Self::Time => time_text(number.rem_euclid(DAY), false),
            Self::Local => format!(
                "{}T{}",
                date_text(number),
                time_text(number.rem_euclid(DAY), true)
            ),
        })
    }

    // the time valueAsDate stands for, which for a month is its first day
    pub(super) fn to_time(self, number: f64) -> f64 {
        match self {
            Self::Month => {
                days_from_civil(
                    1970.0 + (number / 12.0).floor(),
                    number.rem_euclid(12.0),
                    1.0,
                ) * DAY
            }
            _ => number,
        }
    }

    // the number a time given to valueAsDate sets: its day, month, week or time of day
    pub(super) fn number_at(self, time: f64) -> f64 {
        let day = (time / DAY).floor();
        match self {
            Self::Date => day * DAY,
            Self::Month => {
                let (year, month, _) = civil_from_days(day);
                (year - 1970.0) * 12.0 + month
            }
            Self::Week => monday(day) * DAY,
            Self::Time => time.rem_euclid(DAY),
            Self::Local => time,
        }
    }

    // the default step, and how many of the number's units one unit of the step attribute is
    pub(super) fn step(self) -> (f64, f64) {
        match self {
            Self::Date => (1.0, DAY),
            Self::Month => (1.0, 1.0),
            Self::Week => (1.0, WEEK),
            Self::Time | Self::Local => (60.0, 1000.0),
        }
    }

    // the largest value when max does not say, which keeps a time inside its day
    pub(super) fn default_max(self) -> Option<f64> {
        (self == Self::Time).then_some(DAY - 1.0)
    }

    // where steps count from when neither min nor value says: weeks start on a monday
    pub(super) fn step_base(self) -> f64 {
        if self == Self::Week {
            monday(0.0) * DAY
        } else {
            0.0
        }
    }
}

fn digits(text: &str, least: usize, most: usize) -> Option<f64> {
    (text.len() >= least && text.len() <= most && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

// a year and its zero based month
fn year_month(text: &str) -> Option<(f64, f64)> {
    let (year, month) = text.rsplit_once('-')?;
    let year = digits(year, 4, 6).filter(|&year| year >= 1.0)?;
    let month = digits(month, 2, 2).filter(|month| (1.0..=12.0).contains(month))?;
    Some((year, month - 1.0))
}

fn date(text: &str) -> Option<f64> {
    let (head, day) = text.rsplit_once('-')?;
    let (year, month) = year_month(head)?;
    let days = days_from_civil(year, month + 1.0, 1.0) - days_from_civil(year, month, 1.0);
    let day = digits(day, 2, 2).filter(|&day| day >= 1.0 && day <= days)?;
    Some(days_from_civil(year, month, day) * DAY)
}

fn time(text: &str) -> Option<f64> {
    let mut parts = text.splitn(3, ':');
    let hour = digits(parts.next()?, 2, 2).filter(|&hour| hour < 24.0)?;
    let minute = digits(parts.next()?, 2, 2).filter(|&minute| minute < 60.0)?;
    let rest = match parts.next() {
        None => 0.0,
        Some(rest) => {
            let (second, fraction) = rest.split_once('.').unzip();
            let second = digits(second.unwrap_or(rest), 2, 2).filter(|&second| second < 60.0)?;
            let fraction = match fraction {
                None => 0.0,
                Some(fraction) => digits(fraction, 1, 3)? * 10f64.powi(3 - fraction.len() as i32),
            };
            second * 1000.0 + fraction
        }
    };
    Some(hour * 3_600_000.0 + minute * 60_000.0 + rest)
}

fn week(text: &str) -> Option<f64> {
    let (year, week) = text.split_once("-W")?;
    let year = digits(year, 4, 6).filter(|&year| year >= 1.0)?;
    let weeks = ((week_one(year + 1.0) - week_one(year)) / WEEK).round();
    let week = digits(week, 2, 2).filter(|&week| week >= 1.0 && week <= weeks)?;
    Some(week_one(year) + (week - 1.0) * WEEK)
}

// the monday on or before a day, counted in days from the epoch, which fell on a thursday
fn monday(day: f64) -> f64 {
    day - (day + 3.0).rem_euclid(7.0)
}

// the monday that starts a year's first week, the week holding its first thursday
fn week_one(year: f64) -> f64 {
    monday(days_from_civil(year, 0.0, 4.0)) * DAY
}

fn year_text(year: f64) -> String {
    format!("{:04}", year as i64)
}

fn date_text(time: f64) -> String {
    let (year, month, day) = civil_from_days((time / DAY).floor());
    format!(
        "{}-{:02}-{:02}",
        year_text(year),
        month as u32 + 1,
        day as u32
    )
}

fn week_text(time: f64) -> String {
    let monday = monday((time / DAY).floor());
    let (year, _, _) = civil_from_days(monday + 3.0);
    let week = ((monday * DAY - week_one(year)) / WEEK).round() + 1.0;
    format!("{}-W{:02}", year_text(year), week as u32)
}

// a datetime-local value is the normalized form, with no trailing zeros in its fraction
fn time_text(time: f64, shortest: bool) -> String {
    let time = time.round() as u64;
    let (hour, minute, second, milli) = (
        time / 3_600_000,
        time / 60_000 % 60,
        time / 1000 % 60,
        time % 1000,
    );
    match (second, milli) {
        (0, 0) => format!("{hour:02}:{minute:02}"),
        (_, 0) => format!("{hour:02}:{minute:02}:{second:02}"),
        _ => {
            let fraction = format!("{milli:03}");
            let fraction = if shortest {
                fraction.trim_end_matches('0')
            } else {
                &fraction
            };
            format!("{hour:02}:{minute:02}:{second:02}.{fraction}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_reads_and_writes_its_own_form() {
        let round = |kind: TimeKind, text: &str| {
            let number = kind.parse(text);
            (number, number.and_then(|number| kind.serialize(number)))
        };
        assert_eq!(
            round(TimeKind::Date, "2026-05-05"),
            (Some(1_777_939_200_000.0), Some("2026-05-05".into()))
        );
        assert_eq!(round(TimeKind::Date, "2026-02-29"), (None, None));
        assert_eq!(round(TimeKind::Date, "05/05/2026"), (None, None));
        assert_eq!(
            round(TimeKind::Month, "2026-05"),
            (Some(676.0), Some("2026-05".into()))
        );
        assert_eq!(
            round(TimeKind::Week, "2026-W01"),
            (Some(1_766_966_400_000.0), Some("2026-W01".into()))
        );
        assert_eq!(round(TimeKind::Week, "2027-W53"), (None, None));
        assert_eq!(round(TimeKind::Week, "2020-W53").1, Some("2020-W53".into()));
        assert_eq!(
            round(TimeKind::Time, "13:05:09.5"),
            (Some(47_109_500.0), Some("13:05:09.500".into()))
        );
        assert_eq!(round(TimeKind::Time, "24:00"), (None, None));
        assert_eq!(
            round(TimeKind::Local, "2026-05-05T10:00:30.250").1,
            Some("2026-05-05T10:00:30.25".into())
        );
        assert_eq!(
            round(TimeKind::Local, "2026-05-05 10:00:00").1,
            Some("2026-05-05T10:00".into())
        );
        assert_eq!(
            TimeKind::Week.number_at(1_778_112_000_000.0),
            1_777_852_800_000.0
        );
        assert_eq!(TimeKind::Month.to_time(676.0), 1_777_593_600_000.0);
    }
}
