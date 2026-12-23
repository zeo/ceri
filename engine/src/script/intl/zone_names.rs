// the names of time zones as ICU picks them: a zone's own, its metazone's at the instant, or the
// place it stands for

use super::super::tz;
use super::locale_texts::Texts;

const DAY: i64 = 86_400;
// how far from an instant daylight time still counts as in use
const NEARBY: i64 = 184 * DAY;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Generic,
    Standard,
    Daylight,
}

struct Names<'a> {
    locale: &'a str,
    texts: Texts,
    shared: Texts,
    long: bool,
}

impl Names<'_> {
    fn named(&self, table: char, name: &str, kind: Kind) -> Option<&'static str> {
        let place = kind as usize + if self.long { 0 } else { 3 };
        self.texts
            .fields(&format!("{table}:{name}"))
            .get(place)
            .copied()
            .filter(|text| !text.is_empty())
    }

    // the metazone a zone belongs to at an instant
    fn metazone(&self, zone: &str, seconds: i64) -> Option<&'static str> {
        self.shared
            .fields(&format!("in:{zone}"))
            .as_chunks::<2>()
            .0
            .iter()
            .take_while(|use_| use_[0].parse().is_ok_and(|from: i64| from <= seconds))
            .last()
            .map(|use_| use_[1])
            .filter(|name| !name.is_empty())
    }

    // the zone a metazone's own time is told by in a region, else in the world
    fn reference(&self, metazone: &str, region: Option<&str>) -> Option<&'static str> {
        let places = self.shared.fields(&format!("gold:{metazone}"));
        let of = |wanted: &str| {
            places
                .as_chunks::<2>()
                .0
                .iter()
                .find(|place| place[0].eq_ignore_ascii_case(wanted))
                .map(|place| place[1])
        };
        region.and_then(of).or_else(|| of("001"))
    }

    fn city(&self, zone: &str) -> String {
        self.texts.get(&format!("city:{zone}")).map_or_else(
            || {
                let city = zone.rsplit('/').next().unwrap_or(zone);
                city.replace('_', " ")
            },
            str::to_string,
        )
    }

    fn region(&self, code: &str) -> String {
        Texts::names(self.locale)
            .fields(&format!("region:{code}"))
            .first()
            .map_or_else(|| code.to_string(), |name| name.to_string())
    }

    fn specific(&self, zone: &str, seconds: i64, daylight: bool) -> Option<&'static str> {
        let kind = if daylight {
            Kind::Daylight
        } else {
            Kind::Standard
        };
        self.named('z', zone, kind)
            .or_else(|| self.named('m', self.metazone(zone, seconds)?, kind))
    }

    fn generic(&self, zone: &str, seconds: i64, found: &tz::Zone) -> Option<String> {
        if let Some(name) = self.named('z', zone, Kind::Generic) {
            return Some(name.to_string());
        }
        let metazone = self.metazone(zone, seconds)?;
        let name = self.named('m', metazone, Kind::Generic);
        let daylight = found.is_daylight(seconds);
        let in_use = daylight
            || [false, true].into_iter().any(|next| {
                found.transition(seconds, next).is_some_and(|time| {
                    (time - seconds).abs() < NEARBY
                        && found.is_daylight(if next { time } else { time - 1 })
                })
            });
        if !in_use
            && let Some(standard) = self.specific(zone, seconds, false)
            && name.is_none_or(|name| name.to_lowercase() != standard.to_lowercase())
        {
            return Some(standard.to_string());
        }
        let name = name?;
        let reference = self.reference(metazone, region_of(self.locale).as_deref())?;
        let (_, golden) = tz::lookup(reference)?;
        let state = |zone: &tz::Zone| (zone.offset(seconds), zone.is_daylight(seconds));
        if reference == zone || state(&golden) == state(found) {
            return Some(name.to_string());
        }
        let place = match self.shared.fields(&format!("of:{zone}")).first() {
            Some(code) if self.reference(metazone, Some(code)) == Some(zone) => self.region(code),
            _ => self.city(zone),
        };
        let pattern = self.texts.get("partial")?;
        Some(pattern.replace("{0}", &place).replace("{1}", name))
    }

    fn location(&self, zone: &str) -> Option<String> {
        let of = self.shared.fields(&format!("of:{zone}"));
        let place = match of[..] {
            [] => return None,
            [_] => self.city(zone),
            [code, ..] => self.region(code),
        };
        Some(self.texts.get("place")?.replace("{0}", &place))
    }
}

// the region a locale names, or the likeliest one for its language
fn region_of(locale: &str) -> Option<String> {
    super::super::locale::LocaleTag::parse(locale)?
        .maximized()
        .region
}

// a zone's name at an instant, none where only its offset tells it
pub(super) fn zone_name(
    locale: &str,
    zone: &str,
    seconds: i64,
    long: bool,
    generic: bool,
) -> Option<String> {
    let names = Names {
        locale,
        texts: Texts::zones(locale),
        shared: Texts::zone_places(),
        long,
    };
    let (_, found) = tz::lookup(zone)?;
    if generic {
        names
            .generic(zone, seconds, &found)
            .or_else(|| names.location(zone))
    } else {
        names
            .specific(zone, seconds, found.is_daylight(seconds))
            .map(str::to_string)
    }
}
