// the text encodings of the Encoding Standard, whose tables tools/encoding_tables.py packs into
// encoding_tables.bin, and what says which of them a page, script or sheet is in

use std::borrow::Cow;
use std::sync::LazyLock;

static TABLES: &[u8; 179_907] = include_bytes!("encoding_tables.bin");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum Encoding {
    #[default]
    Utf8,
    Utf16Le,
    Utf16Be,
    // a place in SINGLE
    Single(u8),
    Gbk,
    Gb18030,
    Big5,
    EucJp,
    Iso2022Jp,
    ShiftJis,
    EucKr,
    UserDefined,
    // stands for encodings that hide markup from who does not know them, and reads none of it
    Replacement,
}

use Encoding as E;

// the name of each single-byte encoding and which upper half it has
const SINGLE: [(&str, usize); 28] = [
    ("IBM866", 0),
    ("ISO-8859-2", 1),
    ("ISO-8859-3", 2),
    ("ISO-8859-4", 3),
    ("ISO-8859-5", 4),
    ("ISO-8859-6", 5),
    ("ISO-8859-7", 6),
    ("ISO-8859-8", 7),
    ("ISO-8859-10", 8),
    ("ISO-8859-13", 9),
    ("ISO-8859-14", 10),
    ("ISO-8859-15", 11),
    ("ISO-8859-16", 12),
    ("KOI8-R", 13),
    ("KOI8-U", 14),
    ("macintosh", 15),
    ("windows-874", 16),
    ("windows-1250", 17),
    ("windows-1251", 18),
    ("windows-1252", 19),
    ("windows-1253", 20),
    ("windows-1254", 21),
    ("windows-1255", 22),
    ("windows-1256", 23),
    ("windows-1257", 24),
    ("windows-1258", 25),
    ("x-mac-cyrillic", 26),
    ("ISO-8859-8-I", 7),
];

const LABELS: [(Encoding, &str); 40] = [
    (
        E::Utf8,
        "utf-8 utf8 unicode-1-1-utf-8 unicode11utf8 unicode20utf8 x-unicode20utf8",
    ),
    (
        E::Single(19),
        "windows-1252 iso-8859-1 latin1 ascii us-ascii ansi_x3.4-1968 cp1252 cp819 csisolatin1 \
         ibm819 iso-ir-100 iso8859-1 iso88591 iso_8859-1 iso_8859-1:1987 l1 x-cp1252",
    ),
    (E::Single(18), "windows-1251 cp1251 x-cp1251"),
    (
        E::ShiftJis,
        "shift_jis shift-jis sjis x-sjis csshiftjis ms932 ms_kanji windows-31j",
    ),
    (E::EucJp, "euc-jp cseucpkdfmtjapanese x-euc-jp"),
    (E::Iso2022Jp, "iso-2022-jp csiso2022jp"),
    (
        E::Gbk,
        "gbk gb2312 chinese csgb2312 csiso58gb231280 gb_2312 gb_2312-80 iso-ir-58 x-gbk",
    ),
    (E::Gb18030, "gb18030"),
    (E::Big5, "big5 big5-hkscs cn-big5 csbig5 x-x-big5"),
    (
        E::EucKr,
        "euc-kr cseuckr csksc56011987 iso-ir-149 korean ks_c_5601-1987 ks_c_5601-1989 ksc5601 \
         ksc_5601 windows-949",
    ),
    (E::Utf16Be, "utf-16be unicodefffe"),
    (
        E::Utf16Le,
        "utf-16 utf-16le csunicode iso-10646-ucs-2 ucs-2 unicode unicodefeff",
    ),
    (E::Single(0), "ibm866 866 cp866 csibm866"),
    (
        E::Single(1),
        "iso-8859-2 csisolatin2 iso-ir-101 iso8859-2 iso88592 iso_8859-2 iso_8859-2:1987 l2 latin2",
    ),
    (
        E::Single(2),
        "iso-8859-3 csisolatin3 iso-ir-109 iso8859-3 iso88593 iso_8859-3 iso_8859-3:1988 l3 latin3",
    ),
    (
        E::Single(3),
        "iso-8859-4 csisolatin4 iso-ir-110 iso8859-4 iso88594 iso_8859-4 iso_8859-4:1988 l4 latin4",
    ),
    (
        E::Single(4),
        "iso-8859-5 csisolatincyrillic cyrillic iso-ir-144 iso8859-5 iso88595 iso_8859-5 \
         iso_8859-5:1988",
    ),
    (
        E::Single(5),
        "iso-8859-6 arabic asmo-708 csiso88596e csiso88596i csisolatinarabic ecma-114 \
         iso-8859-6-e iso-8859-6-i iso-ir-127 iso8859-6 iso88596 iso_8859-6 iso_8859-6:1987",
    ),
    (
        E::Single(6),
        "iso-8859-7 csisolatingreek ecma-118 elot_928 greek greek8 iso-ir-126 iso8859-7 iso88597 \
         iso_8859-7 iso_8859-7:1987 sun_eu_greek",
    ),
    (
        E::Single(7),
        "iso-8859-8 csiso88598e csisolatinhebrew hebrew iso-8859-8-e iso-ir-138 iso8859-8 \
         iso88598 iso_8859-8 iso_8859-8:1988 visual",
    ),
    (E::Single(27), "iso-8859-8-i csiso88598i logical"),
    (
        E::Single(8),
        "iso-8859-10 csisolatin6 iso-ir-157 iso8859-10 iso885910 l6 latin6",
    ),
    (E::Single(9), "iso-8859-13 iso8859-13 iso885913"),
    (E::Single(10), "iso-8859-14 iso8859-14 iso885914"),
    (
        E::Single(11),
        "iso-8859-15 csisolatin9 iso8859-15 iso885915 iso_8859-15 l9",
    ),
    (E::Single(12), "iso-8859-16"),
    (E::Single(13), "koi8-r cskoi8r koi koi8 koi8_r"),
    (E::Single(14), "koi8-u koi8-ru"),
    (E::Single(15), "macintosh csmacintosh mac x-mac-roman"),
    (
        E::Single(16),
        "windows-874 dos-874 iso-8859-11 iso8859-11 iso885911 tis-620",
    ),
    (E::Single(17), "windows-1250 cp1250 x-cp1250"),
    (E::Single(20), "windows-1253 cp1253 x-cp1253"),
    (
        E::Single(21),
        "windows-1254 cp1254 csisolatin5 iso-8859-9 iso-ir-148 iso8859-9 iso88599 iso_8859-9 \
         iso_8859-9:1989 l5 latin5 x-cp1254",
    ),
    (E::Single(22), "windows-1255 cp1255 x-cp1255"),
    (E::Single(23), "windows-1256 cp1256 x-cp1256"),
    (E::Single(24), "windows-1257 cp1257 x-cp1257"),
    (E::Single(25), "windows-1258 cp1258 x-cp1258"),
    (E::Single(26), "x-mac-cyrillic x-mac-ukrainian"),
    (E::UserDefined, "x-user-defined"),
    (
        E::Replacement,
        "replacement csiso2022kr hz-gb-2312 iso-2022-cn iso-2022-cn-ext iso-2022-kr",
    ),
];

