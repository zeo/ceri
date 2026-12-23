use super::locale_texts::{COUNTS, Operands, Texts, counted};
use super::*;

// the digit zero of each numbering system whose digits follow one another
pub(super) const NUMBERING_SYSTEMS: [(&str, u32); 77] = [
    ("adlm", 0x1e950),
    ("ahom", 0x11730),
    ("arab", 0x660),
    ("arabext", 0x6f0),
    ("bali", 0x1b50),
    ("beng", 0x9e6),
    ("bhks", 0x11c50),
    ("brah", 0x11066),
    ("cakm", 0x11136),
    ("cham", 0xaa50),
    ("deva", 0x966),
    ("diak", 0x11950),
    ("fullwide", 0xff10),
    ("gara", 0x10d40),
    ("gong", 0x11da0),
    ("gonm", 0x11d50),
    ("gujr", 0xae6),
    ("gukh", 0x16130),
    ("guru", 0xa66),
    ("hmng", 0x16b50),
    ("hmnp", 0x1e140),
    ("java", 0xa9d0),
    ("kali", 0xa900),
    ("kawi", 0x11f50),
    ("khmr", 0x17e0),
    ("knda", 0xce6),
    ("krai", 0x16d70),
    ("lana", 0x1a80),
    ("lanatham", 0x1a90),
    ("laoo", 0xed0),
    ("latn", 0x30),
    ("lepc", 0x1c40),
    ("limb", 0x1946),
    ("mathbold", 0x1d7ce),
    ("mathdbl", 0x1d7d8),
    ("mathmono", 0x1d7f6),
    ("mathsanb", 0x1d7ec),
    ("mathsans", 0x1d7e2),
    ("mlym", 0xd66),
    ("modi", 0x11650),
    ("mong", 0x1810),
    ("mroo", 0x16a60),
    ("mtei", 0xabf0),
    ("mymr", 0x1040),
    ("mymrepka", 0x116da),
    ("mymrpao", 0x116d0),
    ("mymrshan", 0x1090),
    ("mymrtlng", 0xa9f0),
    ("nagm", 0x1e4f0),
    ("newa", 0x11450),
    ("nkoo", 0x7c0),
    ("olck", 0x1c50),
    ("onao", 0x1e5f1),
    ("orya", 0xb66),
    ("osma", 0x104a0),
    ("outlined", 0x1ccf0),
    ("rohg", 0x10d30),
    ("saur", 0xa8d0),
    ("segment", 0x1fbf0),
    ("shrd", 0x111d0),
    ("sind", 0x112f0),
    ("sinh", 0xde6),
    ("sora", 0x110f0),
    ("sund", 0x1bb0),
    ("sunu", 0x11bf0),
    ("takr", 0x116c0),
    ("talu", 0x19d0),
    ("tamldec", 0xbe6),
    ("telu", 0xc66),
    ("thai", 0xe50),
    ("tibt", 0xf20),
    ("tirh", 0x114d0),
    ("tnsa", 0x16ac0),
    ("tols", 0x11de0),
    ("vaii", 0xa620),
    ("wara", 0x118e0),
    ("wcho", 0x1e2f0),
];

pub(in crate::script) fn numbering_systems() -> Vec<&'static str> {
    let mut names: Vec<&str> = NUMBERING_SYSTEMS.iter().map(|(name, _)| *name).collect();
    names.push("hanidec");
    names.sort_unstable();
    names
}

// a supported numbering system by its name, the chinese decimal digits among them
pub(super) fn numbering_system(name: &str) -> Option<&'static str> {
    if name.eq_ignore_ascii_case("hanidec") {
        return Some("hanidec");
    }
    NUMBERING_SYSTEMS
        .iter()
        .find(|(held, _)| held.eq_ignore_ascii_case(name))
        .map(|(held, _)| *held)
}

pub(super) fn digits_in(text: &str, system: &str) -> String {
    let zero = NUMBERING_SYSTEMS
        .iter()
        .find(|(name, _)| *name == system)
        .map(|(_, zero)| *zero);
    text.chars()
        .map(|character| match (character.to_digit(10), zero) {
            (Some(digit), Some(zero)) => char::from_u32(zero + digit).unwrap_or(character),
            (Some(digit), None) => "〇一二三四五六七八九"
                .chars()
                .nth(digit as usize)
                .unwrap_or(character),
            _ => character,
        })
        .collect()
}

