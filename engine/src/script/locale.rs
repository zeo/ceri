// Intl.Locale over BCP 47 tags, with likely subtags, week data, hour cycles and time zones from
// locale_data.rs, and Intl.supportedValuesOf answering what ceri's Intl formats

use super::intl::{Calendar, UNITS, default_numbering, numbering_systems, supported_zones};
use super::locale_aliases::*;
use super::locale_data::*;
use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::operations::{is_primitive, plain_object};
use super::realm::{Builder, Native};
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LocaleMember {
    Constructor,
    // an index into GETTERS, which keeps natives small
    Getter(u8),
    ToString,
    Maximize,
    Minimize,
    Calendars,
    Collations,
    HourCycles,
    NumberingSystems,
    TimeZones,
    TextInfo,
    WeekInfo,
    SupportedValuesOf,
}

// a structurally valid tag in canonical case: the unicode extension's keywords sorted by key,
// other extensions and private use kept as written
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LocaleTag {
    pub(super) language: String,
    script: Option<String>,
    pub(super) region: Option<String>,
    variants: Vec<String>,
    attributes: Vec<String>,
    keywords: Vec<(String, String)>,
    others: Vec<(char, String)>,
    private: Option<String>,
}

const GETTERS: [&str; 10] = [
    "baseName",
    "calendar",
    "caseFirst",
    "collation",
    "hourCycle",
    "numeric",
    "numberingSystem",
    "language",
    "script",
    "region",
];

const KEYWORDS: [(&str, &str); 6] = [
    ("calendar", "ca"),
    ("collation", "co"),
    ("hourCycle", "hc"),
    ("caseFirst", "kf"),
    ("numeric", "kn"),
    ("numberingSystem", "nu"),
];

const RIGHT_TO_LEFT: [&str; 10] = [
    "Arab", "Hebr", "Thaa", "Syrc", "Nkoo", "Adlm", "Rohg", "Mand", "Samr", "Mend",
];

fn alpha(text: &str, lengths: std::ops::RangeInclusive<usize>) -> bool {
    lengths.contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_alphabetic())
}