#[derive(Clone, Copy)]
struct Table {
    // in units of two bytes
    start: usize,
    length: usize,
}

const fn after(before: Table, length: usize) -> Table {
    Table {
        start: before.start + before.length,
        length,
    }
}

const HALVES: Table = Table {
    start: 0,
    length: 27 * 128,
};
const JIS0208: Table = after(HALVES, 11_104);
const JIS0212: Table = after(JIS0208, 7211);
const GB18030: Table = after(JIS0212, 23_940);
const EUC_KR: Table = after(GB18030, 23_750);
const BIG5_FIRST: usize = 942;
const BIG5: Table = after(EUC_KR, 19_782 - BIG5_FIRST);
const RANGES: Table = after(BIG5, 206 * 2);
const KATAKANA: Table = after(RANGES, 63);
const BIG5_PLANE: usize = (KATAKANA.start + KATAKANA.length) * 2;
const _: () = assert!(BIG5_PLANE + BIG5.length.div_ceil(8) == TABLES.len());

impl Table {
    fn unit(self, index: usize) -> u32 {
        let at = (self.start + index) * 2;
        u32::from(u16::from_le_bytes([TABLES[at], TABLES[at + 1]]))
    }

    fn get(self, pointer: usize) -> Option<char> {
        let point = (pointer < self.length).then(|| self.unit(pointer))?;
        char::from_u32(point).filter(|_| point != 0)
    }
}

fn big5_char(pointer: usize) -> Option<char> {
    let index = pointer.checked_sub(BIG5_FIRST)?;
    let point = (index < BIG5.length).then(|| BIG5.unit(index))?;
    let plane = u32::from(TABLES[BIG5_PLANE + index / 8] >> (index % 8) & 1) << 17;
    char::from_u32(plane | point).filter(|_| point != 0)
}

// the last of the ranges that starts at or before a pointer (side 0) or a code point (side 1)
fn range_before(side: usize, value: u32) -> (u32, u32) {
    let (mut low, mut high) = (0, RANGES.length / 2);
    while low + 1 < high {
        let middle = (low + high) / 2;
        match RANGES.unit(middle * 2 + side) <= value {
            true => low = middle,
            false => high = middle,
        }
    }
    (RANGES.unit(low * 2), RANGES.unit(low * 2 + 1))
}

fn gb18030_range_char(pointer: u32) -> Option<char> {
    match pointer {
        7457 => Some('\u{e7c7}'),
        0..=39_419 => {
            let (start, point) = range_before(0, pointer);
            char::from_u32(point + pointer - start)
        }
        189_000..=1_237_575 => char::from_u32(0x10000 + pointer - 189_000),
        _ => None,
    }
}

// what the start of some bytes in a multi-byte encoding reads as, and how many of them it takes
enum Read {
    Char(char, usize),
    Pair([char; 2], usize),
    // a change of character set, which writes nothing
    Shift(usize),
    Bad(usize),
    // the bytes end inside a character
    More,
}

// a character that is not there takes the byte after its lead with it, unless that is ascii
fn read_pair(found: Option<char>, trail: u8) -> Read {
    match found {
        Some(found) => Read::Char(found, 2),
        None => Read::Bad(if trail.is_ascii() { 1 } else { 2 }),
    }
}

fn read_gb18030(bytes: &[u8]) -> Read {
    let lead = match bytes[0] {
        0x80 => return Read::Char('\u{20ac}', 1),
        0xff => return Read::Bad(1),
        lead => u32::from(lead) - 0x81,
    };
    let Some(&second) = bytes.get(1) else {
        return Read::More;
    };
    if second.is_ascii_digit() {
        let Some(&third) = bytes.get(2) else {
            return Read::More;
        };
        if !matches!(third, 0x81..=0xfe) {
            return Read::Bad(1);
        }
        let Some(&fourth) = bytes.get(3) else {
            return Read::More;
        };
        if !fourth.is_ascii_digit() {
            return Read::Bad(1);
        }
        let pointer = ((lead * 10 + u32::from(second - b'0')) * 126 + u32::from(third) - 0x81) * 10
            + u32::from(fourth - b'0');
        return gb18030_range_char(pointer).map_or(Read::Bad(4), |found| Read::Char(found, 4));
    }
    let found = match second {
        0x40..=0x7e => Some(second - 0x40),
        0x80..=0xfe => Some(second - 0x41),
        _ => None,
    }
    .and_then(|trail| GB18030.get(lead as usize * 190 + usize::from(trail)));
    read_pair(found, second)
}

fn read_big5(bytes: &[u8]) -> Read {
    let lead = match bytes[0] {
        0x80 | 0xff => return Read::Bad(1),
        lead => usize::from(lead) - 0x81,
    };
    let Some(&second) = bytes.get(1) else {
        return Read::More;
    };
    let pointer = match second {
        0x40..=0x7e => Some(lead * 157 + usize::from(second) - 0x40),
        0xa1..=0xfe => Some(lead * 157 + usize::from(second) - 0x62),
        _ => None,
    };
    let pair = match pointer {
        Some(1133) => Some(['\u{ca}', '\u{304}']),
        Some(1135) => Some(['\u{ca}', '\u{30c}']),
        Some(1164) => Some(['\u{ea}', '\u{304}']),
        Some(1166) => Some(['\u{ea}', '\u{30c}']),
        _ => None,
    };
    match pair {
        Some(pair) => Read::Pair(pair, 2),
        None => read_pair(pointer.and_then(big5_char), second),
    }
}