// how a locale writes numbers in one numbering system
struct NumberTexts {
    texts: Texts,
    system: &'static str,
    // whether the rows for latin digits apply rather than those of the locale's own
    latin: bool,
    symbols: Vec<&'static str>,
}

// where each symbol lies in a row of them
const DECIMAL: usize = 0;
const GROUP: usize = 1;
const MINUS: usize = 2;
const PLUS: usize = 3;
const PERCENT: usize = 4;
const INFINITY: usize = 5;
const NAN: usize = 6;
const EXPONENT: usize = 7;
const APPROXIMATELY: usize = 8;
const RANGE: usize = 9;
const CURRENCY_DECIMAL: usize = 10;
const SYSTEM: usize = 11;
const CURRENCY_GROUP: usize = 12;

pub(in crate::script) fn default_numbering(locale: &str) -> &'static str {
    numbering_of(&Texts::formats(locale))
}

fn numbering_of(texts: &Texts) -> &'static str {
    texts
        .fields("symbols")
        .get(SYSTEM)
        .and_then(|name| numbering_system(name))
        .unwrap_or("latn")
}

// the minus a locale writes before a numbering system's digits
pub(super) fn minus_sign(locale: &str, system: &'static str) -> String {
    let texts = NumberTexts::new(locale, system);
    texts.sign(true).replace('-', texts.symbol(MINUS))
}

impl NumberTexts {
    fn new(locale: &str, system: &'static str) -> NumberTexts {
        let texts = Texts::formats(locale);
        let latin = numbering_of(&texts) != system;
        let mut found = NumberTexts {
            texts,
            system,
            latin,
            symbols: Vec::new(),
        };
        found.symbols = found.fields("symbols");
        // the arabic digits keep their own separators in every language
        if latin && matches!(system, "arab" | "arabext") {
            found.symbols.resize(13, "");
            found.symbols[DECIMAL] = "\u{66b}";
            found.symbols[CURRENCY_DECIMAL] = "\u{66b}";
            found.symbols[GROUP] = "\u{66c}";
            found.symbols[CURRENCY_GROUP] = "\u{66c}";
            found.symbols[APPROXIMATELY] = "~";
            found.symbols[MINUS] = "-";
            found.symbols[PERCENT] = "\u{66a}";
            found.symbols[EXPONENT] = if system == "arab" {
                "\u{627}\u{633}"
            } else {
                "\u{d7}\u{6f1}\u{6f0}^"
            };
        }
        found
    }

    // a row for the numbering system in use
    fn fields(&self, key: &str) -> Vec<&'static str> {
        if self.latin {
            let fields = self.texts.fields(&format!("{key}:latn"));
            if !fields.is_empty() {
                return fields;
            }
        }
        self.texts.fields(key)
    }

    fn symbol(&self, index: usize) -> &'static str {
        self.symbols.get(index).copied().unwrap_or_default()
    }

    // a percent or currency pattern, or a sign on its own, filled in
    fn push_signed(&self, parts: &mut Parts, pattern: &str, currency: &str) {
        for character in pattern.chars() {
            match character {
                '-' => push_part(parts, "minusSign", self.symbol(MINUS)),
                '+' => push_part(parts, "plusSign", self.symbol(PLUS)),
                '~' => push_part(parts, "approximatelySign", self.symbol(APPROXIMATELY)),
                '%' => push_part(parts, "percentSign", self.symbol(PERCENT)),
                '\u{a4}' => push_affix(parts, "currency", currency),
                _ => push_part(parts, "literal", character.encode_utf8(&mut [0; 4])),
            }
        }
    }

    // a sign with the direction marks written around it, as a pattern
    fn sign(&self, negative: bool) -> String {
        let sign = if negative { '-' } else { '+' };
        match self.system {
            "arab" if self.latin => return format!("\u{61c}{sign}"),
            "arabext" if self.latin => return format!("\u{200e}{sign}\u{200e}"),
            _ => {}
        }
        let percent = self.fields("percent");
        let pattern = percent.get(if negative { 1 } else { 2 }).unwrap_or(&"");
        let (before, after) = pattern.split_once("{0}").unwrap_or((pattern, ""));
        let side = if before.contains(sign) { before } else { after };
        side.chars()
            .filter(|&character| character == sign || is_direction_mark(character))
            .collect()
    }
}

