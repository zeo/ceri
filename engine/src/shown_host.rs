// how a host is written where the user reads it. an address holds international names in punycode,
// and a name is written out only where nobody takes it for another one: by the rules that chromium
// publishes in docs/idn.md, after the "highly restrictive" level of UTS 39

use crate::script::has_property;
use crate::weburl::punycode;

// scripts in everyday use, after UAX 31
const SCRIPTS: [&str; 27] = [
    "Latin",
    "Cyrillic",
    "Greek",
    "Armenian",
    "Hebrew",
    "Arabic",
    "Thaana",
    "Devanagari",
    "Bengali",
    "Gurmukhi",
    "Gujarati",
    "Oriya",
    "Tamil",
    "Telugu",
    "Kannada",
    "Malayalam",
    "Sinhala",
    "Thai",
    "Lao",
    "Tibetan",
    "Myanmar",
    "Georgian",
    "Ethiopic",
    "Khmer",
    "Hangul",
    "Han",
    "Bopomofo",
];

// scripts that are written together
const TOGETHER: [&[&str]; 3] = [
    &["Latin", "Han", "Hiragana", "Katakana"],
    &["Latin", "Han", "Bopomofo"],
    &["Latin", "Han", "Hangul"],
];

// letters that pass for latin ones, and the countries whose names may consist of them
const LOOK_LATIN: [(&str, &[&str]); 5] = [
    (
        "асԁеһіјӏорԗԛѕԝхуъьҽпгѵѡ",
        &["bg", "by", "kz", "ru", "su", "ua", "uz"],
    ),
    ("αγικνρυωηοτ", &["gr"]),
    ("ագզէլհյոսւօ", &["am"]),
    ("იოყძხჽჿ", &["ge"]),
    ("דוחיןסװײ", &["il"]),
];

pub fn shown_host(host: &str) -> String {
    if !host.contains("xn--") {
        return host.to_string();
    }
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) => (name, format!(":{port}")),
        None => (host, String::new()),
    };
    let country = name.trim_end_matches('.').rsplit('.').next().unwrap_or("");
    let labels: Vec<_> = name
        .split('.')
        .map(|label| written_out(label, country).unwrap_or_else(|| label.to_string()))
        .collect();
    labels.join(".") + &port
}

fn is_of(script: &str, letter: char) -> bool {
    has_property(&format!("scx={script}"), letter)
}

fn is_japanese(letter: char) -> bool {
    ["Hiragana", "Katakana", "Han"]
        .iter()
        .any(|script| is_of(script, letter))
}

fn written_out(label: &str, country: &str) -> Option<String> {
    let encoded = label.strip_prefix("xn--")?;
    let letters = decode(encoded)?;
    let text: String = letters.iter().collect();
    if text.is_ascii() || punycode(&text) != encoded || text.to_lowercase() != text {
        return None;
    }
    let plain = |letter: char| letter.is_ascii_digit() || letter == '-';
    // accents of their own: the letters that have one in use have it built in
    if letters
        .iter()
        .any(|letter| ('\u{300}'..='\u{36f}').contains(letter))
    {
        return None;
    }
    if !letters.iter().all(|&letter| {
        plain(letter)
            || letter == '\u{30fb}'
            || ["L", "M", "Nd"]
                .iter()
                .any(|kind| has_property(kind, letter))
    }) {
        return None;
    }
    let covers = |scripts: &[&str]| {
        letters
            .iter()
            .all(|&letter| plain(letter) || scripts.iter().any(|script| is_of(script, letter)))
    };
    let alone = SCRIPTS.iter().any(|script| covers(&[script]));
    if !alone && !TOGETHER.iter().any(|scripts| covers(scripts)) {
        return None;
    }
    // of the letters that latin borrowed or added, only those that a language writes, and only
    // among each other
    let foreign_latin = |letter: char| !letter.is_ascii() && has_property("sc=Latin", letter);
    if letters.iter().any(|&letter| foreign_latin(letter))
        && !(covers(&["Latin"])
            && letters
                .iter()
                .all(|&letter| letter.is_ascii() || is_written(letter, country)))
    {
        return None;
    }
    // older letters of the cyrillic script are not in use
    if letters
        .iter()
        .any(|&letter| is_of("Cyrillic", letter) && !('\u{430}'..='\u{52f}').contains(&letter))
    {
        return None;
    }
    let foreign = || letters.iter().filter(|&&letter| !plain(letter));
    if country.is_ascii()
        && !country.starts_with("xn--")
        && LOOK_LATIN.iter().any(|(alike, countries)| {
            !countries.contains(&country) && foreign().all(|&letter| alike.contains(letter))
        })
    {
        return None;
    }
    // digits of one kind, and beside them something to read
    let mut zeros: Vec<u32> = letters
        .iter()
        .filter(|&&letter| has_property("Nd", letter))
        .map(|&letter| zero_of(letter))
        .collect();
    zeros.sort_unstable();
    zeros.dedup();
    if zeros.len() > 1 || !foreign().any(|&letter| has_property("L", letter)) {
        return None;
    }
    for (at, &letter) in letters.iter().enumerate() {
        let before = at.checked_sub(1).map(|at| letters[at]);
        let after = letters.get(at + 1).copied();
        let near = |letter: Option<char>| letter.is_some_and(is_japanese);
        let fits = match letter {
            // between japanese words, and like a slash or dash anywhere else
            '\u{30fb}' => near(before) && near(after),
            '\u{30fc}' => {
                before.is_some_and(|letter| is_of("Hiragana", letter) || is_of("Katakana", letter))
            }
            '\u{30ce}' | '\u{30f3}' | '\u{30bd}' | '\u{30be}' | '\u{4e00}' | '\u{3127}' => {
                letters.len() == 1 || near(before) || near(after)
            }
            _ => true,
        };
        if !fits {
            return None;
        }
    }
    Some(text)
}