fn read_euc_jp(bytes: &[u8]) -> Read {
    let lead = bytes[0];
    if !matches!(lead, 0x8e | 0x8f | 0xa1..=0xfe) {
        return Read::Bad(1);
    }
    let Some(&second) = bytes.get(1) else {
        return Read::More;
    };
    let index = |lead: u8, trail: u8| usize::from(lead - 0xa1) * 94 + usize::from(trail - 0xa1);
    match (lead, second) {
        (0x8e, 0xa1..=0xdf) => read_pair(char::from_u32(0xff61 - 0xa1 + u32::from(second)), second),
        (0x8f, 0xa1..=0xfe) => match bytes.get(2) {
            None => Read::More,
            Some(&third @ 0xa1..=0xfe) => JIS0212
                .get(index(second, third))
                .map_or(Read::Bad(3), |found| Read::Char(found, 3)),
            Some(third) => Read::Bad(if third.is_ascii() { 2 } else { 3 }),
        },
        (0xa1..=0xfe, 0xa1..=0xfe) => read_pair(JIS0208.get(index(lead, second)), second),
        _ => read_pair(None, second),
    }
}

fn read_shift_jis(bytes: &[u8]) -> Read {
    let lead = match bytes[0] {
        0x80 => return Read::Char('\u{80}', 1),
        kana @ 0xa1..=0xdf => {
            let point = 0xff61 - 0xa1 + u32::from(kana);
            return char::from_u32(point).map_or(Read::Bad(1), |found| Read::Char(found, 1));
        }
        lead @ 0x81..=0x9f => usize::from(lead) - 0x81,
        lead @ 0xe0..=0xfc => usize::from(lead) - 0xc1,
        _ => return Read::Bad(1),
    };
    let Some(&second) = bytes.get(1) else {
        return Read::More;
    };
    let pointer = match second {
        0x40..=0x7e => Some(lead * 188 + usize::from(second) - 0x40),
        0x80..=0xfc => Some(lead * 188 + usize::from(second) - 0x41),
        _ => None,
    };
    let found = pointer.and_then(|pointer| match pointer {
        8836..=10_715 => char::from_u32(0xe000 - 8836 + pointer as u32),
        _ => JIS0208.get(pointer),
    });
    read_pair(found, second)
}

fn read_euc_kr(bytes: &[u8]) -> Read {
    let lead = match bytes[0] {
        0x80 | 0xff => return Read::Bad(1),
        lead => usize::from(lead) - 0x81,
    };
    let Some(&second) = bytes.get(1) else {
        return Read::More;
    };
    let found = matches!(second, 0x41..=0xfe)
        .then(|| EUC_KR.get(lead * 190 + usize::from(second) - 0x41))
        .flatten();
    read_pair(found, second)
}