fn is_direction_mark(character: char) -> bool {
    matches!(character, '\u{200e}' | '\u{200f}' | '\u{61c}')
}

type Parts = Vec<(&'static str, String)>;

fn push_part(parts: &mut Parts, kind: &'static str, text: &str) {
    if text.is_empty() {
        return;
    }
    match parts.last_mut() {
        Some(("literal", last)) if kind == "literal" => last.push_str(text),
        _ => parts.push((kind, text.to_string())),
    }
}

// a pattern's text beside the number: the spaces at its ends as literals and the name between
// them, spaces and all, as one part
fn push_affix(parts: &mut Parts, kind: &'static str, affix: &str) {
    let name = affix.trim_matches(|end: char| end.is_whitespace() || is_direction_mark(end));
    let start = affix.find(name).unwrap_or(0);
    push_part(parts, "literal", &affix[..start]);
    push_part(parts, kind, name);
    push_part(parts, "literal", &affix[start + name.len()..]);
}

// a currency as the display option writes it
fn currency_text(texts: &Texts, code: &str, display: &str) -> String {
    let symbols = texts.fields(&format!("symbol:{code}"));
    match display {
        "code" => None,
        "narrowSymbol" => symbols.last(),
        _ => symbols.first(),
    }
    .map_or_else(|| code.to_string(), |symbol| (*symbol).to_string())
}

// the fraction digits a currency is given to unless it is told
pub(super) fn currency_digits(code: &str) -> usize {
    match code {
        "AFN" | "ALL" | "BIF" | "CLP" | "COP" | "DJF" | "GNF" | "HUF" | "IDR" | "IQD" | "IRR"
        | "ISK" | "JPY" | "KMF" | "KPW" | "KRW" | "LAK" | "LBP" | "MGA" | "MMK" | "PKR" | "PYG"
        | "RWF" | "SLL" | "SOS" | "SYP" | "UGX" | "VND" | "VUV" | "XAF" | "XOF" | "XPF" | "YER" => {
            0
        }
        "BHD" | "JOD" | "KWD" | "LYD" | "OMR" | "TND" => 3,
        _ => 2,
    }
}

fn push_grouped_integer(
    integer: &str,
    separator: &str,
    sizes: (usize, usize),
    system: &str,
    parts: &mut Parts,
) {
    let mut starts = vec![0];
    let mut left = integer.len();
    let mut size = sizes.0;
    while left > size && size > 0 {
        left -= size;
        starts.insert(1, left);
        size = sizes.1;
    }
    starts.push(integer.len());
    for (index, group) in starts.windows(2).enumerate() {
        if index > 0 {
            parts.push(("group", separator.to_string()));
        }
        parts.push(("integer", digits_in(&integer[group[0]..group[1]], system)));
    }
}

// a finite number's digits and what is written beside them, before any sign
struct Written {
    parts: Parts,
    // the compact pattern around the digits
    compact: Option<&'static str>,
    operands: Option<Operands>,
    zero: bool,
}

// a number to format, its value for the sign and the digits it is written from
#[derive(Clone)]
pub(in crate::script) struct Amount {
    pub(super) value: f64,
    digits: Vec<u8>,
    exponent: i32,
}

impl From<f64> for Amount {
    fn from(value: f64) -> Self {
        let (digits, exponent) = if value.is_finite() && value != 0.0 {
            shortest_digits(value.abs())
        } else {
            (vec![0], 0)
        };
        Self {
            value,
            digits,
            exponent,
        }
    }
}

impl Amount {
    // a decimal number as text, which may hold more digits than a double or be past its range
    pub(super) fn exact(text: &str) -> Self {
        let (mantissa, power) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
        let unsigned = mantissa.trim_start_matches(['+', '-']);
        let (integer, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
        let all = integer.bytes().chain(fraction.bytes());
        let zeros = all.clone().take_while(|&digit| digit == b'0').count();
        let digits: Vec<u8> = all.skip(zeros).map(|digit| digit - b'0').collect();
        if digits.is_empty() {
            return Self::from(if text.starts_with('-') { -0.0 } else { 0.0 });
        }
        let power: i32 = power.parse().unwrap_or(0);
        Self {
            value: if text.starts_with('-') { -1.0 } else { 1.0 },
            exponent: integer.len() as i32 - 1 - zeros as i32 + power,
            digits,
        }
    }

    fn same(&self, other: &Self) -> bool {
        self.value.to_bits() == other.value.to_bits()
            && self.exponent == other.exponent
            && self.digits == other.digits
    }
}

fn written(options: &NumberOptions, texts: &NumberTexts, amount: &Amount) -> Written {
    let scaled = amount.value;
    if !scaled.is_finite() {
        let (kind, symbol) = if scaled.is_nan() {
            ("nan", NAN)
        } else {
            ("infinity", INFINITY)
        };
        return Written {
            parts: vec![(kind, texts.symbol(symbol).to_string())],
            compact: None,
            operands: None,
            zero: scaled.is_nan(),
        };
    }
    let (digits, exponent) = (&amount.digits, amount.exponent);
    let below_zero = scaled.is_sign_negative();
    let (mut integer, mut fraction) = rounded(options, digits, exponent, below_zero);
    let mut exponent_shown = None;
    let mut moved = 0;
    if let Some(step) = options.exponent_step {
        let mut power = if scaled == 0.0 {
            0
        } else {
            exponent - exponent.rem_euclid(step)
        };
        (integer, fraction) = rounded(options, digits, exponent - power, below_zero);
        // a carry such as 9.9999 to 10 moves the exponent on
        if scaled != 0.0 && integer.len() as i32 > exponent - power + 1 {
            power = exponent + 1 - (exponent + 1).rem_euclid(step);
            (integer, fraction) = rounded(options, digits, exponent - power, below_zero);
        }
        exponent_shown = Some(power);
        moved = power;
    }
    let mut compact = None;
    if let (Some(long), false) = (options.compact, scaled == 0.0) {
        let display = if long { "long" } else { "short" };
        let mut magnitude = exponent;
        let mut carried = false;
        loop {
            let row = texts
                .texts
                .fields(&format!("compact:{display}{}", magnitude.min(14)));
            let width = row.first().and_then(|width| width.parse::<i32>().ok());
            let width = width.filter(|width| *width > 0);
            let shift = width.map_or(0, |width| magnitude.min(14) + 1 - width);
            (integer, fraction) = rounded(options, digits, exponent - shift, below_zero);
            // rounding can carry into the next size up, 999,999 becoming 1M and not 1000K
            let rounded_magnitude = integer.len() as i32 - 1 + shift;
            if !carried && integer != "0" && rounded_magnitude > magnitude {
                magnitude = rounded_magnitude;
                carried = true;
                continue;
            }
            if width.is_some() {
                let one = integer == "1" && fraction.bytes().all(|digit| digit == b'0');
                let exact = row.get(1).filter(|form| one && !form.is_empty());
                let count = texts
                    .texts
                    .count(false, &Operands::written(&integer, &fraction, 0));
                compact = Some(exact.copied().unwrap_or_else(|| counted(&row[2..], count)));
                moved = shift;
            }
            break;
        }
    }
    if options.strip_integer_zeros && fraction.bytes().all(|digit| digit == b'0') {
        fraction.clear();
    }
    let zero = integer
        .bytes()
        .chain(fraction.bytes())
        .all(|digit| digit == b'0');
    let operands = Some(Operands::written(&integer, &fraction, moved));
    let mut parts = Vec::new();
    let integer = format!("{integer:0>width$}", width = options.minimum_integer);
    let grouping = texts.fields("grouping");
    let size = |index: usize| {
        let size = grouping.get(index).and_then(|size| size.parse().ok());
        size.filter(|size| *size > 0)
    };
    let sizes = (size(0).unwrap_or(3), size(1).unwrap_or(3));
    let wanted = size(2);
    let from = match options.grouping {
        "always" => Some(sizes.0 + 1),
        "min2" => wanted.map(|wanted: usize| wanted.max(sizes.0 + 2)),
        "auto" => wanted,
        _ => None,
    };
    let (point, group) = if matches!(options.style, NumberStyle::Currency(_)) {
        (CURRENCY_DECIMAL, CURRENCY_GROUP)
    } else {
        (DECIMAL, GROUP)
    };
    if from.is_some_and(|from| integer.len() >= from) {
        push_grouped_integer(
            &integer,
            texts.symbol(group),
            sizes,
            texts.system,
            &mut parts,
        );
    } else {
        parts.push(("integer", digits_in(&integer, texts.system)));
    }
    if !fraction.is_empty() {
        parts.push(("decimal", texts.symbol(point).to_string()));
        parts.push(("fraction", digits_in(&fraction, texts.system)));
    }
    if let Some(power) = exponent_shown {
        parts.push(("exponentSeparator", texts.symbol(EXPONENT).to_string()));
        if power < 0 {
            let mut sign = Vec::new();
            texts.push_signed(&mut sign, &texts.sign(true), "");
            for (kind, text) in sign {
                let kind = if kind == "minusSign" {
                    "exponentMinusSign"
                } else {
                    kind
                };
                parts.push((kind, text));
            }
        }
        let shown = digits_in(&power.unsigned_abs().to_string(), texts.system);
        parts.push(("exponentInteger", shown));
    }
    Written {
        parts,
        compact,
        operands,
        zero,
    }
}

// a number with what is written around it: the sign, currency and compact name, and outside
// those a name spelled out
struct Pieces {
    outer: (Parts, Parts),
    middle: (Parts, Parts),
    number: Parts,
}

impl Pieces {
    fn joined(self) -> Parts {
        let mut parts = Vec::with_capacity(self.number.len() + 4);
        let (outer, middle) = (self.outer, self.middle);
        for (kind, text) in [outer.0, middle.0, self.number, middle.1, outer.1]
            .into_iter()
            .flatten()
        {
            push_part(&mut parts, kind, &text);
        }
        parts
    }
}

pub(super) fn format_number_parts(options: &NumberOptions, value: impl Into<Amount>) -> Parts {
    let value = value.into();
    number_pieces(options, &value, &value, &value, false).joined()
}

// a number whose name takes the plural of the range it is an end of, and with the sign for about
// when both ends are written the same
fn number_pieces(
    options: &NumberOptions,
    value: &Amount,
    start: &Amount,
    end: &Amount,
    about: bool,
) -> Pieces {
    let texts = NumberTexts::new(&options.locale, options.numbering);
    let mut amount = value.clone();
    if matches!(options.style, NumberStyle::Percent) && value.value != 0.0 {
        amount.exponent += 2;
    }
    let scaled = value.value;
    let Written {
        parts: number,
        compact,
        operands,
        zero,
    } = written(options, &texts, &amount);
    let negative = scaled.is_sign_negative() && !scaled.is_nan();
    let sign = match options.sign {
        "never" => None,
        "always" => Some(negative),
        "exceptZero" => (!zero).then_some(negative),
        "negative" => (negative && !zero).then_some(true),
        _ => negative.then_some(true),
    };
    let sign_text = sign.map_or_else(String::new, |negative| texts.sign(negative));
    let form = match sign {
        // the sign for about stands where a minus would
        None if about
            && !matches!(options.style, NumberStyle::Currency(_) if options.accounting) =>
        {
            1
        }
        None => 0,
        Some(true) => 1,
        Some(false) => 2,
    };
    // the arabic digits bring their own direction marks to another language's pattern
    let arabic = texts.latin && matches!(texts.system, "arab" | "arabext");
    let row = |key: &str, form: usize| {
        let pattern = texts.fields(key).get(form).copied().unwrap_or("{0}");
        if !arabic {
            return pattern.to_string();
        }
        let plain = if sign == Some(true) { "-" } else { "+" };
        pattern.replacen(plain, &sign_text, 1)
    };
    let mut symbol = String::new();
    let mut percent = "percentSign";
    let mut pattern = match &options.style {
        NumberStyle::Percent => row("percent", form),
        // icu writes a short percent unit the way it does a percentage
        NumberStyle::Unit(unit, display)
            if unit == "percent" && *display != "long" && options.compact.is_none() =>
        {
            percent = "unit";
            row("percent", form)
        }
        NumberStyle::Currency(code) if options.currency_display != "name" => {
            symbol = currency_text(&texts.texts, code, options.currency_display);
            let (key, code_key, form) = if compact.is_some() {
                ("currencycompact", "currencycompact", 0)
            } else {
                let form = form + if options.accounting { 3 } else { 0 };
                ("currency", "currencycode", form)
            };
            let pattern = row(key, form);
            // a currency that ends in a letter next to the number has its own spacing
            let before = pattern.find('\u{a4}') < pattern.find("{0}");
            let beside = if before {
                symbol.chars().next_back()
            } else {
                symbol.chars().next()
            };
            let lettered = beside.is_some_and(|end| end.is_alphanumeric() || end == '.');
            if compact.is_some() {
                sign_text.clone() + &row(key, usize::from(lettered))
            } else if arabic && texts.system == "arab" {
                format!("{sign_text}{{0}}\u{a0}\u{a4}")
            } else if lettered {
                row(code_key, form)
            } else {
                pattern
            }
        }
        _ => format!("{sign_text}{{0}}"),
    };
    if arabic && texts.system == "arab" {
        pattern = pattern.replacen('%', "%\u{61c}", 1);
    }
    if symbol.ends_with('.') && symbol.starts_with(|first| ('\u{600}'..='\u{6ff}').contains(&first))
    {
        // kept from turning around at the full stop that ends it
        pattern = pattern.replacen('\u{a4}', "\u{a4}\u{200f}", 1);
    }
    if about {
        let minus = texts.sign(true);
        if sign.is_none() && pattern.contains(&minus) {
            pattern = pattern.replacen(&minus, "~", 1);
        } else {
            let place = pattern.find(['-', '+']).unwrap_or(0);
            let before = &pattern[..place];
            let place = before.strip_suffix(is_direction_mark).unwrap_or(before);
            pattern.insert(place.len(), '~');
        }
    }
    let (before, after) = pattern.split_once("{0}").unwrap_or(("", &pattern));
    let (inner_before, inner_after) = compact
        .map(|pattern| pattern.split_once("{0}").unwrap_or((pattern, "")))
        .unwrap_or_default();
    let spaced = symbol.is_empty() || texts.fields("currencycompact").get(2) != Some(&"tight");
    let [inner_before, inner_after] =
        [inner_before, inner_after].map(|name| if spaced { name } else { name.trim() });
    let mut middle = (Vec::new(), Vec::new());
    texts.push_signed(&mut middle.0, before, &symbol);
    push_affix(&mut middle.0, "compact", inner_before);
    push_affix(&mut middle.1, "compact", inner_after);
    texts.push_signed(&mut middle.1, after, &symbol);
    for (kind, _) in middle.0.iter_mut().chain(&mut middle.1) {
        if *kind == "percentSign" {
            *kind = percent;
        }
    }
    let count = || {
        if start.same(end) {
            return plural_index(&texts, &operands);
        }
        let [start, end] =
            [start, end].map(|end| plural_index(&texts, &written(options, &texts, end).operands));
        range_index(&texts, start, end)
    };
    let (name, kind) = match &options.style {
        NumberStyle::Unit(unit, display) if percent != "unit" => {
            (unit_pattern(&texts.texts, unit, display, count()), "unit")
        }
        NumberStyle::Currency(code) if options.currency_display == "name" => {
            let names = Texts::names(&options.locale);
            let forms = names.fields(&format!("currency:{code}"));
            let count = count();
            let name = match forms.get(1..) {
                Some(forms) if !forms.is_empty() => counted(forms, count),
                _ => forms.first().copied().unwrap_or(code),
            };
            let pattern = names.fields("currencyname");
            let pattern = match pattern.is_empty() {
                true => "{0} \u{a4}",
                false => counted(&pattern, count),
            };
            (pattern.replace('\u{a4}', name), "currency")
        }
        _ => ("{0}".to_string(), "literal"),
    };
    // some languages have a word for one or two of a thing that leaves the number out
    let wordless = |name: &str| !name.contains("{0}");
    let number =
        if wordless(&name) || compact.is_some_and(|name| !name.is_empty() && wordless(name)) {
            Vec::new()
        } else {
            number
        };
    let (before, after) = name.split_once("{0}").unwrap_or((&name, ""));
    let mut outer = (Vec::new(), Vec::new());
    push_affix(&mut outer.0, kind, before);
    push_affix(&mut outer.1, kind, after);
    Pieces {
        outer,
        middle,
        number,
    }
}

// infinity and what is no number have no digits to count by
fn plural_index(texts: &NumberTexts, operands: &Option<Operands>) -> usize {
    operands.as_ref().map_or(COUNTS.len() - 1, |operands| {
        texts.texts.count(false, operands)
    })
}

// the plural a number takes as it is written
pub(super) fn plural_category(options: &NumberOptions, ordinal: bool, value: f64) -> &'static str {
    let texts = NumberTexts::new(&options.locale, options.numbering);
    let count = written(options, &texts, &value.into())
        .operands
        .map_or(COUNTS.len() - 1, |operands| {
            texts.texts.count(ordinal, &operands)
        });
    COUNTS[count]
}

// the plural of a range, which each language works out from those of its two ends
pub(super) fn plural_range(
    options: &NumberOptions,
    ordinal: bool,
    start: f64,
    end: f64,
) -> &'static str {
    let texts = NumberTexts::new(&options.locale, options.numbering);
    let [start, end] = [start, end].map(|value| {
        let operands = written(options, &texts, &value.into()).operands;
        operands.map_or(COUNTS.len() - 1, |operands| {
            texts.texts.count(ordinal, &operands)
        })
    });
    COUNTS[range_index(&texts, start, end)]
}