fn alphanumeric(text: &str, lengths: std::ops::RangeInclusive<usize>) -> bool {
    lengths.contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn is_language(text: &str) -> bool {
    alpha(text, 2..=3) || alpha(text, 5..=8)
}

fn is_script(text: &str) -> bool {
    alpha(text, 4..=4)
}

fn is_region(text: &str) -> bool {
    alpha(text, 2..=2) || (text.len() == 3 && text.bytes().all(|byte| byte.is_ascii_digit()))
}

fn is_variant(text: &str) -> bool {
    alphanumeric(text, 5..=8)
        || (text.len() == 4 && text.as_bytes()[0].is_ascii_digit() && alphanumeric(text, 4..=4))
}

// a unicode type value such as gregory or islamic-civil
fn is_type(text: &str) -> bool {
    !text.is_empty() && text.split('-').all(|part| alphanumeric(part, 3..=8))
}

fn title(text: &str) -> String {
    let mut lower = text.to_ascii_lowercase();
    if let Some(first) = lower.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    lower
}

fn alias(table: &[(&str, &'static str)], code: &str) -> Option<&'static str> {
    let found = table.binary_search_by(|(held, _)| (*held).cmp(code)).ok()?;
    Some(table[found].1)
}

// a keyword whose value is true says so by being there
fn replaced_value(key: &str, value: &str) -> Option<&'static str> {
    match (key, value) {
        (_, "true") | ("kb" | "kc" | "kh" | "kk" | "kn", "yes") => Some(""),
        ("ca", "islamicc") => Some("islamic-civil"),
        ("ca", "ethiopic-amete-alem") => Some("ethioaa"),
        ("ks", "primary") => Some("level1"),
        ("ks", "tertiary") => Some("level3"),
        ("ms", "imperial") => Some("uksystem"),
        _ => None,
    }
}

// the t extension: the tag a text was transformed from, then fields such as m0-ungegn
fn transform(body: &[String]) -> Option<String> {
    let is_key = |part: &String| matches!(part.as_bytes(), [first, second] if first.is_ascii_alphabetic() && second.is_ascii_digit());
    let source = body.iter().position(is_key).unwrap_or(body.len());
    let (source, rest) = body.split_at(source);
    let mut parts = Vec::new();
    if !source.is_empty() {
        let source = LocaleTag::parse(&source.join("-"))?;
        parts.push(source.base_name().to_ascii_lowercase());
    }
    let mut fields: Vec<(&str, Vec<&str>)> = Vec::new();
    for part in rest {
        match fields.last_mut() {
            Some((_, value)) if !is_key(part) => value.push(part),
            _ => fields.push((part, Vec::new())),
        }
    }
    fields.sort_by_key(|(key, _)| *key);
    for (key, value) in fields {
        let value = value.join("-");
        if !is_type(&value) {
            return None;
        }
        let value = match (key, value.as_str()) {
            ("m0", "names") => "prprname",
            (_, value) => value,
        };
        parts.push(format!("{key}-{value}"));
    }
    Some(parts.join("-"))
}

impl LocaleTag {
    pub(super) fn parse(tag: &str) -> Option<LocaleTag> {
        let lower = tag.to_ascii_lowercase();
        let mut parts = lower.split('-').peekable();
        let language = parts.next().filter(|part| is_language(part))?.to_string();
        let mut locale = LocaleTag {
            language,
            script: None,
            region: None,
            variants: Vec::new(),
            attributes: Vec::new(),
            keywords: Vec::new(),
            others: Vec::new(),
            private: None,
        };
        if let Some(part) = parts.next_if(|part| is_script(part)) {
            locale.script = Some(title(part));
        }
        if let Some(part) = parts.next_if(|part| is_region(part)) {
            locale.region = Some(part.to_ascii_uppercase());
        }
        while let Some(part) = parts.next_if(|part| is_variant(part)) {
            if locale.variants.iter().any(|seen| seen == part) {
                return None;
            }
            locale.variants.push(part.to_string());
        }
        let mut seen = Vec::new();
        while let Some(singleton) = parts.next() {
            if singleton.len() != 1 {
                return None;
            }
            let singleton = singleton.chars().next()?;
            if singleton == 'x' {
                let rest: Vec<&str> = parts.by_ref().collect();
                if rest.is_empty() || !rest.iter().all(|part| alphanumeric(part, 1..=8)) {
                    return None;
                }
                locale.private = Some(rest.join("-"));
                break;
            }
            if !singleton.is_ascii_alphanumeric() || seen.contains(&singleton) {
                return None;
            }
            seen.push(singleton);
            let mut body = Vec::new();
            while let Some(part) = parts.next_if(|part| part.len() > 1) {
                if !alphanumeric(part, 2..=8) {
                    return None;
                }
                body.push(part.to_string());
            }
            if body.is_empty() {
                return None;
            }
            if singleton == 'u' {
                let mut index = 0;
                while index < body.len() && body[index].len() >= 3 {
                    locale.attributes.push(body[index].clone());
                    index += 1;
                }
                while index < body.len() {
                    let key = body[index].clone();
                    let bytes = key.as_bytes();
                    if key.len() != 2 || !bytes[1].is_ascii_alphabetic() {
                        return None;
                    }
                    index += 1;
                    let mut value = Vec::new();
                    while index < body.len() && body[index].len() >= 3 {
                        value.push(body[index].clone());
                        index += 1;
                    }
                    if !locale.keywords.iter().any(|(held, _)| *held == key) {
                        locale.keywords.push((key, value.join("-")));
                    }
                }
            } else if singleton == 't' {
                locale.others.push((singleton, transform(&body)?));
            } else {
                locale.others.push((singleton, body.join("-")));
            }
        }
        locale.attributes.sort();
        locale.attributes.dedup();
        for (key, value) in &mut locale.keywords {
            if let Some(now) = replaced_value(key, value) {
                *value = now.to_string();
            }
        }
        locale.keywords.sort();
        locale.others.sort();
        locale.replace_aliases();
        Some(locale)
    }

    // the codes CLDR uses now for the ones it has retired
    pub(super) fn replace_aliases(&mut self) {
        if let Some(region) = self.region.take() {
            self.region = Some(match alias(REGION_ALIASES, &region) {
                Some(now) if now.contains(' ') => {
                    let mut likely = self.clone();
                    likely.replace_language();
                    likely
                        .maximized()
                        .region
                        .filter(|region| now.split(' ').any(|held| held == region))
                        .or_else(|| now.split(' ').next().map(str::to_string))
                        .unwrap_or(region)
                }
                Some(now) => now.to_string(),
                None => region,
            });
        }
        if self.language == "sgn"
            && let Some(language) = self
                .region
                .as_deref()
                .and_then(|region| alias(SIGN_LANGUAGES, region))
        {
            self.language = language.to_string();
            self.region = None;
        }
        self.replace_language();
        for variant in &mut self.variants {
            match variant.as_str() {
                "heploc" => *variant = "alalc97".to_string(),
                "polytoni" => *variant = "polyton".to_string(),
                _ => {}
            }
        }
        if self.variants.iter().any(|variant| variant == "alalc97") {
            self.variants.retain(|variant| variant != "hepburn");
        }
        self.variants.sort();
        self.variants.dedup();
    }

    fn replace_language(&mut self) {
        let language = &mut self.language;
        self.variants.retain(|variant| {
            let now = match (language.as_str(), variant.as_str()) {
                ("aa", "saaho") => "ssy",
                ("art", "lojban") => "jbo",
                ("cel", "gaulish") => "xtg",
                ("hy", "arevmda") => "hyw",
                ("no", "bokmal") => "nb",
                ("no", "nynorsk") => "nn",
                ("zh", "guoyu") => "zh",
                ("zh", "hakka") => "hak",
                ("zh", "xiang") => "hsn",
                (_, "arevela" | "arevmda") => return false,
                _ => return true,
            };
            *language = now.to_string();
            false
        });
        let Some(now) = alias(LANGUAGE_ALIASES, language) else {
            return;
        };
        let mut parts = now.split('-');
        *language = parts.next().unwrap_or_default().to_string();
        for part in parts {
            if is_script(part) {
                self.script.get_or_insert_with(|| part.to_string());
            } else {
                self.region.get_or_insert_with(|| part.to_string());
            }
        }
    }

    pub(super) fn base_name(&self) -> String {
        let mut name = self.language.clone();
        for part in self
            .script
            .iter()
            .chain(self.region.iter())
            .chain(self.variants.iter())
        {
            name.push('-');
            name.push_str(part);
        }
        name
    }

    pub(super) fn keyword(&self, key: &str) -> Option<&str> {
        self.keywords
            .iter()
            .find(|(held, _)| held == key)
            .map(|(_, value)| value.as_str())
    }

    fn set_keyword(&mut self, key: &str, value: String) {
        let value = replaced_value(key, &value).map_or(value, str::to_string);
        self.keywords.retain(|(held, _)| held != key);
        self.keywords.push((key.to_string(), value));
        self.keywords.sort();
    }

    pub(super) fn tag(&self) -> String {
        let mut tag = self.base_name();
        let mut extensions = self.others.clone();
        if !self.attributes.is_empty() || !self.keywords.is_empty() {
            let mut body = self.attributes.clone();
            for (key, value) in &self.keywords {
                body.push(key.clone());
                if !value.is_empty() {
                    body.push(value.clone());
                }
            }
            extensions.push(('u', body.join("-")));
            extensions.sort();
        }
        for (singleton, body) in extensions {
            tag.push('-');
            tag.push(singleton);
            tag.push('-');
            tag.push_str(&body);
        }
        if let Some(private) = &self.private {
            tag.push_str("-x-");
            tag.push_str(private);
        }
        tag
    }

    // the likely script and region filled in, and a language for und
    pub(super) fn maximized(&self) -> LocaleTag {
        let mut locale = self.clone();
        if locale.language == "und" {
            let from_region = locale
                .region
                .as_deref()
                .and_then(|region| LIKELY_REGIONS.iter().find(|(held, _, _)| *held == region));
            let from_script = locale
                .script
                .as_deref()
                .and_then(|script| LIKELY_SCRIPTS.iter().find(|(held, _, _)| *held == script));
            match (from_region, from_script) {
                (Some((_, language, script)), _) => {
                    locale.language = language.to_string();
                    locale.script.get_or_insert_with(|| script.to_string());
                }
                (None, Some((_, language, region))) => {
                    locale.language = language.to_string();
                    locale.region.get_or_insert_with(|| region.to_string());
                }
                (None, None) => locale.language = "en".to_string(),
            }
        }
        let Some(&(_, script, region)) = LIKELY_LANGUAGES
            .iter()
            .find(|(held, _, _)| *held == locale.language)
        else {
            return locale;
        };
        if locale.script.is_none() {
            let special = locale.region.as_deref().and_then(|region| {
                LIKELY_LANGUAGE_REGIONS
                    .iter()
                    .find(|(language, held, _)| *language == locale.language && *held == region)
                    .map(|(_, _, script)| *script)
            });
            locale.script = Some(special.unwrap_or(script).to_string());
        }
        if locale.region.is_none() {
            let special = locale.script.as_deref().and_then(|script| {
                LIKELY_LANGUAGE_SCRIPTS
                    .iter()
                    .find(|(language, held, _)| *language == locale.language && *held == script)
                    .map(|(_, _, region)| *region)
            });
            locale.region = Some(special.unwrap_or(region).to_string());
        }
        locale
    }

    // the shortest tag that maximizes to the same thing, as CLDR's remove likely subtags
    pub(super) fn minimized(&self) -> LocaleTag {
        let maximal = self.maximized();
        let key = |locale: &LocaleTag| {
            (
                locale.language.clone(),
                locale.script.clone(),
                locale.region.clone(),
            )
        };
        let target = key(&maximal);
        for (script, region) in [
            (None, None),
            (None, maximal.region.clone()),
            (maximal.script.clone(), None),
        ] {
            let trial = LocaleTag {
                script,
                region,
                ..maximal.clone()
            };
            if key(&trial.maximized()) == target {
                return trial;
            }
        }
        maximal
    }
}

pub(super) struct LocaleInterfaces {
    prototype: ObjectHandle,
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    intl: &ObjectHandle,
) -> LocaleInterfaces {
    let prototype = new_object(JsObject::with_prototype(
        Some(object_prototype.clone()),
        ObjectClass::Ordinary,
    ));
    for (index, name) in GETTERS.iter().enumerate() {
        let get = build.function(
            Native::Locale(LocaleMember::Getter(index as u8)),
            &format!("get {name}"),
            0,
        );
        prototype.borrow_mut().define(
            name.to_string(),
            Property {
                slot: Slot::accessor(Some(Value::Object(get)), None),
                enumerable: false,
                writable: false,
                configurable: true,
            },
        );
    }
    for (name, member) in [
        ("toString", LocaleMember::ToString),
        ("maximize", LocaleMember::Maximize),
        ("minimize", LocaleMember::Minimize),
        ("getCalendars", LocaleMember::Calendars),
        ("getCollations", LocaleMember::Collations),
        ("getHourCycles", LocaleMember::HourCycles),
        ("getNumberingSystems", LocaleMember::NumberingSystems),
        ("getTimeZones", LocaleMember::TimeZones),
        ("getTextInfo", LocaleMember::TextInfo),
        ("getWeekInfo", LocaleMember::WeekInfo),
    ] {
        let function = build.function(Native::Locale(member), name, 0);
        prototype
            .borrow_mut()
            .define(name.to_string(), Property::hidden(Value::Object(function)));
    }
    prototype.borrow_mut().define(
        symbol_key!(toStringTag).to_string(),
        Property {
            writable: false,
            ..Property::hidden(Value::String("Intl.Locale".into()))
        },
    );
    let constructor = build.constructor(
        Native::Locale(LocaleMember::Constructor),
        "Locale",
        1,
        &prototype,
    );
    let supported = build.function(
        Native::Locale(LocaleMember::SupportedValuesOf),
        "supportedValuesOf",
        1,
    );
    let mut intl = intl.borrow_mut();
    intl.define(
        "Locale".to_string(),
        Property::hidden(Value::Object(constructor)),
    );
    intl.define(
        "supportedValuesOf".to_string(),
        Property::hidden(Value::Object(supported)),
    );
    LocaleInterfaces { prototype }
}

impl ScriptRuntime {
    pub(super) fn locale_tag(value: &Value) -> Option<Rc<LocaleTag>> {
        match value {
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::Locale(tag) => Some(tag.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    fn locale_object(&self, prototype: ObjectHandle, tag: LocaleTag) -> Value {
        Value::Object(new_object(JsObject::with_prototype(
            Some(prototype),
            ObjectClass::Locale(Rc::new(tag)),
        )))
    }

    pub(super) fn invalid_locale(&mut self) -> ScriptError {
        self.range_error("Incorrect locale information provided")
    }

    pub(super) fn construct_locale(
        &mut self,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        let given = arguments.first().cloned().unwrap_or(Value::Undefined);
        let options = arguments.get(1).cloned().unwrap_or(Value::Undefined);
        let text = match &given {
            Value::String(text) => text.to_string(),
            value @ Value::Object(_) => match Self::locale_tag(value) {
                Some(tag) => tag.tag(),
                None => self.coerce_string(value.clone())?,
            },
            _ => {
                return Err(self.type_error(
                    "First argument to Intl.Locale constructor can't be empty or missing",
                ));
            }
        };
        let Some(mut tag) = LocaleTag::parse(&text) else {
            return Err(self.invalid_locale());
        };
        if !matches!(options, Value::Undefined) && is_primitive(&options) {
            return Err(self.type_error("Options must be an object"));
        }
        if let Some(language) = self.option_text(&options, "language")? {
            if !is_language(&language) {
                return Err(self.invalid_locale());
            }
            tag.language = language.to_ascii_lowercase();
        }
        if let Some(script) = self.option_text(&options, "script")? {
            if !is_script(&script) {
                return Err(self.invalid_locale());
            }
            tag.script = Some(title(&script));
        }
        if let Some(region) = self.option_text(&options, "region")? {
            if !is_region(&region) {
                return Err(self.invalid_locale());
            }
            tag.region = Some(region.to_ascii_uppercase());
        }
        tag.replace_aliases();
        for (option, key) in KEYWORDS {
            let value = if option == "numeric" {
                if is_primitive(&options) {
                    None
                } else {
                    match self.get_property(&options, option)? {
                        Value::Undefined => None,
                        value => Some(value.truthy().to_string()),
                    }
                }
            } else {
                self.option_text(&options, option)?
            };
            let Some(value) = value else {
                continue;
            };
            let valid = match option {
                "hourCycle" => matches!(value.as_str(), "h11" | "h12" | "h23" | "h24"),
                "caseFirst" => matches!(value.as_str(), "upper" | "lower" | "false"),
                "numeric" => true,
                _ => is_type(&value),
            };
            if !valid {
                return Err(self.range_error(format!(
                    "Value {value} out of range for Intl.Locale options property {option}"
                )));
            }
            tag.set_keyword(key, value.to_ascii_lowercase());
        }
        let prototype = match &new_target {
            Value::Object(_) => self.prototype_from_constructor(&new_target)?,
            _ => self.intrinsics.locales.prototype.clone(),
        };
        Ok(self.locale_object(prototype, tag))
    }

    pub(super) fn call_locale(
        &mut self,
        member: LocaleMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let text = |text: &str| Value::String(text.to_string().into());
        let list = |items: Vec<String>| {
            Self::new_array(
                items
                    .into_iter()
                    .map(|item| Value::String(item.into()))
                    .collect(),
            )
        };
        match member {
            LocaleMember::Constructor => {
                return Err(self.type_error("Constructor Intl.Locale requires 'new'"));
            }
            LocaleMember::SupportedValuesOf => {
                let key = arguments.first().cloned().unwrap_or(Value::Undefined);
                let key = self.coerce_string(key)?;
                // what ceri's Intl formats, with no collation types
                let values: Vec<String> = match key.as_str() {
                    "calendar" => Calendar::ALL
                        .map(|calendar| calendar.name().to_string())
                        .to_vec(),
                    "collation" => Vec::new(),
                    "currency" => CURRENCIES.split(' ').map(str::to_string).collect(),
                    "numberingSystem" => numbering_systems()
                        .into_iter()
                        .map(str::to_string)
                        .collect(),
                    "timeZone" => supported_zones(),
                    "unit" => UNITS.map(str::to_string).to_vec(),
                    _ => {
                        return Err(self.range_error(format!("Invalid key : {key}")));
                    }
                };
                return Ok(list(values));
            }
            _ => {}
        }
        let Some(tag) = Self::locale_tag(&this) else {
            return Err(
                self.type_error("Method Intl.Locale.prototype called on incompatible receiver")
            );
        };
        let prototype = self.intrinsics.locales.prototype.clone();
        Ok(match member {
            LocaleMember::Getter(index) => match GETTERS[usize::from(index)] {
                "baseName" => text(&tag.base_name()),
                "language" => text(&tag.language),
                "script" => tag.script.as_deref().map_or(Value::Undefined, text),
                "region" => tag.region.as_deref().map_or(Value::Undefined, text),
                "numeric" => Value::Bool(tag.keyword("kn").is_some_and(|value| value != "false")),
                name => {
                    let key = KEYWORDS
                        .iter()
                        .find(|(option, _)| *option == name)
                        .map_or("", |(_, key)| *key);
                    tag.keyword(key).map_or(Value::Undefined, text)
                }
            },
            LocaleMember::ToString => text(&tag.tag()),
            LocaleMember::Maximize => self.locale_object(prototype, tag.maximized()),
            LocaleMember::Minimize => self.locale_object(prototype, tag.minimized()),
            LocaleMember::Calendars => {
                let own = Calendar::of_locale(&tag.tag()).name();
                list(match tag.keyword("ca") {
                    Some(calendar) => vec![calendar.to_string()],
                    None if own == "gregory" => vec![own.to_string()],
                    None => vec![own.to_string(), "gregory".to_string()],
                })
            }
            LocaleMember::Collations => {
                list(tag.keyword("co").map(str::to_string).into_iter().collect())
            }
            LocaleMember::NumberingSystems => list(vec![match tag.keyword("nu") {
                Some(system) => system.to_string(),
                None => default_numbering(&tag.base_name()).to_string(),
            }]),
            LocaleMember::HourCycles => {
                let region = tag.maximized().region.unwrap_or_default();
                let cycle = tag.keyword("hc").unwrap_or_else(|| {
                    HOUR_CYCLES
                        .iter()
                        .find(|(held, _)| *held == region)
                        .map_or("h23", |(_, cycle)| cycle)
                });
                list(vec![cycle.to_string()])
            }
            LocaleMember::TimeZones => match &tag.region {
                None => Value::Undefined,
                Some(region) => list(
                    REGION_ZONES
                        .iter()
                        .find(|(held, _)| held == region)
                        .map(|(_, zones)| zones.split(' ').map(str::to_string).collect())
                        .unwrap_or_default(),
                ),
            },
            LocaleMember::TextInfo => {
                let script = tag.maximized().script.unwrap_or_default();
                let direction = if RIGHT_TO_LEFT.contains(&script.as_str()) {
                    "rtl"
                } else {
                    "ltr"
                };
                plain_object([("direction".to_string(), text(direction))])
            }
            LocaleMember::WeekInfo => {
                let region = tag.maximized().region.unwrap_or_default();
                let (_, first, _, weekend) = WEEK_DATA
                    .iter()
                    .find(|(held, _, _, _)| *held == region)
                    .or_else(|| WEEK_DATA.iter().find(|(held, _, _, _)| *held == "001"))
                    .copied()
                    .unwrap_or(("001", 1, 1, 96));
                let first = match tag.keyword("fw") {
                    Some(day) => ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
                        .iter()
                        .position(|name| *name == day)
                        .map_or(first, |index| index as u8 + 1),
                    None => first,
                };
                let weekend = (1..=7u8)
                    .filter(|day| weekend & (1 << (day - 1)) != 0)
                    .map(|day| Value::Number(f64::from(day)))
                    .collect();
                plain_object([
                    ("firstDay".to_string(), Value::Number(f64::from(first))),
                    ("weekend".to_string(), Self::new_array(weekend)),
                ])
            }
            LocaleMember::Constructor | LocaleMember::SupportedValuesOf => {
                unreachable!("answered above")
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_canonicalize_maximize_and_minimize_as_cldr_has_them() {
        let tag = |text: &str| LocaleTag::parse(text).expect("the tag should parse");
        assert_eq!(
            tag("EN-latn-us-u-NU-arab-ca-gregory").tag(),
            "en-Latn-US-u-ca-gregory-nu-arab"
        );
        assert_eq!(tag("de-u-kn-true").tag(), "de-u-kn");
        assert!(LocaleTag::parse("en-").is_none());
        assert!(LocaleTag::parse("e").is_none());
        assert!(LocaleTag::parse("en-u-ca-gregory-u-nu-latn").is_none());
        assert_eq!(tag("en").maximized().tag(), "en-Latn-US");
        assert_eq!(tag("zh-TW").maximized().tag(), "zh-Hant-TW");
        assert_eq!(tag("zh-Hant").maximized().tag(), "zh-Hant-TW");
        assert_eq!(tag("und-JP").maximized().tag(), "ja-Jpan-JP");
        assert_eq!(tag("sr").maximized().tag(), "sr-Cyrl-RS");
        assert_eq!(tag("en-Latn-US").minimized().tag(), "en");
        assert_eq!(tag("zh-Hant-TW").minimized().tag(), "zh-TW");
        assert_eq!(tag("en-GB").minimized().tag(), "en-GB");
    }

    // expected values are those of ICU 78
    #[test]
    fn requested_locales_are_canonical_and_choose_the_case_rules() {
        let document = Document::parse_markup("<p>x</p>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        for (source, expected) in [
            (
                "Intl.getCanonicalLocales(['iw', 'EN-us', 'he', 'sh', 'en-840', 'zh-hakka-hepburn', 'sgn-US']).join()",
                "he,en-US,sr-Latn,hak-hepburn,ase",
            ),
            (
                "Intl.getCanonicalLocales(['az-Cyrl-SU', 'en-u-attr-aaa-attr', 'en-t-iw', 'en-u-kn-yes']).join()",
                "az-Cyrl-AZ,en-u-aaa-attr,en-t-he,en-u-kn",
            ),
            (
                "Intl.getCanonicalLocales({length: 2, 1: new Intl.Locale('DE')}).join()",
                "de",
            ),
            ("Intl.getCanonicalLocales(5).length", "0"),
            (
                "new Intl.Locale('en', {language: 'iw', region: 'UK'}).toString()",
                "he-GB",
            ),
            (
                "Intl.NumberFormat.supportedLocalesOf(['EN-us', 'xx', 'iw', 'tlh', 'de-u-co-phonebk']).join()",
                "en-US,he,de-u-co-phonebk",
            ),
            (
                "new Intl.NumberFormat(['xx', 'de']).resolvedOptions().locale",
                "de",
            ),
            (
                "'I\\u0323\\u0307 \u{130}I'.toLocaleLowerCase('tr')",
                "i\u{323} i\u{131}",
            ),
            ("'i\u{131}'.toLocaleUpperCase(['tr', 'en'])", "\u{130}I"),
            ("'i\u{131}'.toLocaleUpperCase(['de', 'tr'])", "II"),
            (
                "'I\\u0300\u{cd}'.toLocaleLowerCase('lt')",
                "i\u{307}\u{300}i\u{307}\u{301}",
            ),
            ("'i\\u0307\\u0307'.toLocaleUpperCase('lt')", "I\u{307}"),
            (
                "'\u{3ac}\u{3c5}\u{3bb}\u{3bf}\u{3c2} \u{3ae} \u{3b8}\u{3ae} \u{1fb3}'.toLocaleUpperCase('el')",
                "\u{391}\u{3ab}\u{39b}\u{39f}\u{3a3} \u{389} \u{398}\u{397} \u{391}\u{399}",
            ),
        ] {
            assert_eq!(
                runtime.evaluate_script(source).unwrap(),
                expected,
                "{source}"
            );
        }
        for (source, expected) in [
            (
                "Intl.getCanonicalLocales(null)",
                "TypeError: Cannot convert undefined or null to object",
            ),
            (
                "Intl.getCanonicalLocales([5])",
                "TypeError: Language ID should be string or object.",
            ),
            (
                "Intl.Collator.supportedLocalesOf('en', {localeMatcher: 'x'})",
                "RangeError: Value x out of range for Intl.Collator.supportedLocalesOf options property localeMatcher",
            ),
            (
                "'i'.toLocaleUpperCase('x_y')",
                "RangeError: Incorrect locale information provided",
            ),
        ] {
            let source = format!(
                "(() => {{ try {{ {source} }} catch (error) {{ return String(error) }} }})()"
            );
            assert_eq!(
                runtime.evaluate_script(&source).unwrap(),
                expected,
                "{source}"
            );
        }
    }

    #[test]
    fn locales_answer_their_parts_and_preferences() {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const us = new Intl.Locale("en-US", { hourCycle: "h12", numeric: true });
                const seen = [us.toString(), us.baseName, us.region, us.script, us.numeric, us.hourCycle];
                seen.push(new Intl.Locale("en").maximize().toString(), new Intl.Locale("en-Latn-US").minimize().toString());
                const week = new Intl.Locale("en-US").getWeekInfo();
                seen.push(week.firstDay, week.weekend.join(), "minimalDays" in new Intl.Locale("de").getWeekInfo());
                seen.push(new Intl.Locale("ar").getTextInfo().direction, new Intl.Locale("en-GB").getHourCycles().join());
                seen.push(new Intl.Locale("en-IN").getTimeZones().join(), new Intl.Locale("en").getTimeZones());
                seen.push(Intl.supportedValuesOf("calendar").join(), Intl.supportedValuesOf("currency").includes("EUR"));
                for (make of [() => new Intl.Locale("not a tag"), () => Intl.Locale("en"), () => Intl.supportedValuesOf("x"),
                              () => new Intl.Locale("en", { hourCycle: "h13" })]) {
                    try { make(); } catch (error) { seen.push(error.name); }
                }
                seen.push(Object.prototype.toString.call(us), new Intl.Locale(us).toString());
                document.getElementById("out").textContent = seen.join("|");
                "#,
            )
            .expect("script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some(
                "en-US-u-hc-h12-kn|en-US|US||true|h12|en-Latn-US|en|7|6,7|false|rtl|h23|Asia/Kolkata||\
                 buddhist,gregory,persian,roc|true|RangeError|TypeError|RangeError|RangeError|[object Intl.Locale]|en-US-u-hc-h12-kn"
            )
        );
    }
}