fn read_utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Read {
    let Some(&[first, second]) = bytes.first_chunk() else {
        return Read::More;
    };
    let first = unit([first, second]);
    if !matches!(first, 0xd800..=0xdbff) {
        return char::from_u32(u32::from(first)).map_or(Read::Bad(2), |found| Read::Char(found, 2));
    }
    let Some(&[_, _, third, fourth]) = bytes.first_chunk() else {
        return Read::More;
    };
    match char::decode_utf16([first, unit([third, fourth])]).next() {
        Some(Ok(found)) => Read::Char(found, 4),
        _ => Read::Bad(2),
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum JisSet {
    #[default]
    Ascii,
    Roman,
    Katakana,
    Jis0208,
}

impl JisSet {
    fn choose(&mut self, wanted: Self, bytes: &mut Vec<u8>) {
        if *self != wanted {
            *self = wanted;
            bytes.extend(match wanted {
                Self::Roman => b"\x1b(J",
                Self::Jis0208 => b"\x1b$B",
                _ => b"\x1b(B",
            });
        }
    }
}

// reads bytes that may come in pieces, writing U+FFFD for what is no character
pub(crate) struct Decoder {
    encoding: Encoding,
    // the bytes of a character whose rest has not come
    pending: Vec<u8>,
    set: JisSet,
    // whether the last thing read chose a character set, as two such in a row are an error
    shifted: bool,
}

// bytes that are no character, met by a reader that takes none
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Malformed;

impl Decoder {
    pub(crate) fn new(encoding: Encoding) -> Self {
        Self {
            encoding,
            pending: Vec::new(),
            set: JisSet::default(),
            shifted: false,
        }
    }

    pub(crate) fn decode(
        &mut self,
        bytes: &[u8],
        last: bool,
        fatal: bool,
    ) -> Result<String, Malformed> {
        let joined;
        let bytes = match std::mem::take(&mut self.pending) {
            pending if pending.is_empty() => bytes,
            mut pending => {
                pending.extend_from_slice(bytes);
                joined = pending;
                &joined
            }
        };
        let mut text = String::with_capacity(bytes.len());
        let wrong = |text: &mut String| {
            text.push('\u{fffd}');
            if fatal { Err(Malformed) } else { Ok(()) }
        };
        match self.encoding {
            E::Utf8 => {
                for chunk in bytes.utf8_chunks() {
                    text.push_str(chunk.valid());
                    let invalid = chunk.invalid();
                    if invalid.is_empty() {
                        continue;
                    }
                    let ends = std::ptr::eq(invalid.as_ptr_range().end, bytes.as_ptr_range().end);
                    if ends
                        && !last
                        && std::str::from_utf8(invalid).is_err_and(|e| e.error_len().is_none())
                    {
                        self.pending = invalid.to_vec();
                    } else {
                        wrong(&mut text)?;
                    }
                }
                return Ok(text);
            }
            E::Single(index) => {
                let half = SINGLE[usize::from(index)].1 * 128;
                for &byte in bytes {
                    match byte {
                        0..=0x7f => text.push(char::from(byte)),
                        _ => match HALVES.get(half + usize::from(byte - 0x80)) {
                            Some(found) => text.push(found),
                            None => wrong(&mut text)?,
                        },
                    }
                }
                return Ok(text);
            }
            E::UserDefined => {
                text.extend(bytes.iter().map(|&byte| match byte {
                    0..=0x7f => char::from(byte),
                    _ => char::from_u32(0xf700 + u32::from(byte)).unwrap_or('\u{fffd}'),
                }));
                return Ok(text);
            }
            E::Replacement => {
                if !bytes.is_empty() && !self.shifted {
                    self.shifted = true;
                    wrong(&mut text)?;
                }
                return Ok(text);
            }
            _ => {}
        }
        let ascii_stays = !matches!(self.encoding, E::Utf16Le | E::Utf16Be | E::Iso2022Jp);
        let mut at = 0;
        while at < bytes.len() {
            let rest = &bytes[at..];
            if ascii_stays {
                let run = rest.iter().take_while(|byte| byte.is_ascii()).count();
                if run > 0 {
                    text.extend(rest[..run].iter().map(|&byte| char::from(byte)));
                    at += run;
                    continue;
                }
            }
            let read = match self.encoding {
                E::Gbk | E::Gb18030 => read_gb18030(rest),
                E::Big5 => read_big5(rest),
                E::EucJp => read_euc_jp(rest),
                E::ShiftJis => read_shift_jis(rest),
                E::EucKr => read_euc_kr(rest),
                E::Utf16Le => read_utf16(rest, u16::from_le_bytes),
                E::Utf16Be => read_utf16(rest, u16::from_be_bytes),
                _ => self.read_iso_2022_jp(rest),
            };
            at += match read {
                Read::Char(found, length) => {
                    text.push(found);
                    length
                }
                Read::Pair(found, length) => {
                    text.extend(found);
                    length
                }
                Read::Shift(length) => length,
                Read::Bad(length) => {
                    wrong(&mut text)?;
                    length
                }
                Read::More if !last => {
                    self.pending = rest.to_vec();
                    break;
                }
                Read::More => {
                    wrong(&mut text)?;
                    // an escape that goes no further is text after its first byte
                    match rest[0] == 0x1b && self.encoding == E::Iso2022Jp {
                        true => 1,
                        false => rest.len(),
                    }
                }
            };
        }
        Ok(text)
    }

    fn read_iso_2022_jp(&mut self, bytes: &[u8]) -> Read {
        let first = bytes[0];
        if first == 0x1b {
            let set = match bytes.get(1..3) {
                Some(b"(B") => JisSet::Ascii,
                Some(b"(J") => JisSet::Roman,
                Some(b"(I") => JisSet::Katakana,
                Some(b"$@" | b"$B") => JisSet::Jis0208,
                None if matches!(bytes.get(1), None | Some(b'(' | b'$')) => return Read::More,
                _ => {
                    self.shifted = false;
                    return Read::Bad(1);
                }
            };
            self.set = set;
            return match std::mem::replace(&mut self.shifted, true) {
                true => Read::Bad(3),
                false => Read::Shift(3),
            };
        }
        let found = match (self.set, first) {
            (JisSet::Roman, 0x5c) => Some('\u{a5}'),
            (JisSet::Roman, 0x7e) => Some('\u{203e}'),
            (JisSet::Ascii | JisSet::Roman, 0..=0x7f) => {
                (!matches!(first, 0x0e | 0x0f)).then_some(char::from(first))
            }
            (JisSet::Katakana, 0x21..=0x5f) => char::from_u32(0xff61 - 0x21 + u32::from(first)),
            (JisSet::Jis0208, 0x21..=0x7e) => {
                let Some(&second) = bytes.get(1) else {
                    return Read::More;
                };
                self.shifted = false;
                return match second {
                    0x1b => Read::Bad(1),
                    0x21..=0x7e => JIS0208
                        .get(usize::from(first - 0x21) * 94 + usize::from(second - 0x21))
                        .map_or(Read::Bad(2), |found| Read::Char(found, 2)),
                    _ => Read::Bad(2),
                };
            }
            _ => None,
        };
        self.shifted = false;
        found.map_or(Read::Bad(1), |found| Read::Char(found, 1))
    }
}

// pointers by the character they stand for
struct Pointers(Vec<(char, u16)>);

impl Pointers {
    fn new(pointers: impl Iterator<Item = usize>, char_at: impl Fn(usize) -> Option<char>) -> Self {
        let mut all: Vec<_> = pointers
            .filter_map(|pointer| Some((char_at(pointer)?, pointer as u16)))
            .collect();
        all.sort_unstable();
        all.dedup_by_key(|(found, _)| *found);
        Self(all)
    }

    fn get(&self, wanted: char) -> Option<usize> {
        let found = self.0.binary_search_by_key(&wanted, |(found, _)| *found);
        found.ok().map(|index| usize::from(self.0[index].1))
    }
}

static JIS0208_POINTERS: LazyLock<Pointers> =
    LazyLock::new(|| Pointers::new(0..JIS0208.length, |pointer| JIS0208.get(pointer)));
static SHIFT_JIS_POINTERS: LazyLock<Pointers> = LazyLock::new(|| {
    let own = (0..JIS0208.length).filter(|pointer| !(8272..=8835).contains(pointer));
    Pointers::new(own, |pointer| JIS0208.get(pointer))
});
static GB18030_POINTERS: LazyLock<Pointers> =
    LazyLock::new(|| Pointers::new(0..GB18030.length, |pointer| GB18030.get(pointer)));
static EUC_KR_POINTERS: LazyLock<Pointers> =
    LazyLock::new(|| Pointers::new(0..EUC_KR.length, |pointer| EUC_KR.get(pointer)));
static BIG5_POINTERS: LazyLock<Pointers> = LazyLock::new(|| {
    // what comes before is the Hong Kong supplement, which is read and never written
    let own = (0xa1 - 0x81) * 157..BIG5_FIRST + BIG5.length;
    let mut pointers = Pointers::new(own.clone(), big5_char);
    for later in ['═', '╞', '╡', '╪', '十', '卅'] {
        let last = own.clone().rev().find(|&at| big5_char(at) == Some(later));
        let entry = pointers.0.binary_search_by_key(&later, |(found, _)| *found);
        if let (Some(last), Ok(entry)) = (last, entry) {
            pointers.0[entry].1 = last as u16;
        }
    }
    pointers
});

// characters GB18030-2022 moved out of the private use area, still written as they were
fn gb18030_private(wanted: char) -> Option<[u8; 2]> {
    Some(match wanted {
        '\u{e78d}'..='\u{e793}' => [0xa6, 0xd9 + (wanted as u32 - 0xe78d) as u8],
        '\u{e794}' => [0xa6, 0xec],
        '\u{e795}' => [0xa6, 0xed],
        '\u{e796}' => [0xa6, 0xf3],
        '\u{e81e}' => [0xfe, 0x59],
        '\u{e826}' => [0xfe, 0x61],
        '\u{e82b}' => [0xfe, 0x66],
        '\u{e82c}' => [0xfe, 0x67],
        '\u{e832}' => [0xfe, 0x6d],
        '\u{e843}' => [0xfe, 0x7e],
        '\u{e854}' => [0xfe, 0x90],
        '\u{e864}' => [0xfe, 0xa0],
        _ => return None,
    })
}

fn encode_gb18030(wanted: char, gbk: bool, bytes: &mut Vec<u8>) -> bool {
    match wanted {
        '\u{e5e5}' => return false,
        '\u{20ac}' if gbk => {
            bytes.push(0x80);
            return true;
        }
        _ => {}
    }
    if let Some(pair) = gb18030_private(wanted) {
        bytes.extend(pair);
        return true;
    }
    if let Some(pointer) = GB18030_POINTERS.get(wanted) {
        let trail = pointer % 190;
        let offset = if trail < 0x3f { 0x40 } else { 0x41 };
        bytes.extend([(pointer / 190 + 0x81) as u8, (trail + offset) as u8]);
        return true;
    }
    if gbk {
        return false;
    }
    let point = u32::from(wanted);
    let pointer = match wanted {
        '\u{e7c7}' => 7457,
        '\u{10000}'.. => 189_000 + point - 0x10000,
        _ => {
            let (start, first) = range_before(1, point);
            start + point - first
        }
    };
    bytes.extend([
        (pointer / 12_600 + 0x81) as u8,
        (pointer / 1260 % 10 + 0x30) as u8,
        (pointer / 10 % 126 + 0x81) as u8,
        (pointer % 10 + 0x30) as u8,
    ]);
    true
}

impl Encoding {
    pub(crate) const WINDOWS_1252: Self = E::Single(19);

    pub(crate) fn for_label(label: &str) -> Option<Self> {
        let label = label.trim_matches(|c: char| c.is_ascii_whitespace());
        LABELS
            .iter()
            .find(|(_, labels)| {
                labels
                    .split_ascii_whitespace()
                    .any(|known| known.eq_ignore_ascii_case(label))
            })
            .map(|(encoding, _)| *encoding)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            E::Utf8 => "UTF-8",
            E::Utf16Le => "UTF-16LE",
            E::Utf16Be => "UTF-16BE",
            E::Single(index) => SINGLE[usize::from(index)].0,
            E::Gbk => "GBK",
            E::Gb18030 => "gb18030",
            E::Big5 => "Big5",
            E::EucJp => "EUC-JP",
            E::Iso2022Jp => "ISO-2022-JP",
            E::ShiftJis => "Shift_JIS",
            E::EucKr => "EUC-KR",
            E::UserDefined => "x-user-defined",
            E::Replacement => "replacement",
        }
    }

    // the encoding what a page writes back is in, as no server reads the others
    pub(crate) fn for_output(self) -> Self {
        match self {
            E::Utf16Le | E::Utf16Be | E::Replacement => E::Utf8,
            encoding => encoding,
        }
    }

    // the encoding a byte order mark names, and its length
    pub(crate) fn marked(bytes: &[u8]) -> Option<(Self, usize)> {
        match bytes {
            [0xef, 0xbb, 0xbf, ..] => Some((E::Utf8, 3)),
            [0xfe, 0xff, ..] => Some((E::Utf16Be, 2)),
            [0xff, 0xfe, ..] => Some((E::Utf16Le, 2)),
            _ => None,
        }
    }

    // the charset a content type gives
    pub(crate) fn of_type(content_type: &str) -> Option<Self> {
        let (_, parameters) = content_type.split_once(';')?;
        parameters.split(';').find_map(|parameter| {
            let (name, value) = parameter.split_once('=')?;
            let label = value.trim().trim_matches('"');
            name.trim()
                .eq_ignore_ascii_case("charset")
                .then(|| Self::for_label(label))
        })?
    }

    // what a browser set to a language takes a page to be in that does not say
    pub(crate) fn of_locale(language: &str) -> Self {
        let mut parts = language.split(['-', '_']);
        let primary = parts.next().unwrap_or_default().to_ascii_lowercase();
        let traditional = parts.any(|part| {
            ["hant", "tw", "hk", "mo"]
                .iter()
                .any(|known| part.eq_ignore_ascii_case(known))
        });
        let label = match primary.as_str() {
            "ar" | "fa" => "windows-1256",
            "ba" | "be" | "bg" | "kk" | "ky" | "mk" | "ru" | "sah" | "sr" | "tg" | "tt" | "uk" => {
                "windows-1251"
            }
            "cs" | "hu" | "pl" | "sk" | "sl" => "windows-1250",
            "el" => "windows-1253",
            "et" | "lt" | "lv" => "windows-1257",
            "he" => "windows-1255",
            "ja" => "shift_jis",
            "ko" => "euc-kr",
            "ku" | "tr" => "windows-1254",
            "th" => "windows-874",
            "vi" => "windows-1258",
            "zh" if traditional => "big5",
            "zh" => "gb18030",
            _ => "windows-1252",
        };
        Self::for_label(label).unwrap_or(Self::WINDOWS_1252)
    }

    // the text of bytes in this encoding, unless they start with the mark of another
    pub(crate) fn decode(self, bytes: &[u8]) -> (String, Self) {
        let (encoding, mark) = Self::marked(bytes).unwrap_or((self, 0));
        let text = Decoder::new(encoding).decode(&bytes[mark..], true, false);
        (text.unwrap_or_default(), encoding)
    }

    // text sent back to a server, where what the encoding has no bytes for goes as a reference
    // with the given characters around its number
    pub(crate) fn encode(self, text: &str, (open, close): (&str, &str)) -> Vec<u8> {
        if self.for_output() == E::Utf8 {
            return text.as_bytes().to_vec();
        }
        let mut bytes = Vec::with_capacity(text.len());
        let mut set = JisSet::Ascii;
        for wanted in text.chars() {
            let written = match self {
                E::Iso2022Jp => encode_iso_2022_jp(wanted, &mut set, &mut bytes),
                _ => self.encode_char(wanted, &mut bytes),
            };
            if !written {
                // the control characters that change sets must not come back out of a reference
                let shown = match self == E::Iso2022Jp && wanted.is_ascii() {
                    true => 0xfffd,
                    false => u32::from(wanted),
                };
                bytes.extend(format!("{open}{shown}{close}").into_bytes());
            }
        }
        set.choose(JisSet::Ascii, &mut bytes);
        bytes
    }

    fn encode_char(self, wanted: char, bytes: &mut Vec<u8>) -> bool {
        if wanted.is_ascii() {
            bytes.push(wanted as u8);
            return true;
        }
        let point = u32::from(wanted);
        let single = match self {
            E::Single(index) => {
                let half = SINGLE[usize::from(index)].1 * 128;
                match (0..128).find(|&at| HALVES.unit(half + at) == point) {
                    Some(at) => Some(at as u8 + 0x80),
                    None => return false,
                }
            }
            E::UserDefined => match point {
                0xf780..=0xf7ff => Some((point - 0xf700) as u8),
                _ => return false,
            },
            E::Gbk | E::Gb18030 => return encode_gb18030(wanted, self == E::Gbk, bytes),
            E::ShiftJis if wanted == '\u{80}' => Some(0x80),
            E::ShiftJis if (0xff61..=0xff9f).contains(&point) => {
                Some((point - 0xff61 + 0xa1) as u8)
            }
            E::ShiftJis | E::EucJp if wanted == '\u{a5}' => Some(0x5c),
            E::ShiftJis | E::EucJp if wanted == '\u{203e}' => Some(0x7e),
            _ => None,
        };
        if let Some(byte) = single {
            bytes.push(byte);
            return true;
        }
        let wanted = match (self, wanted) {
            (E::ShiftJis | E::EucJp, '\u{2212}') => '\u{ff0d}',
            _ => wanted,
        };
        let pair = match self {
            E::EucJp if (0xff61..=0xff9f).contains(&point) => {
                Some((0x8e, point as usize - 0xff61 + 0xa1))
            }
            E::EucJp => JIS0208_POINTERS
                .get(wanted)
                .map(|pointer| (pointer / 94 + 0xa1, pointer % 94 + 0xa1)),
            E::ShiftJis => SHIFT_JIS_POINTERS.get(wanted).map(|pointer| {
                let (lead, trail) = (pointer / 188, pointer % 188);
                (
                    lead + if lead < 0x1f { 0x81 } else { 0xc1 },
                    trail + if trail < 0x3f { 0x40 } else { 0x41 },
                )
            }),
            E::EucKr => EUC_KR_POINTERS
                .get(wanted)
                .map(|pointer| (pointer / 190 + 0x81, pointer % 190 + 0x41)),
            E::Big5 => BIG5_POINTERS.get(wanted).map(|pointer| {
                let trail = pointer % 157;
                (
                    pointer / 157 + 0x81,
                    trail + if trail < 0x3f { 0x40 } else { 0x62 },
                )
            }),
            _ => None,
        };
        if let Some((lead, trail)) = pair {
            bytes.extend([lead as u8, trail as u8]);
        }
        pair.is_some()
    }
}

fn encode_iso_2022_jp(wanted: char, set: &mut JisSet, bytes: &mut Vec<u8>) -> bool {
    if matches!(wanted, '\u{e}' | '\u{f}' | '\u{1b}') {
        set.choose(JisSet::Ascii, bytes);
        return false;
    }
    if wanted.is_ascii() {
        // the two sets differ in what these two bytes stand for alone
        if *set != JisSet::Roman || matches!(wanted, '\\' | '~') {
            set.choose(JisSet::Ascii, bytes);
        }
        bytes.push(wanted as u8);
        return true;
    }
    if let Some(byte) = match wanted {
        '\u{a5}' => Some(0x5c),
        '\u{203e}' => Some(0x7e),
        _ => None,
    } {
        set.choose(JisSet::Roman, bytes);
        bytes.push(byte);
        return true;
    }
    let wanted = match wanted {
        '\u{2212}' => '\u{ff0d}',
        '\u{ff61}'..='\u{ff9f}' => KATAKANA.get(wanted as usize - 0xff61).unwrap_or(wanted),
        _ => wanted,
    };
    let Some(pointer) = JIS0208_POINTERS.get(wanted) else {
        if *set == JisSet::Jis0208 {
            set.choose(JisSet::Ascii, bytes);
        }
        return false;
    };
    set.choose(JisSet::Jis0208, bytes);
    bytes.extend([(pointer / 94 + 0x21) as u8, (pointer % 94 + 0x21) as u8]);
    true
}

// text that is utf-8 whatever anything says of it, as modules, workers and json are
pub(crate) fn utf8_text(bytes: Vec<u8>) -> String {
    match bytes.strip_prefix(b"\xef\xbb\xbf") {
        Some(rest) => String::from_utf8_lossy(rest).into_owned(),
        None => String::from_utf8(bytes)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()),
    }
}