fn is_written(letter: char, country: &str) -> bool {
    match letter {
        '\u{131}' => matches!(country, "tr" | "az"),
        '\u{f0}' | '\u{fe}' => matches!(country, "is" | "fo"),
        '\u{259}' => country == "az",
        '\u{138}' | '\u{149}' => false,
        '\u{df}'..='\u{17e}' | '\u{1a1}' | '\u{1b0}' | '\u{1cd}'..='\u{1dc}' => true,
        '\u{1e7}' | '\u{219}' | '\u{21b}' | '\u{1e01}'..='\u{1e99}' | '\u{1ea0}'..='\u{1ef9}' => {
            true
        }
        _ => false,
    }
}

// the zero of the digits that one is of, as every kind is ten code points in a row
fn zero_of(digit: char) -> u32 {
    let mut zero = u32::from(digit);
    for _ in 0..9 {
        match char::from_u32(zero - 1).filter(|&before| has_property("Nd", before)) {
            Some(before) => zero = u32::from(before),
            None => break,
        }
    }
    zero
}

// the other way around from weburl::punycode, after rfc 3492
fn decode(encoded: &str) -> Option<Vec<char>> {
    let (basic, rest) = encoded.rsplit_once('-').unwrap_or(("", encoded));
    let mut output: Vec<char> = basic.chars().collect();
    let (mut point, mut at, mut bias) = (128_u32, 0_u32, 72_u32);
    let mut digits = rest.bytes().peekable();
    while digits.peek().is_some() {
        let start = at;
        let mut weight = 1_u32;
        for k in (36..).step_by(36) {
            let digit = match digits.next()? {
                letter @ b'a'..=b'z' => letter - b'a',
                number @ b'0'..=b'9' => number - b'0' + 26,
                _ => return None,
            };
            let digit = u32::from(digit);
            at = at.checked_add(digit.checked_mul(weight)?)?;
            let least = k.clamp(bias + 1, bias + 26) - bias;
            if digit < least {
                break;
            }
            weight = weight.checked_mul(36 - least)?;
        }
        let length = output.len() as u32 + 1;
        let mut delta = (at - start) / if start == 0 { 700 } else { 2 };
        delta += delta / length;
        let mut k = 0;
        while delta > 455 {
            delta /= 35;
            k += 36;
        }
        bias = k + 36 * delta / (delta + 38);
        point = point.checked_add(at / length)?;
        at %= length;
        output.insert(at as usize, char::from_u32(point)?);
        at += 1;
    }
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(name: &str) -> String {
        let ascii: Vec<_> = name
            .split('.')
            .map(|label| match label.is_ascii() {
                true => label.to_string(),
                false => format!("xn--{}", punycode(label)),
            })
            .collect();
        let shown = shown_host(&ascii.join("."));
        assert!(shown == name || shown.is_ascii(), "{name} {shown}");
        shown
    }

    #[test]
    fn names_of_one_language_are_written_out() {
        for name in [
            "münchen.de",
            "café.example.com",
            "việtnam.vn",
            "президент.рф",
            "пример.com",
            "сахар.ru",
            "παράδειγμα.gr",
            "東京.jp",
            "ドメイン名例.jp",
            "nihon日本語ひらカナ.com",
            "コーヒー.jp",
            "ニュース・スポーツ.jp",
            "한국abc.kr",
            "中文网.中国",
            "مثال.com",
            "उदाहरण.भारत",
            "ตัวอย่าง.th",
            "diyarbakır.tr",
            "ísland-það.is",
        ] {
            assert_eq!(shown(name), name);
        }
        assert_eq!(
            shown_host("xn--mnchen-3ya.de:8443"),
            "münchen.de:8443".to_string()
        );
    }

    #[test]
    fn names_that_pass_for_others_stay_in_punycode() {
        for name in [
            // one cyrillic letter in a latin name, and a name of cyrillic letters alone
            "pаypal.com",
            "аррӏе.com",
            "раура.com",
            "ехаmple.com",
            // greek and latin, latin with an accent in another script
            "gοοgle.com",
            "é東京.jp",
            "νικη.com",
            // two scripts that nobody writes together
            "рф한국.com",
            "עבריتعربي.com",
            // letters of phonetics and of one language elsewhere
            "ɡoogle.com",
            "faceboоk.com",
            "paypaı.com",
            "þaypal.com",
            "əbay.com",
            // characters that look like signs, and digits of two kinds
            "exampleノlogin.com",
            "example・com.jp",
            "aー.com",
            "٣3مثال.com",
            "०१.com",
            // marks that belong to no letter there
            "exam\u{307}ple.com",
            "exa\u{338}mple.com",
            "a\u{200d}b.com",
        ] {
            assert!(shown(name).is_ascii(), "{name}");
        }
        // what is no punycode, or not the punycode of what it says
        for host in ["xn--a", "xn--9", "xn--\u{e9}", "xn--abc-", "example.com"] {
            assert_eq!(shown_host(host), host);
        }
        assert_eq!(shown_host("xn--99999999999.com"), "xn--99999999999.com");
    }
}