fn range_index(texts: &NumberTexts, start: usize, end: usize) -> usize {
    let row = texts.texts.get("ranges").unwrap_or_default();
    let digit = row.as_bytes().get(start * COUNTS.len() + end);
    digit.map_or(COUNTS.len() - 1, |digit| usize::from(digit - b'0'))
}

// the pattern a sanctioned unit is written with, "{0} km" for kilometers
fn unit_pattern(texts: &Texts, unit: &str, display: &str, count: usize) -> String {
    let row = |unit: &str| texts.fields(&format!("unit:{display}:{unit}"));
    let whole = row(unit);
    if !whole.is_empty() {
        return counted(&whole, count).to_string();
    }
    let Some((above, below)) = unit.split_once("-per-") else {
        return format!("{{0}} {unit}");
    };
    let above = counted(&row(above), count);
    match texts.get(&format!("per:{display}:{below}")) {
        Some(per) => per.replace("{0}", above),
        None => format!("{above}/{below}"),
    }
}

// both ends with their source, what is written around both said once as icu does, and spaces
// about the separator when some of it repeats
pub(super) fn format_number_range_parts(
    options: &NumberOptions,
    start: &Amount,
    end: &Amount,
) -> Vec<(&'static str, String, &'static str)> {
    let texts = NumberTexts::new(&options.locale, options.numbering);
    let [first, last] = [start, end].map(|value| number_pieces(options, value, start, end, false));
    let same = first.outer == last.outer && first.middle == last.middle;
    if same && first.number == last.number {
        return number_pieces(options, start, start, end, true)
            .joined()
            .into_iter()
            .map(|(kind, text)| (kind, text, "shared"))
            .collect();
    }
    let length = |parts: &(Parts, Parts)| {
        let sides = parts.0.iter().chain(&parts.1);
        sides.map(|(_, text)| text.chars().count()).sum::<usize>()
    };
    let outer_shared = first.outer == last.outer;
    // a lone character such as a percent sign is said at both ends
    let middle_shared = same && length(&first.middle) > 1;
    let repeats = (!outer_shared && length(&first.outer) > 0)
        || (!middle_shared && length(&first.middle) > 0)
        || first
            .number
            .iter()
            .any(|(kind, _)| *kind == "exponentSeparator");
    let mut separator = texts.symbol(RANGE).to_string();
    if repeats {
        if !separator.starts_with(char::is_whitespace) {
            separator.insert(0, ' ');
        }
        if !separator.ends_with(char::is_whitespace) {
            separator.push(' ');
        }
    }
    let source = |shared: bool, own: &'static str| if shared { "shared" } else { own };
    let mut out = Vec::new();
    let mut add = |parts: Parts, source: &'static str| {
        out.extend(parts.into_iter().map(|(kind, text)| (kind, text, source)));
    };
    add(first.outer.0, source(outer_shared, "startRange"));
    add(first.middle.0, source(middle_shared, "startRange"));
    add(first.number, "startRange");
    if !middle_shared {
        add(first.middle.1, "startRange");
    }
    if !outer_shared {
        add(first.outer.1, "startRange");
    }
    add(vec![("literal", separator)], "shared");
    if !outer_shared {
        add(last.outer.0, "endRange");
    }
    if !middle_shared {
        add(last.middle.0, "endRange");
    }
    add(last.number, "endRange");
    add(last.middle.1, source(middle_shared, "endRange"));
    add(last.outer.1, source(outer_shared, "endRange"));
    out
}