// a reference with the characters of its query as a page in this encoding sends them
pub(crate) fn encode_query(reference: &str, encoding: Encoding) -> Cow<'_, str> {
    let unchanged = Cow::Borrowed(reference);
    if encoding == E::Utf8 || reference.is_ascii() {
        return unchanged;
    }
    let scheme = reference
        .trim_start()
        .split_once(':')
        .map(|(scheme, _)| scheme)
        .filter(|scheme| {
            scheme
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
        });
    if scheme.is_some_and(|scheme| {
        !["http", "https", "file"]
            .iter()
            .any(|known| scheme.eq_ignore_ascii_case(known))
    }) {
        return unchanged;
    }
    let (address, fragment) = match reference.find('#') {
        Some(at) => reference.split_at(at),
        None => (reference, ""),
    };
    let Some((path, query)) = address.split_once('?') else {
        return unchanged;
    };
    if query.is_ascii() {
        return unchanged;
    }
    let mut encoded = format!("{path}?");
    for byte in encoding.encode(query, ("%26%23", "%3B")) {
        match byte {
            0x21 | 0x24..=0x26 | 0x28..=0x3b | 0x3d | 0x3f..=0x7e => encoded.push(char::from(byte)),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded.push_str(fragment);
    Cow::Owned(encoded)
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

fn skip_spaces(bytes: &[u8], at: &mut usize) {
    while bytes.get(*at).is_some_and(|&byte| is_space(byte)) {
        *at += 1;
    }
}

// the next attribute of a tag and what it is set to, or none at the end of the tag
fn attribute(bytes: &[u8], at: &mut usize) -> Option<(String, String)> {
    while bytes
        .get(*at)
        .is_some_and(|&byte| is_space(byte) || byte == b'/')
    {
        *at += 1;
    }
    let start = *at;
    let lower = |bytes: &[u8]| String::from_utf8_lossy(bytes).to_ascii_lowercase();
    let name = loop {
        match *bytes.get(*at)? {
            b'>' if *at == start => return None,
            b'=' if *at > start => break lower(&bytes[start..*at]),
            b'/' | b'>' => return Some((lower(&bytes[start..*at]), String::new())),
            byte if is_space(byte) => {
                let name = lower(&bytes[start..*at]);
                skip_spaces(bytes, at);
                if bytes.get(*at) != Some(&b'=') {
                    return Some((name, String::new()));
                }
                break name;
            }
            _ => *at += 1,
        }
    };
    *at += 1;
    skip_spaces(bytes, at);
    let first = *bytes.get(*at)?;
    let quoted = matches!(first, b'"' | b'\'');
    if quoted {
        *at += 1;
    }
    let start = *at;
    let length = bytes[start..].iter().position(|&byte| match quoted {
        true => byte == first,
        false => is_space(byte) || byte == b'>',
    })?;
    *at = start + length + usize::from(quoted);
    Some((name, lower(&bytes[start..start + length])))
}

// the charset inside the content of a meta element that stands in for a header
pub(crate) fn content_charset(content: &str) -> Option<Encoding> {
    let content = content.to_ascii_lowercase();
    let mut rest = content.as_str();
    loop {
        rest = rest[rest.find("charset")? + "charset".len()..].trim_ascii_start();
        if let Some(value) = rest.strip_prefix('=') {
            let value = value.trim_ascii_start();
            let label = match value.chars().next()? {
                quote @ ('"' | '\'') => value[1..].split_once(quote)?.0,
                _ => value
                    .split(|c: char| c == ';' || c.is_ascii_whitespace())
                    .next()?,
            };
            return Encoding::for_label(label);
        }
    }
}

// the encoding the start of a page says it is in: the first 1024 bytes are looked at, and past
// them whatever still belongs to its head
fn declared_in_markup(bytes: &[u8]) -> Option<Encoding> {
    const LOOKED_AT: usize = 1024;
    match bytes {
        [b'<', 0, b'?', 0, b'x', 0, ..] => return Some(E::Utf16Le),
        [0, b'<', 0, b'?', 0, b'x', ..] => return Some(E::Utf16Be),
        _ => {}
    }
    let mut at = 0;
    while let Some(found) = bytes[at..].iter().position(|&byte| byte == b'<') {
        at += found;
        let tag = &bytes[at + 1..];
        let closing = tag.first() == Some(&b'/');
        if tag.starts_with(b"!--") {
            at += 2;
            at += find(&bytes[at..], b"-->")? + 2;
            continue;
        }
        if tag
            .get(usize::from(closing))
            .is_some_and(u8::is_ascii_alphabetic)
        {
            let tag = &tag[usize::from(closing)..];
            let length = tag
                .iter()
                .position(|&byte| is_space(byte) || matches!(byte, b'/' | b'>'))?;
            let name = tag[..length].to_ascii_lowercase();
            let of_head = match name.as_slice() {
                b"head" => !closing,
                b"html" | b"meta" | b"title" | b"base" | b"link" | b"script" | b"noscript"
                | b"style" | b"object" => true,
                _ => false,
            };
            if at >= LOOKED_AT && !of_head {
                return None;
            }
            at += 1 + usize::from(closing) + length;
            let mut pragma = false;
            let mut charset = None;
            while let Some((attribute, value)) = attribute(bytes, &mut at) {
                match attribute.as_str() {
                    _ if closing || name != b"meta" => {}
                    "http-equiv" => pragma |= value == "content-type",
                    "content" if charset.is_none() => {
                        charset = content_charset(&value).map(|found| (Some(found), true));
                    }
                    "charset" => charset = Some((Encoding::for_label(&value), false)),
                    _ => {}
                }
            }
            if let Some((Some(found), needs_pragma)) = charset
                && (pragma || !needs_pragma)
            {
                return Some(match found {
                    E::Utf16Le | E::Utf16Be => E::Utf8,
                    E::UserDefined => Encoding::WINDOWS_1252,
                    found => found,
                });
            }
            // past what is always looked at, a tag inside a script or a style is none
            if at >= LOOKED_AT && !closing && matches!(name.as_slice(), b"script" | b"style") {
                at += bytes[at..].windows(name.len() + 2).position(|end| {
                    end.starts_with(b"</") && end[2..].eq_ignore_ascii_case(&name)
                })?;
            }
            continue;
        }
        if matches!(tag.first(), Some(b'!' | b'/' | b'?')) {
            at += bytes[at..].iter().position(|&byte| byte == b'>')?;
        }
        at += 1;
    }
    None
}

fn find(bytes: &[u8], wanted: &[u8]) -> Option<usize> {
    bytes
        .windows(wanted.len())
        .position(|window| window == wanted)
}

// the encoding an xml declaration names
fn declared_in_xml(bytes: &[u8]) -> Option<Encoding> {
    let declaration = bytes.strip_prefix(b"<?xml")?;
    let declaration = &declaration[..declaration.iter().position(|&byte| byte == b'>')?];
    let mut rest = &declaration[find(declaration, b"encoding")? + "encoding".len()..];
    rest = rest.trim_ascii_start().strip_prefix(b"=")?;
    rest = rest.trim_ascii_start();
    let (quote, value) = rest.split_first()?;
    if !matches!(quote, b'"' | b'\'') {
        return None;
    }
    let label = &value[..value.iter().position(|byte| byte == quote)?];
    match Encoding::for_label(std::str::from_utf8(label).ok()?)? {
        E::Utf16Le | E::Utf16Be => Some(E::Utf8),
        found => Some(found),
    }
}

// the encoding a page says it is in, before whatever its surroundings make of it
pub(crate) fn declared_encoding(bytes: &[u8]) -> Option<Encoding> {
    declared_in_markup(bytes).or_else(|| declared_in_xml(bytes))
}

// the encoding a style sheet names in its first bytes
pub(crate) fn sheet_encoding(bytes: &[u8]) -> Option<Encoding> {
    let label = bytes.strip_prefix(b"@charset \"")?;
    let label = &label[..find(&label[..label.len().min(1014)], b"\";")?];
    match Encoding::for_label(std::str::from_utf8(label).ok()?)? {
        E::Utf16Le | E::Utf16Be => Some(E::Utf8),
        found => Some(found),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(label: &str, bytes: &[u8]) -> String {
        Encoding::for_label(label).expect("a label").decode(bytes).0
    }

    fn write(label: &str, text: &str) -> Vec<u8> {
        let encoding = Encoding::for_label(label).expect("a label");
        encoding.encode(text, ("&#", ";"))
    }

    #[test]
    fn legacy_encodings_read_and_write_text() {
        for (label, bytes, text) in [
            (
                "Shift_JIS",
                &b"\x89\xbf\x8ai.com \xb6\xb6\xb8 \x87@"[..],
                "価格.com ｶｶｸ ①",
            ),
            (
                "euc-jp",
                b"\xb2\xc1\xb3\xca\xa4\xce \x8e\xb6\x8e\xb8",
                "価格の ｶｸ",
            ),
            ("iso-2022-jp", b"A\x1b$B2A3J\x1b(BB", "A価格B"),
            ("gb2312", b"\xd6\xd0\xce\xc4\x80", "中文€"),
            (
                "gb18030",
                b"\xd6\xd0\xa2\xe3\x94\x39\xfc\x36\xa8\xbc",
                "中€😀ḿ",
            ),
            ("big5", b"\xc1c\xc5\xe9\xa4\xa4\xa4\xe5", "繁體中文"),
            ("euc-kr", b"\xc7\xd1\xb1\xb9 \x8cc", "한국 똠"),
            ("windows-1251", b"\xc2\xca \xb9", "ВК №"),
            ("koi8-r", b"\xf0\xd2\xc9\xd7\xc5\xd4", "Привет"),
            ("latin1", b"\x80\xe9\x81", "€é\u{81}"),
            ("x-user-defined", b"a\xff", "a\u{f7ff}"),
        ] {
            assert_eq!(read(label, bytes), text, "{label}");
            assert_eq!(write(label, text), bytes, "{label}");
        }
        assert_eq!(read("euc-jp", b"\x8f\xb0\xa1"), "丂");
        assert_eq!(read("big5", b"\x88\x62\x87\x6b"), "Ê\u{304}霴");
        assert_eq!(read("shift_jis", b"\xf0\x40"), "\u{e000}");
    }

    #[test]
    fn every_character_of_a_table_is_written_as_it_is_read() {
        for label in [
            "gbk",
            "gb18030",
            "big5",
            "euc-kr",
            "euc-jp",
            "shift_jis",
            "iso-2022-jp",
        ] {
            let encoding = Encoding::for_label(label).unwrap();
            for lead in 0x21..=0xfe_u8 {
                for trail in 0x21..=0xfe_u8 {
                    let bytes = match encoding {
                        E::Iso2022Jp => vec![0x1b, b'$', b'B', lead, trail],
                        _ => vec![lead, trail],
                    };
                    let (text, _) = encoding.decode(&bytes);
                    let mut chars = text.chars();
                    let (Some(found), None) = (chars.next(), chars.next()) else {
                        continue;
                    };
                    // the private characters of shift_jis are read and never written
                    if found == '\u{fffd}' || matches!(found, '\u{e000}'..='\u{e757}') {
                        continue;
                    }
                    let written = encoding.encode(&text, ("<", ">"));
                    if encoding == E::Big5 && written.starts_with(b"<") {
                        assert!(lead < 0xa1, "{lead:x}{trail:x}");
                        continue;
                    }
                    assert_eq!(
                        encoding.decode(&written).0,
                        text,
                        "{label} {lead:x}{trail:x}"
                    );
                }
            }
        }
    }

    #[test]
    fn broken_bytes_cost_only_themselves() {
        for (label, bytes, text) in [
            ("shift_jis", &b"\x81<b\x82"[..], "\u{fffd}<b\u{fffd}"),
            ("euc-jp", b"\xb0\xffa\x8f\xa1b", "\u{fffd}a\u{fffd}b"),
            ("euc-kr", b"\xc7a\xff", "\u{fffd}a\u{fffd}"),
            ("big5", b"\xa4\x20\xa4\xff", "\u{fffd} \u{fffd}"),
            (
                "gb18030",
                b"\x81\x30<\x81\x30\x81<",
                "\u{fffd}0<\u{fffd}0\u{fffd}<",
            ),
            (
                "iso-2022-jp",
                b"\x1b$B\x32\x80\x1b(Bx\x1b(",
                "\u{fffd}x\u{fffd}(",
            ),
            ("utf-16le", b"\x00\xd8A\x00\x00", "\u{fffd}A\u{fffd}"),
            ("utf-8", b"a\xe2\x82<\xc3", "a\u{fffd}<\u{fffd}"),
            ("iso-2022-kr", b"<script>", "\u{fffd}"),
        ] {
            assert_eq!(read(label, bytes), text, "{label}");
        }
    }

    #[test]
    fn what_an_encoding_lacks_is_written_as_a_reference() {
        assert_eq!(write("latin1", "aя"), b"a&#1103;");
        assert_eq!(
            write("iso-2022-jp", "価😀\u{1b}"),
            b"\x1b$B2A\x1b(B&#128512;&#65533;"
        );
        assert_eq!(write("utf-16le", "я"), "я".as_bytes());
        let encoding = Encoding::for_label("windows-1251").unwrap();
        for (reference, encoded) in [
            ("/find?q=Вк&x=€а#Вк", "/find?q=%C2%EA&x=%88%E0#Вк"),
            ("?q=日 я", "?q=%26%2326085%3B%20%FF"),
            ("https://a.example/п?a", "https://a.example/п?a"),
            ("mailto:a?subject=я", "mailto:a?subject=я"),
        ] {
            assert_eq!(encode_query(reference, encoding), encoded);
        }
        assert_eq!(encode_query("?q=я", Encoding::Utf8), "?q=я");
    }

    #[test]
    fn a_page_says_what_it_is_in() {
        let name = |bytes: &[u8]| declared_encoding(bytes).map(Encoding::name);
        for (markup, wanted) in [
            ("<meta charset=Shift_JIS>", Some("Shift_JIS")),
            (
                "<META content='text/html; charset=windows-1251' http-equiv=\"Content-Type\">",
                Some("windows-1251"),
            ),
            ("<meta content='text/html; charset=euc-kr'>", None),
            (
                "<!-- <meta charset=big5> --><meta charset='gbk' >",
                Some("GBK"),
            ),
            (
                "<p title='<meta charset=big5>'><meta charset=koi8-r>",
                Some("KOI8-R"),
            ),
            ("<meta charset=utf-16>", Some("UTF-8")),
            ("<meta charset=x-user-defined>", Some("windows-1252")),
            (
                "<meta charset=nonsense><meta charset=euc-jp>",
                Some("EUC-JP"),
            ),
            (
                "<?xml version='1.0' encoding=\"iso-8859-2\"?><a/>",
                Some("ISO-8859-2"),
            ),
            ("<title>charset=big5</title>", None),
        ] {
            assert_eq!(name(markup.as_bytes()), wanted, "{markup}");
        }
        let far = |between: &str| format!("<head>{between}<meta charset=big5>");
        let long = "x".repeat(2000);
        assert_eq!(
            name(far(&format!("<title>{long}</title><script>'<div>'</script>")).as_bytes()),
            Some("Big5")
        );
        assert_eq!(name(far(&format!("<p>{long}</p>")).as_bytes()), None);
        assert_eq!(
            sheet_encoding(b"@charset \"windows-1251\";a{}").map(Encoding::name),
            Some("windows-1251")
        );
        assert_eq!(sheet_encoding(b"@charset 'windows-1251';"), None);
        for (content_type, wanted) in [
            ("text/html; charset=\"EUC-JP\"", Some("EUC-JP")),
            ("text/html;x=1; Charset=utf8", Some("UTF-8")),
            ("text/html", None),
        ] {
            assert_eq!(Encoding::of_type(content_type).map(Encoding::name), wanted);
        }
    }
}
