// glyph selection and positioning from a font's OpenType tables: GSUB single, multiple,
// alternate and ligature substitutions (directly, through extensions, and from chained contexts),
// arabic joining forms, gpos single/pair/mark-to-base/mark-to-ligature/mark-to-mark positioning,
// and legacy kern fallback

use crate::font::FontFace;
use crate::text_tables::JOINING_TYPE;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

// a glyph to draw, in font units, with the character it began at
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ShapedGlyph {
    pub(crate) glyph: u16,
    pub(crate) advance: f32,
    pub(crate) offset: f32,
    pub(crate) y_offset: f32,
    // index of the first character this glyph stands for
    pub(crate) cluster: usize,
}

// positional forms each glyph may take, from its joining with its neighbours
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Form {
    None,
    Isolated,
    Initial,
    Medial,
    Final,
}

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*data.get(at)?, *data.get(at + 1)?]))
}

fn i16_at(data: &[u8], at: usize) -> Option<i16> {
    u16_at(data, at).map(|value| value as i16)
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes([
        *data.get(at)?,
        *data.get(at + 1)?,
        *data.get(at + 2)?,
        *data.get(at + 3)?,
    ]))
}

// the index of a glyph in a coverage table
fn coverage(data: &[u8], table: usize, glyph: u16) -> Option<usize> {
    match u16_at(data, table)? {
        1 => {
            let count = usize::from(u16_at(data, table + 2)?);
            let (mut low, mut high) = (0, count);
            while low < high {
                let middle = (low + high) / 2;
                let found = u16_at(data, table + 4 + middle * 2)?;
                match found.cmp(&glyph) {
                    std::cmp::Ordering::Equal => return Some(middle),
                    std::cmp::Ordering::Less => low = middle + 1,
                    std::cmp::Ordering::Greater => high = middle,
                }
            }
            None
        }
        2 => {
            let count = usize::from(u16_at(data, table + 2)?);
            let (mut low, mut high) = (0, count);
            while low < high {
                let middle = (low + high) / 2;
                let record = table + 4 + middle * 6;
                let start = u16_at(data, record)?;
                if glyph < start {
                    high = middle;
                } else if glyph > u16_at(data, record + 2)? {
                    low = middle + 1;
                } else {
                    return Some(
                        usize::from(u16_at(data, record + 4)?) + usize::from(glyph - start),
                    );
                }
            }
            None
        }
        _ => None,
    }
}

// the class a class definition table gives a glyph
fn class_of(data: &[u8], table: usize, glyph: u16) -> u16 {
    let lookup = || -> Option<u16> {
        match u16_at(data, table)? {
            1 => {
                let start = u16_at(data, table + 2)?;
                let count = u16_at(data, table + 4)?;
                if glyph < start || glyph - start >= count {
                    return Some(0);
                }
                u16_at(data, table + 6 + usize::from(glyph - start) * 2)
            }
            2 => {
                let count = usize::from(u16_at(data, table + 2)?);
                let (mut low, mut high) = (0, count);
                while low < high {
                    let middle = (low + high) / 2;
                    let record = table + 4 + middle * 6;
                    let start = u16_at(data, record)?;
                    if glyph < start {
                        high = middle;
                    } else if glyph > u16_at(data, record + 2)? {
                        low = middle + 1;
                    } else {
                        return u16_at(data, record + 4);
                    }
                }
                Some(0)
            }
            _ => Some(0),
        }
    };
    lookup().unwrap_or(0)
}

const MAX_FEATURE_LOOKUPS: usize = 4096;

// a feature tag and the value it is set to
type Feature = ([u8; 4], u32);

// where a variable font swaps features of a layout table for others at an instance's
// coordinates, as one that draws another shape at small sizes does
fn feature_swaps(data: &[u8], table: usize, coordinates: &[f32]) -> Option<usize> {
    if u16_at(data, table + 2)? == 0 {
        return None;
    }
    let list = table
        + usize::try_from(u32_at(data, table + 10)?)
            .ok()
            .filter(|&at| at != 0)?;
    let count = (u32_at(data, list + 4)? as usize).min(MAX_FEATURE_LOOKUPS);
    let holds = |set: usize| -> Option<bool> {
        let conditions = usize::from(u16_at(data, set)?);
        for index in 0..conditions {
            let condition = set + u32_at(data, set + 2 + index * 4)? as usize;
            if u16_at(data, condition)? != 1 {
                return Some(false);
            }
            let axis = usize::from(u16_at(data, condition + 2)?);
            // the default instance keeps no coordinates, all of which are zero
            let at = (coordinates.get(axis).copied().unwrap_or(0.0) * 16384.0).round() as i32;
            let bound = |offset: usize| Some(i32::from(u16_at(data, condition + offset)? as i16));
            if at < bound(4)? || at > bound(6)? {
                return Some(false);
            }
        }
        Some(true)
    };
    for index in 0..count {
        let record = list + 8 + index * 8;
        let conditions = u32_at(data, record)? as usize;
        if conditions == 0 || holds(list + conditions)? {
            let swaps = u32_at(data, record + 4)? as usize;
            return (swaps != 0).then_some(list + swaps);
        }
    }
    None
}

// the table a feature is swapped for
fn swapped_feature(data: &[u8], swaps: usize, feature: usize) -> Option<usize> {
    let count = usize::from(u16_at(data, swaps + 4)?);
    (0..count)
        .map(|index| swaps + 6 + index * 6)
        .find(|&record| u16_at(data, record).map(usize::from) == Some(feature))
        .and_then(|record| Some(swaps + u32_at(data, record + 2)? as usize))
}

// the lookups, in lookup list order, that a script's default language system turns on for the
// features asked for, each with the feature tag and value that turned it on
fn feature_lookups(
    data: &[u8],
    (table, swaps): (usize, Option<usize>),
    scripts: &[&[u8; 4]],
    features: &[Feature],
) -> Vec<(u16, Feature)> {
    feature_lookups_with_script(data, (table, swaps), scripts, features).1
}

fn feature_lookups_with_script(
    data: &[u8],
    (table, swaps): (usize, Option<usize>),
    scripts: &[&[u8; 4]],
    features: &[Feature],
) -> (Option<[u8; 4]>, Vec<(u16, Feature)>) {
    type ScriptFeatures = ([u8; 4], Vec<(u16, Feature)>);
    let find = || -> Option<ScriptFeatures> {
        let script_list = table + usize::from(u16_at(data, table + 4)?);
        let feature_list = table + usize::from(u16_at(data, table + 6)?);
        let script_count = usize::from(u16_at(data, script_list)?);
        let mut script = None;
        'wanted: for wanted in scripts {
            for index in 0..script_count {
                let record = script_list + 2 + index * 6;
                if data.get(record..record + 4)? == wanted.as_slice() {
                    script = Some((
                        **wanted,
                        script_list + usize::from(u16_at(data, record + 4)?),
                    ));
                    break 'wanted;
                }
            }
        }
        let (matched_tag, script) = script?;
        let default = u16_at(data, script)?;
        if default == 0 {
            return None;
        }
        let language = script + usize::from(default);
        let count = usize::from(u16_at(data, language + 4)?);
        let mut lookups = Vec::new();
        for index in 0..count {
            let feature = usize::from(u16_at(data, language + 6 + index * 2)?);
            let record = feature_list + 2 + feature * 6;
            let tag = data.get(record..record + 4)?;
            let Some(wanted) = features.iter().find(|(wanted, _)| wanted.as_slice() == tag) else {
                continue;
            };
            let feature_table = match swaps.and_then(|at| swapped_feature(data, at, feature)) {
                Some(swapped) => swapped,
                None => feature_list + usize::from(u16_at(data, record + 4)?),
            };
            let lookup_count = usize::from(u16_at(data, feature_table + 2)?);
            for lookup in 0..lookup_count.min(MAX_FEATURE_LOOKUPS - lookups.len()) {
                lookups.push((u16_at(data, feature_table + 4 + lookup * 2)?, *wanted));
            }
        }
        lookups.sort_unstable_by_key(|(index, _)| *index);
        lookups.dedup_by_key(|(index, _)| *index);
        Some((matched_tag, lookups))
    };
    match find() {
        Some((tag, lookups)) => (Some(tag), lookups),
        None => (None, Vec::new()),
    }
}

// a lookup's kind, flag, optional mark filtering set, and subtables (unwrapping extensions)
fn lookup_table_info(
    data: &[u8],
    table: usize,
    index: u16,
    extension_type: u16,
) -> Option<(u16, u16, Option<u16>, Vec<usize>)> {
    let lookup_list = table + usize::from(u16_at(data, table + 8)?);
    let lookup = lookup_list + usize::from(u16_at(data, lookup_list + 2 + usize::from(index) * 2)?);
    let kind = u16_at(data, lookup)?;
    let flag = u16_at(data, lookup + 2)?;
    let count = usize::from(u16_at(data, lookup + 4)?);
    let mut wrapped = kind;
    let mut subtables = Vec::with_capacity(count);
    for subtable in 0..count {
        let mut at = lookup + usize::from(u16_at(data, lookup + 6 + subtable * 2)?);
        if kind == extension_type {
            wrapped = u16_at(data, at + 2)?;
            at += u32_at(data, at + 4)? as usize;
        }
        subtables.push(at);
    }
    let mark_filter_set = if flag & 0x0010 != 0 {
        u16_at(data, lookup + 6 + count * 2)
    } else {
        None
    };
    Some((wrapped, flag, mark_filter_set, subtables))
}

#[cfg(test)]
// a lookup's flag and subtables, with extension subtables followed to what they wrap
fn lookup_subtables(
    data: &[u8],
    table: usize,
    index: u16,
    extension_type: u16,
) -> Option<(u16, u16, Vec<usize>)> {
    let (kind, flag, _, subtables) = lookup_table_info(data, table, index, extension_type)?;
    Some((kind, flag, subtables))
}

#[derive(Clone, Copy)]
struct CoverageFilter {
    // exact coverage bitset for glyph ids 0..128 so common latin glyphs skip binary search
    low_mask: u128,
    // inclusive bounds for glyph ids >= 128 (u16::max..0 when none)
    high_min: u16,
    high_max: u16,
}

#[derive(Clone, Copy)]
struct RunGlyphSet {
    low_mask: u128,
    high_min: u16,
    high_max: u16,
    has_marks: bool,
}

impl RunGlyphSet {
    fn from_glyphs(data: &[u8], gdef: &CachedGdef, glyphs: &[Glyph]) -> Self {
        let mut low_mask = 0_u128;
        let mut high_min = u16::MAX;
        let mut high_max = 0_u16;
        let mut has_marks = false;
        for glyph in glyphs {
            let id = glyph.id;
            if id < 128 {
                low_mask |= 1_u128 << id;
                if gdef.low_classes[usize::from(id)] == 3 {
                    has_marks = true;
                }
            } else {
                high_min = high_min.min(id);
                high_max = high_max.max(id);
                if gdef.glyph_class(data, id) == 3 {
                    has_marks = true;
                }
            }
        }
        Self {
            low_mask,
            high_min,
            high_max,
            has_marks,
        }
    }

    fn from_shaped(data: &[u8], gdef: &CachedGdef, glyphs: &[ShapedGlyph]) -> Self {
        let mut low_mask = 0_u128;
        let mut high_min = u16::MAX;
        let mut high_max = 0_u16;
        let mut has_marks = false;
        for glyph in glyphs {
            let id = glyph.glyph;
            if id < 128 {
                low_mask |= 1_u128 << id;
                if gdef.low_classes[usize::from(id)] == 3 {
                    has_marks = true;
                }
            } else {
                high_min = high_min.min(id);
                high_max = high_max.max(id);
                if gdef.glyph_class(data, id) == 3 {
                    has_marks = true;
                }
            }
        }
        Self {
            low_mask,
            high_min,
            high_max,
            has_marks,
        }
    }
}

impl CoverageFilter {
    const EMPTY: Self = Self {
        low_mask: 0,
        high_min: u16::MAX,
        high_max: 0,
    };

    const ALL: Self = Self {
        low_mask: u128::MAX,
        high_min: 128,
        high_max: u16::MAX,
    };

    #[inline]
    fn is_empty(self) -> bool {
        self.low_mask == 0 && self.high_min > self.high_max
    }

    #[inline]
    fn may_contain(self, glyph: u16) -> bool {
        if glyph < 128 {
            (self.low_mask >> glyph) & 1 != 0
        } else {
            glyph >= self.high_min && glyph <= self.high_max
        }
    }

    #[inline]
    fn may_overlap(self, run: RunGlyphSet) -> bool {
        (self.low_mask & run.low_mask) != 0
            || (run.high_min <= self.high_max && run.high_max >= self.high_min)
    }

    fn union(self, other: Self) -> Self {
        Self {
            low_mask: self.low_mask | other.low_mask,
            high_min: self.high_min.min(other.high_min),
            high_max: self.high_max.max(other.high_max),
        }
    }
}

fn coverage_filter(data: &[u8], table: usize) -> CoverageFilter {
    let build = || -> Option<CoverageFilter> {
        match u16_at(data, table)? {
            1 => {
                let count = usize::from(u16_at(data, table + 2)?);
                if count == 0 {
                    return Some(CoverageFilter::EMPTY);
                }
                let last = u16_at(data, table + 4 + (count - 1) * 2)?;
                let mut low_mask = 0_u128;
                let mut high_min = u16::MAX;
                let mut high_max = 0_u16;
                for i in 0..count {
                    let g = u16_at(data, table + 4 + i * 2)?;
                    if g >= 128 {
                        high_min = g;
                        high_max = last;
                        break;
                    }
                    low_mask |= 1_u128 << g;
                }
                Some(CoverageFilter {
                    low_mask,
                    high_min,
                    high_max,
                })
            }
            2 => {
                let count = usize::from(u16_at(data, table + 2)?);
                if count == 0 {
                    return Some(CoverageFilter::EMPTY);
                }
                let last = u16_at(data, table + 4 + (count - 1) * 6 + 2)?;
                let mut low_mask = 0_u128;
                let mut high_min = u16::MAX;
                let mut high_max = 0_u16;
                for i in 0..count {
                    let record = table + 4 + i * 6;
                    let start = u16_at(data, record)?;
                    let end = u16_at(data, record + 2)?;
                    if start < 128 {
                        let clamped = end.min(127);
                        for g in start..=clamped {
                            low_mask |= 1_u128 << g;
                        }
                    }
                    if end >= 128 {
                        high_min = start.max(128);
                        high_max = last;
                        break;
                    }
                }
                Some(CoverageFilter {
                    low_mask,
                    high_min,
                    high_max,
                })
            }
            _ => None,
        }
    };
    build().unwrap_or(CoverageFilter::EMPTY)
}

fn subtable_coverage_filter(data: &[u8], kind: u16, subtable: usize) -> CoverageFilter {
    match kind {
        1..=4 => u16_at(data, subtable + 2)
            .map(|offset| coverage_filter(data, subtable + usize::from(offset)))
            .unwrap_or(CoverageFilter::EMPTY),
        5 => {
            let extract = || -> Option<CoverageFilter> {
                match u16_at(data, subtable)? {
                    1 | 2 => Some(coverage_filter(
                        data,
                        subtable + usize::from(u16_at(data, subtable + 2)?),
                    )),
                    3 => {
                        let glyph_count = usize::from(u16_at(data, subtable + 2)?);
                        if glyph_count == 0 {
                            return Some(CoverageFilter::EMPTY);
                        }
                        let first_cov = u16_at(data, subtable + 6)?;
                        Some(coverage_filter(data, subtable + usize::from(first_cov)))
                    }
                    _ => Some(CoverageFilter::EMPTY),
                }
            };
            extract().unwrap_or(CoverageFilter::EMPTY)
        }
        6 => {
            let extract = || -> Option<CoverageFilter> {
                match u16_at(data, subtable)? {
                    1 | 2 => Some(coverage_filter(
                        data,
                        subtable + usize::from(u16_at(data, subtable + 2)?),
                    )),
                    3 => {
                        let bt_count = usize::from(u16_at(data, subtable + 2)?);
                        let input_at = subtable + 4 + bt_count * 2;
                        let input_count = usize::from(u16_at(data, input_at)?);
                        if input_count == 0 {
                            return Some(CoverageFilter::EMPTY);
                        }
                        let first_cov = u16_at(data, input_at + 2)?;
                        Some(coverage_filter(data, subtable + usize::from(first_cov)))
                    }
                    _ => Some(CoverageFilter::EMPTY),
                }
            };
            extract().unwrap_or(CoverageFilter::EMPTY)
        }
        _ => CoverageFilter::ALL,
    }
}

fn gpos_subtable_coverage_filter(data: &[u8], kind: u16, subtable: usize) -> CoverageFilter {
    match kind {
        1 | 2 | 4 | 5 | 6 => u16_at(data, subtable + 2)
            .map(|offset| coverage_filter(data, subtable + usize::from(offset)))
            .unwrap_or(CoverageFilter::EMPTY),
        _ => CoverageFilter::ALL,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScriptHint {
    Latin,
    Arabic,
    Hebrew,
    Cyrillic,
    Greek,
    Devanagari,
    Bengali,
    Gurmukhi,
    Gujarati,
    Oriya,
    Tamil,
    Telugu,
    Kannada,
    Malayalam,
}

impl ScriptHint {
    fn is_indic(self) -> bool {
        matches!(
            self,
            Self::Devanagari
                | Self::Bengali
                | Self::Gurmukhi
                | Self::Gujarati
                | Self::Oriya
                | Self::Tamil
                | Self::Telugu
                | Self::Kannada
                | Self::Malayalam
        )
    }

    fn detect(characters: &[char]) -> (Self, bool) {
        let mut fallback = Self::Latin;
        for &c in characters {
            if c.is_ascii() {
                continue;
            }
            if joining_type(c).is_some() {
                return (Self::Arabic, true);
            }
            let u = u32::from(c);
            if matches!(u, 0x0900..=0x097F | 0xA8E0..=0xA8FF) {
                return (Self::Devanagari, false);
            }
            if matches!(u, 0x0980..=0x09FF) {
                return (Self::Bengali, false);
            }
            if matches!(u, 0x0A00..=0x0A7F) {
                return (Self::Gurmukhi, false);
            }
            if matches!(u, 0x0A80..=0x0AFF) {
                return (Self::Gujarati, false);
            }
            if matches!(u, 0x0B00..=0x0B7F) {
                return (Self::Oriya, false);
            }
            if matches!(u, 0x0B80..=0x0BFF) {
                return (Self::Tamil, false);
            }
            if matches!(u, 0x0C00..=0x0C7F) {
                return (Self::Telugu, false);
            }
            if matches!(u, 0x0C80..=0x0CFF) {
                return (Self::Kannada, false);
            }
            if matches!(u, 0x0D00..=0x0D7F) {
                return (Self::Malayalam, false);
            }
            if fallback == Self::Latin {
                if matches!(u, 0x0590..=0x05FF) {
                    fallback = Self::Hebrew;
                } else if matches!(u, 0x0400..=0x052F) {
                    fallback = Self::Cyrillic;
                } else if matches!(u, 0x0370..=0x03FF | 0x1F00..=0x1FFF) {
                    fallback = Self::Greek;
                }
            }
        }
        (fallback, false)
    }

    fn tags(self) -> &'static [&'static [u8; 4]] {
        match self {
            Self::Arabic => &[b"arab", b"DFLT", b"latn"],
            Self::Hebrew => &[b"hebr", b"DFLT", b"latn"],
            Self::Cyrillic => &[b"cyrl", b"DFLT", b"latn"],
            Self::Greek => &[b"grek", b"DFLT", b"latn"],
            Self::Devanagari => &[b"dev2", b"deva", b"DFLT", b"latn"],
            Self::Bengali => &[b"bng2", b"beng", b"DFLT", b"latn"],
            Self::Gurmukhi => &[b"gur2", b"guru", b"DFLT", b"latn"],
            Self::Gujarati => &[b"gjr2", b"gujr", b"DFLT", b"latn"],
            Self::Oriya => &[b"ory2", b"orya", b"DFLT", b"latn"],
            Self::Tamil => &[b"tml2", b"taml", b"DFLT", b"latn"],
            Self::Telugu => &[b"tel2", b"telu", b"DFLT", b"latn"],
            Self::Kannada => &[b"knd2", b"knda", b"DFLT", b"latn"],
            Self::Malayalam => &[b"mlm2", b"mlym", b"DFLT", b"latn"],
            Self::Latin => &[b"latn", b"DFLT", b"cyrl", b"grek"],
        }
    }
}

struct CachedSubtable {
    offset: usize,
    filter: CoverageFilter,
}

struct CachedGsubLookup {
    kind: u16,
    flag: u16,
    mark_filter_set: Option<u16>,
    wanted_form: Option<Form>,
    value: u32,
    filter: CoverageFilter,
    subtables: Vec<CachedSubtable>,
}

struct CachedGposLookup {
    kind: u16,
    flag: u16,
    mark_filter_set: Option<u16>,
    filter: CoverageFilter,
    subtables: Vec<CachedSubtable>,
}

#[derive(PartialEq, Eq)]
struct PlanKey {
    data_ptr: usize,
    data_len: usize,
    gsub: Option<usize>,
    gpos: Option<usize>,
    // the feature swaps an instance of a variable font makes in the two tables
    swaps: (Option<usize>, Option<usize>),
    sfnt_head: [u8; 64],
    gsub_head: [u8; 16],
    gpos_head: [u8; 16],
    script: ScriptHint,
    overrides: Vec<Feature>,
}

struct CachedGdef {
    // gdef glyph classes: 1=base, 2=ligature, 3=mark, 4=component
    glyph_classes: Option<usize>,
    mark_attach_classes: Option<usize>,
    mark_glyph_sets: Option<usize>,
    low_classes: [u8; 128],
}

impl CachedGdef {
    fn parse(face: &FontFace, data: &[u8]) -> Self {
        let Some(gdef) = face.table(b"GDEF") else {
            return Self {
                glyph_classes: None,
                mark_attach_classes: None,
                mark_glyph_sets: None,
                low_classes: [0; 128],
            };
        };
        let major = u16_at(data, gdef).unwrap_or(0);
        let minor = u16_at(data, gdef + 2).unwrap_or(0);
        let glyph_classes = u16_at(data, gdef + 4)
            .filter(|&off| off != 0)
            .map(|off| gdef + usize::from(off));
        let mark_attach_classes = u16_at(data, gdef + 10)
            .filter(|&off| off != 0)
            .map(|off| gdef + usize::from(off));
        let mark_glyph_sets = (major > 1 || (major == 1 && minor >= 2))
            .then(|| u16_at(data, gdef + 12))
            .flatten()
            .filter(|&off| off != 0)
            .map(|off| gdef + usize::from(off));
        let mut low_classes = [0_u8; 128];
        if let Some(table) = glyph_classes {
            fill_low_classes(data, table, &mut low_classes);
        }
        Self {
            glyph_classes,
            mark_attach_classes,
            mark_glyph_sets,
            low_classes,
        }
    }

    #[inline]
    fn glyph_class(&self, data: &[u8], glyph: u16) -> u16 {
        if glyph < 128 {
            u16::from(self.low_classes[usize::from(glyph)])
        } else {
            self.glyph_classes
                .map_or(0, |classes| class_of(data, classes, glyph))
        }
    }

    #[inline]
    fn is_mark(&self, data: &[u8], glyph: u16) -> bool {
        self.glyph_class(data, glyph) == 3
    }

    fn in_mark_filtering_set(&self, data: &[u8], set_index: u16, glyph: u16) -> bool {
        let Some(table) = self.mark_glyph_sets else {
            return false;
        };
        let Some(count) = u16_at(data, table + 2) else {
            return false;
        };
        if set_index >= count {
            return false;
        }
        let Some(cov_off) = u32_at(data, table + 4 + usize::from(set_index) * 4) else {
            return false;
        };
        coverage(data, table + cov_off as usize, glyph).is_some()
    }

    fn skipped(&self, data: &[u8], flag: u16, mark_filter_set: Option<u16>, glyph: u16) -> bool {
        if flag & 0xFF1E == 0 {
            return false;
        }
        let class = self.glyph_class(data, glyph);
        if flag & 0x0002 != 0 && class == 1 {
            return true;
        }
        if flag & 0x0004 != 0 && class == 2 {
            return true;
        }
        if class == 3 {
            if flag & 0x0008 != 0 {
                return true;
            }
            let attach_type = flag >> 8;
            if attach_type != 0 {
                let mark_class = self
                    .mark_attach_classes
                    .map_or(0, |classes| class_of(data, classes, glyph));
                if mark_class != attach_type {
                    return true;
                }
            }
            if let Some(set_index) = mark_filter_set
                && !self.in_mark_filtering_set(data, set_index, glyph)
            {
                return true;
            }
        }
        false
    }
}

fn fill_low_classes(data: &[u8], table: usize, out: &mut [u8; 128]) {
    match u16_at(data, table) {
        Some(1) => {
            let Some(start) = u16_at(data, table + 2) else {
                return;
            };
            let Some(count) = u16_at(data, table + 4) else {
                return;
            };
            if start >= 128 {
                return;
            }
            let end = usize::from(start)
                .saturating_add(usize::from(count))
                .min(128);
            for (idx, slot) in out[usize::from(start)..end].iter_mut().enumerate() {
                if let Some(c) = u16_at(data, table + 6 + idx * 2) {
                    *slot = c.min(255) as u8;
                }
            }
        }
        Some(2) => {
            let Some(count) = u16_at(data, table + 2) else {
                return;
            };
            for i in 0..usize::from(count) {
                let rec = table + 4 + i * 6;
                let (Some(start), Some(end), Some(c)) = (
                    u16_at(data, rec),
                    u16_at(data, rec + 2),
                    u16_at(data, rec + 4),
                ) else {
                    break;
                };
                if start >= 128 {
                    break;
                }
                let class = c.min(255) as u8;
                for slot in &mut out[usize::from(start)..=usize::from(end.min(127))] {
                    *slot = class;
                }
            }
        }
        _ => {}
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum IndicCat {
    #[default]
    Other,
    Consonant,
    Ra,
    Vowel,
    Nukta,
    Halant,
    Matra,
    Modifier,
    Zwj,
    Zwnj,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum IndicPos {
    #[default]
    Start,
    RaToBecomeReph,
    PreM,
    PreC,
    BaseC,
    AfterMain,
    BelowC,
    BelowM,
    AboveM,
    PostC,
    PostM,
    Smvd,
}

const MASK_RPHF: u16 = 1 << 0;
const MASK_HALF: u16 = 1 << 1;
const MASK_BLWF: u16 = 1 << 2;
const MASK_PSTF: u16 = 1 << 3;
const MASK_PREF: u16 = 1 << 4;
const MASK_ABVF: u16 = 1 << 5;

struct IndicPlan {
    is_v2: bool,
    pre_reorder: Vec<CachedGsubLookup>,
    rphf: Vec<CachedGsubLookup>,
    rkrf: Vec<CachedGsubLookup>,
    pref: Vec<CachedGsubLookup>,
    blwf: Vec<CachedGsubLookup>,
    abvf: Vec<CachedGsubLookup>,
    half: Vec<CachedGsubLookup>,
    pstf: Vec<CachedGsubLookup>,
    vatu: Vec<CachedGsubLookup>,
    cjct: Vec<CachedGsubLookup>,
    post_reorder: Vec<CachedGsubLookup>,
}

struct ShapingPlan {
    key: PlanKey,
    gdef: CachedGdef,
    gsub: Option<usize>,
    gsub_lookups: Vec<CachedGsubLookup>,
    indic: Option<IndicPlan>,
    gpos_has_placement: bool,
    legacy_kern: Option<usize>,
    gpos_lookups: Vec<CachedGposLookup>,
}

const MAX_SHAPING_PLANS: usize = 32;

thread_local! {
    static SHAPING_PLANS: RefCell<Vec<Rc<ShapingPlan>>> = const { RefCell::new(Vec::new()) };
}

fn head_bytes<const N: usize>(data: &[u8], offset: usize) -> [u8; N] {
    let mut out = [0u8; N];
    if let Some(slice) = data.get(offset..) {
        let len = slice.len().min(N);
        out[..len].copy_from_slice(&slice[..len]);
    }
    out
}

fn gpos_subtable_has_placement(data: &[u8], kind: u16, subtable: usize) -> bool {
    match kind {
        4..=6 => true,
        1 => u16_at(data, subtable + 4).is_some_and(|vf| vf & 0x0003 != 0),
        2 => {
            let vf1 = u16_at(data, subtable + 4).unwrap_or(0);
            let vf2 = u16_at(data, subtable + 6).unwrap_or(0);
            (vf1 & 0x0003 != 0) || (vf2 & 0x0003 != 0)
        }
        _ => false,
    }
}

fn compile_gsub_lookups(
    data: &[u8],
    (gsub_table, swaps): (usize, Option<usize>),
    scripts: &[&[u8; 4]],
    features: &[Feature],
    arabic: bool,
) -> (Option<[u8; 4]>, Vec<CachedGsubLookup>) {
    let (matched_script, raw_lookups) =
        feature_lookups_with_script(data, (gsub_table, swaps), scripts, features);
    let mut out = Vec::new();
    for (lookup, (feature, value)) in raw_lookups {
        let Some((kind, flag, mark_filter_set, raw_subtables)) =
            lookup_table_info(data, gsub_table, lookup, 7)
        else {
            continue;
        };
        if !matches!(kind, 1..=6) {
            continue;
        }
        let wanted_form = if arabic {
            match &feature {
                b"isol" => Some(Form::Isolated),
                b"init" => Some(Form::Initial),
                b"medi" => Some(Form::Medial),
                b"fina" => Some(Form::Final),
                _ => None,
            }
        } else {
            None
        };
        let mut lookup_filter = CoverageFilter::EMPTY;
        let mut subtables = Vec::with_capacity(raw_subtables.len());
        for offset in raw_subtables {
            let filter = subtable_coverage_filter(data, kind, offset);
            if filter.is_empty() {
                continue;
            }
            lookup_filter = lookup_filter.union(filter);
            subtables.push(CachedSubtable { offset, filter });
        }
        if !subtables.is_empty() {
            out.push(CachedGsubLookup {
                kind,
                flag,
                mark_filter_set,
                wanted_form,
                value,
                filter: lookup_filter,
                subtables,
            });
        }
    }
    (matched_script, out)
}

fn indic_stage_features(base: &[[u8; 4]], overrides: &[Feature]) -> Vec<Feature> {
    let mut out: Vec<Feature> = base.iter().map(|&tag| (tag, 1)).collect();
    for &(tag, value) in overrides {
        if let Some(pos) = out.iter().position(|(known, _)| *known == tag) {
            if value == 0 {
                out.remove(pos);
            } else {
                out[pos].1 = value;
            }
        }
    }
    out
}

fn build_indic_plan(
    data: &[u8],
    gsub_table: (usize, Option<usize>),
    scripts: &[&[u8; 4]],
    overrides: &[Feature],
) -> IndicPlan {
    let stage = |tags: &[[u8; 4]]| {
        let feats = indic_stage_features(tags, overrides);
        compile_gsub_lookups(data, gsub_table, scripts, &feats, false)
    };
    let (matched_pre, pre_reorder) = stage(&[*b"locl", *b"ccmp", *b"nukt", *b"akhn"]);
    let (matched_rphf, rphf) = stage(&[*b"rphf"]);
    let (_, rkrf) = stage(&[*b"rkrf"]);
    let (_, pref) = stage(&[*b"pref"]);
    let (_, blwf) = stage(&[*b"blwf"]);
    let (_, abvf) = stage(&[*b"abvf"]);
    let (_, half) = stage(&[*b"half"]);
    let (_, pstf) = stage(&[*b"pstf"]);
    let (_, vatu) = stage(&[*b"vatu"]);
    let (_, cjct) = stage(&[*b"cjct"]);

    const BASIC_TAGS: &[[u8; 4]] = &[
        *b"locl", *b"ccmp", *b"nukt", *b"akhn", *b"rphf", *b"rkrf", *b"pref", *b"blwf", *b"abvf",
        *b"half", *b"pstf", *b"vatu", *b"cjct",
    ];
    let mut post_feats = indic_stage_features(
        &[
            *b"init", *b"pres", *b"abvs", *b"blws", *b"psts", *b"haln", *b"calt", *b"clig",
            *b"rlig", *b"liga",
        ],
        overrides,
    );
    for &(tag, value) in overrides {
        if value != 0
            && !BASIC_TAGS.contains(&tag)
            && !post_feats.iter().any(|(known, _)| *known == tag)
        {
            post_feats.push((tag, value));
        }
    }
    let (matched_post, post_reorder) =
        compile_gsub_lookups(data, gsub_table, scripts, &post_feats, false);
    let matched_script = matched_pre.or(matched_rphf).or(matched_post);
    // indic v2 script tags end with '2' (dev2, bng2, etc); default to v2 if script is dflt
    let is_v2 = matched_script.is_none_or(|tag| tag[3] == b'2' || &tag == b"DFLT");
    IndicPlan {
        is_v2,
        pre_reorder,
        rphf,
        rkrf,
        pref,
        blwf,
        abvf,
        half,
        pstf,
        vatu,
        cjct,
        post_reorder,
    }
}

fn build_shaping_plan(
    face: &FontFace,
    script: ScriptHint,
    overrides: &[Feature],
) -> Rc<ShapingPlan> {
    let data = face.data();
    let gsub = face.table(b"GSUB");
    let gpos = face.table(b"GPOS");
    let sfnt_head = head_bytes::<64>(data, 0);
    let gsub_head = gsub.map_or([0; 16], |off| head_bytes::<16>(data, off));
    let gpos_head = gpos.map_or([0; 16], |off| head_bytes::<16>(data, off));
    let data_ptr = data.as_ptr() as usize;
    let data_len = data.len();
    let swaps_of = |table: Option<usize>| feature_swaps(data, table?, face.coordinates());
    let (gsub_swaps, gpos_swaps) = (swaps_of(gsub), swaps_of(gpos));

    let hit = SHAPING_PLANS.with(|plans| {
        plans.borrow().iter().find_map(|plan| {
            let k = &plan.key;
            (k.data_ptr == data_ptr
                && k.data_len == data_len
                && k.gsub == gsub
                && k.gpos == gpos
                && k.swaps == (gsub_swaps, gpos_swaps)
                && k.script == script
                && k.overrides.as_slice() == overrides
                && k.sfnt_head == sfnt_head
                && k.gsub_head == gsub_head
                && k.gpos_head == gpos_head)
                .then(|| Rc::clone(plan))
        })
    });
    if let Some(plan) = hit {
        return plan;
    }

    // required ligatures apply in every script, as harfbuzz has them; icon fonts such as
    // material icons turn their names into glyphs with nothing else
    let mut gsub_features = [
        *b"rvrn", *b"ccmp", *b"locl", *b"rlig", *b"liga", *b"clig", *b"calt",
    ]
    .map(|tag| (tag, 1))
    .to_vec();
    if script == ScriptHint::Arabic {
        gsub_features.extend([*b"isol", *b"init", *b"medi", *b"fina"].map(|tag| (tag, 1)));
    }
    let mut gpos_features = [*b"kern", *b"mark", *b"mkmk", *b"dist", *b"abvm", *b"blwm"]
        .map(|tag| (tag, 1))
        .to_vec();
    for &(tag, value) in overrides {
        gsub_features.retain(|(known, _)| *known != tag);
        gpos_features.retain(|(known, _)| *known != tag);
        if value != 0 {
            gsub_features.push((tag, value));
            gpos_features.push((tag, value));
        }
    }
    let has_kern_feature = gpos_features.iter().any(|(tag, _)| tag == b"kern");
    let scripts = script.tags();

    let (gsub_lookups, indic) = if let Some(gsub_table) = gsub {
        if script.is_indic() {
            (
                Vec::new(),
                Some(build_indic_plan(
                    data,
                    (gsub_table, gsub_swaps),
                    scripts,
                    overrides,
                )),
            )
        } else {
            let (_, lookups) = compile_gsub_lookups(
                data,
                (gsub_table, gsub_swaps),
                scripts,
                &gsub_features,
                script == ScriptHint::Arabic,
            );
            (lookups, None)
        }
    } else {
        (Vec::new(), None)
    };

    let mut gpos_has_kern_lookups = false;
    let mut gpos_has_placement = false;
    let mut gpos_lookups = Vec::new();
    if let Some(gpos_table) = gpos {
        let lookups = feature_lookups(data, (gpos_table, gpos_swaps), scripts, &gpos_features);
        for (lookup, (feature, _)) in lookups {
            if &feature == b"kern" {
                gpos_has_kern_lookups = true;
            }
            let Some((kind, flag, mark_filter_set, raw_subtables)) =
                lookup_table_info(data, gpos_table, lookup, 9)
            else {
                continue;
            };
            if !matches!(kind, 1 | 2 | 4 | 5 | 6) {
                continue;
            }
            let mut lookup_filter = CoverageFilter::EMPTY;
            let mut subtables = Vec::with_capacity(raw_subtables.len());
            for offset in raw_subtables {
                let filter = gpos_subtable_coverage_filter(data, kind, offset);
                if filter.is_empty() {
                    continue;
                }
                if gpos_subtable_has_placement(data, kind, offset) {
                    gpos_has_placement = true;
                }
                lookup_filter = lookup_filter.union(filter);
                subtables.push(CachedSubtable { offset, filter });
            }
            if !subtables.is_empty() {
                gpos_lookups.push(CachedGposLookup {
                    kind,
                    flag,
                    mark_filter_set,
                    filter: lookup_filter,
                    subtables,
                });
            }
        }
    }

    let gdef = CachedGdef::parse(face, data);
    let legacy_kern = if has_kern_feature && !gpos_has_kern_lookups {
        face.table(b"kern")
    } else {
        None
    };

    let plan = Rc::new(ShapingPlan {
        key: PlanKey {
            data_ptr,
            data_len,
            gsub,
            gpos,
            swaps: (gsub_swaps, gpos_swaps),
            sfnt_head,
            gsub_head,
            gpos_head,
            script,
            overrides: overrides.to_vec(),
        },
        gdef,
        gsub,
        gsub_lookups,
        indic,
        gpos_has_placement,
        legacy_kern,
        gpos_lookups,
    });
    SHAPING_PLANS.with(|plans| {
        let mut plans = plans.borrow_mut();
        if plans.len() >= MAX_SHAPING_PLANS {
            plans.remove(0);
        }
        plans.push(Rc::clone(&plan));
    });
    plan
}

#[derive(Clone, Copy)]
struct Glyph {
    id: u16,
    cluster: usize,
    form: Form,
    // ligature attachment identity and 0-based component index for marktoligature
    lig_id: u16,
    lig_comp: u16,
    lig_components: u16,
    indic_cat: IndicCat,
    indic_pos: IndicPos,
    indic_mask: u16,
}

#[derive(Clone, Copy, Default)]
struct GlyphPos {
    x_place: f32,
    y_place: f32,
    // (target_index, dx_anchor, dy_anchor) where target_index < self_index
    attach: Option<(usize, f32, f32)>,
}

struct GlyphOffsetEntry {
    data_ptr: usize,
    data_len: usize,
    sfnt_head: [u8; 64],
    overrides: Vec<Feature>,
    glyphs: Vec<u16>,
    // (x_offset_ltr, x_offset_rtl, y_offset) in font units
    offsets: Rc<[(f32, f32, f32)]>,
}

const MAX_GLYPH_OFFSET_ENTRIES: usize = 512;

thread_local! {
    static ANY_GLYPH_OFFSETS: Cell<bool> = const { Cell::new(false) };
    static GLYPH_OFFSETS: RefCell<Vec<GlyphOffsetEntry>> = const { RefCell::new(Vec::new()) };
}

#[inline]
pub(crate) fn has_any_glyph_offsets() -> bool {
    ANY_GLYPH_OFFSETS.with(Cell::get)
}

fn cache_glyph_offsets(data: &[u8], overrides: &[Feature], shaped: &[ShapedGlyph], rtl_x: &[f32]) {
    ANY_GLYPH_OFFSETS.with(|flag| flag.set(true));
    let data_ptr = data.as_ptr() as usize;
    let data_len = data.len();
    let sfnt_head = head_bytes::<64>(data, 0);
    let glyphs: Vec<u16> = shaped.iter().map(|g| g.glyph).collect();
    let offsets: Rc<[(f32, f32, f32)]> = shaped
        .iter()
        .zip(rtl_x.iter())
        .map(|(g, &rx)| (g.offset, rx, g.y_offset))
        .collect();
    GLYPH_OFFSETS.with(|table| {
        let mut table = table.borrow_mut();
        if let Some(existing) = table.iter_mut().find(|e| {
            e.data_ptr == data_ptr
                && e.data_len == data_len
                && e.sfnt_head == sfnt_head
                && e.glyphs == glyphs
                && e.overrides.as_slice() == overrides
        }) {
            existing.offsets = offsets;
            return;
        }
        if table.len() >= MAX_GLYPH_OFFSET_ENTRIES {
            table.remove(0);
        }
        table.push(GlyphOffsetEntry {
            data_ptr,
            data_len,
            sfnt_head,
            overrides: overrides.to_vec(),
            glyphs,
            offsets,
        });
    });
}

// returns per-glyph (x_offset, y_offset) in font units for an already-shaped face segment
pub(crate) fn lookup_glyph_offsets(
    face: &FontFace,
    glyph_ids: &[u16],
    advances: &[f32],
    overrides: &[Feature],
    rtl: bool,
) -> Option<Vec<(f32, f32)>> {
    if !has_any_glyph_offsets() || glyph_ids.is_empty() {
        return None;
    }
    let data = face.data();
    let data_ptr = data.as_ptr() as usize;
    let data_len = data.len();
    let sfnt_head = head_bytes::<64>(data, 0);
    if let Some(cached) = GLYPH_OFFSETS.with(|table| {
        table.borrow().iter().find_map(|e| {
            (e.data_ptr == data_ptr
                && e.data_len == data_len
                && e.sfnt_head == sfnt_head
                && e.glyphs.as_slice() == glyph_ids
                && e.overrides.as_slice() == overrides)
                .then(|| Rc::clone(&e.offsets))
        })
    }) {
        return Some(
            cached
                .iter()
                .map(|&(lx, rx, y)| (if rtl { rx } else { lx }, y))
                .collect(),
        );
    }
    // fallback if evicted from cache: recompute gpos placement over the already-shaped glyphs
    let primary_script = if rtl {
        ScriptHint::Arabic
    } else {
        ScriptHint::Latin
    };
    let mut plan = build_shaping_plan(face, primary_script, overrides);
    if !plan.gpos_has_placement && !rtl {
        let dev = build_shaping_plan(face, ScriptHint::Devanagari, overrides);
        if dev.gpos_has_placement {
            plan = dev;
        }
    }
    if !plan.gpos_has_placement {
        return None;
    }
    let shaper = Shaper::new(face);
    let meta: Vec<Glyph> = glyph_ids
        .iter()
        .enumerate()
        .map(|(cluster, &id)| Glyph {
            id,
            cluster,
            form: Form::None,
            lig_id: 0,
            lig_comp: 0,
            lig_components: 0,
            indic_cat: IndicCat::Other,
            indic_pos: IndicPos::Start,
            indic_mask: 0,
        })
        .collect();
    let mut shaped: Vec<ShapedGlyph> = glyph_ids
        .iter()
        .zip(advances.iter())
        .enumerate()
        .map(|(cluster, (&glyph, &advance))| ShapedGlyph {
            glyph,
            advance,
            offset: 0.0,
            y_offset: 0.0,
            cluster,
        })
        .collect();
    let rtl_x = shaper.apply_gpos(&mut shaped, &meta, &plan, None);
    let any = shaped
        .iter()
        .zip(rtl_x.iter())
        .any(|(g, &rx)| g.offset != 0.0 || rx != 0.0 || g.y_offset != 0.0);
    if !any {
        return None;
    }
    cache_glyph_offsets(data, overrides, &shaped, &rtl_x);
    Some(
        shaped
            .iter()
            .zip(rtl_x.iter())
            .map(|(g, &rx)| (if rtl { rx } else { g.offset }, g.y_offset))
            .collect(),
    )
}

pub(crate) struct Shaper<'a> {
    face: &'a FontFace,
    data: &'a [u8],
    // how many glyphs multiple substitutions may still add to the run
    room: Cell<usize>,
    // how many lookups contexts may still apply inside it
    nested: Cell<usize>,
}

// the most a font may grow a run and work on it, by its characters and at least, as harfbuzz
// holds it
const GROWTH: (usize, usize) = (64, 16_384);
const NESTED_LOOKUPS: (usize, usize) = (1024, 16_384);

const MAX_SHAPED_GLYPHS: usize = 4096;

// true when latin shaping with default features makes no substitutions or positioning edits
// on printable ascii glyphs, letting callers sum cached advance units directly
pub(crate) fn ascii_plain(face: &FontFace, ascii_glyphs: &[u16; 128]) -> bool {
    let plan = build_shaping_plan(face, ScriptHint::Latin, &[]);
    if plan.indic.is_some() || plan.legacy_kern.is_some() {
        return false;
    }
    if plan.gsub_lookups.is_empty() && plan.gpos_lookups.is_empty() {
        return true;
    }
    let data = face.data();
    let mut low_mask = 0_u128;
    let mut high_min = u16::MAX;
    let mut high_max = 0_u16;
    let mut has_marks = false;
    for &id in &ascii_glyphs[0x20..=0x7E] {
        if id == 0 {
            continue;
        }
        if id < 128 {
            low_mask |= 1_u128 << id;
            if plan.gdef.low_classes[usize::from(id)] == 3 {
                has_marks = true;
            }
        } else {
            high_min = high_min.min(id);
            high_max = high_max.max(id);
            if plan.gdef.glyph_class(data, id) == 3 {
                has_marks = true;
            }
        }
    }
    let set = RunGlyphSet {
        low_mask,
        high_min,
        high_max,
        has_marks,
    };
    plan.gsub_lookups
        .iter()
        .all(|lookup| !lookup.filter.may_overlap(set))
        && plan
            .gpos_lookups
            .iter()
            .all(|lookup| !lookup.filter.may_overlap(set))
}

impl<'a> Shaper<'a> {
    pub(crate) fn new(face: &'a FontFace) -> Self {
        Self {
            face,
            data: face.data(),
            room: Cell::new(GROWTH.1),
            nested: Cell::new(NESTED_LOOKUPS.1),
        }
    }

    // shapes characters in logical order with the default features set by the overrides in
    // order, zero turning one off and higher values picking alternates; the glyphs come back in
    // logical order too
    pub(crate) fn shape(&self, characters: &[char], overrides: &[Feature]) -> Vec<ShapedGlyph> {
        let most = |(each, least): (usize, usize)| (characters.len() * each).max(least);
        self.room.set(most(GROWTH));
        self.nested.set(most(NESTED_LOOKUPS));
        let ascii = characters
            .iter()
            .any(|c| c.is_ascii())
            .then(|| self.face.ascii_metrics());
        let mut glyphs = characters
            .iter()
            .enumerate()
            .map(|(cluster, &character)| Glyph {
                id: match ascii {
                    Some(metrics) if character.is_ascii() => metrics.glyphs[character as usize],
                    _ => self.face.glyph_for(character),
                },
                cluster,
                form: Form::None,
                lig_id: 0,
                lig_comp: 0,
                lig_components: 0,
                indic_cat: IndicCat::Other,
                indic_pos: IndicPos::Start,
                indic_mask: 0,
            })
            .collect::<Vec<_>>();
        let (script, arabic) = ScriptHint::detect(characters);
        if arabic {
            assign_forms(characters, &mut glyphs);
        }
        let plan = build_shaping_plan(self.face, script, overrides);
        let mut next_lig_id = 1_u16;
        let run_set = if let Some(indic) = &plan.indic {
            if let Some(gsub) = plan.gsub {
                self.shape_indic(
                    gsub,
                    &plan.gdef,
                    indic,
                    characters,
                    &mut glyphs,
                    &mut next_lig_id,
                );
            } else {
                reorder_indic_plain(characters, &mut glyphs);
            }
            Some(RunGlyphSet::from_glyphs(self.data, &plan.gdef, &glyphs))
        } else {
            let mut run_set = if plan.gsub.is_some() && !plan.gsub_lookups.is_empty() {
                Some(RunGlyphSet::from_glyphs(self.data, &plan.gdef, &glyphs))
            } else {
                None
            };
            if let Some(gsub) = plan.gsub {
                for lookup in &plan.gsub_lookups {
                    let current_set = run_set.expect("initialized when gsub lookups present");
                    if !lookup.filter.may_overlap(current_set) {
                        continue;
                    }
                    if self.substitute_cached(
                        gsub,
                        &plan.gdef,
                        lookup,
                        current_set,
                        0,
                        &mut glyphs,
                        &mut next_lig_id,
                    ) {
                        run_set = Some(RunGlyphSet::from_glyphs(self.data, &plan.gdef, &glyphs));
                    }
                    if glyphs.len() > MAX_SHAPED_GLYPHS {
                        break;
                    }
                }
            }
            run_set
        };
        let mut shaped = glyphs
            .iter()
            .map(|glyph| {
                let advance = if let Some(metrics) = ascii
                    && let Some(&ch) = characters.get(glyph.cluster)
                    && ch.is_ascii()
                    && glyph.id == metrics.glyphs[ch as usize]
                {
                    metrics.advances[ch as usize]
                } else {
                    self.face.advance_units(glyph.id)
                };
                ShapedGlyph {
                    glyph: glyph.id,
                    advance,
                    offset: 0.0,
                    y_offset: 0.0,
                    cluster: glyph.cluster,
                }
            })
            .collect::<Vec<_>>();
        let rtl_x = self.apply_gpos(&mut shaped, &glyphs, &plan, run_set);
        if plan.gpos_has_placement
            && shaped
                .iter()
                .zip(rtl_x.iter())
                .any(|(g, &rx)| g.offset != 0.0 || rx != 0.0 || g.y_offset != 0.0)
        {
            cache_glyph_offsets(self.data, overrides, &shaped, &rtl_x);
        }
        shaped
    }

    #[allow(clippy::too_many_arguments)]
    fn substitute_cached(
        &self,
        gsub: usize,
        gdef: &CachedGdef,
        lookup: &CachedGsubLookup,
        run_set: RunGlyphSet,
        required_mask: u16,
        glyphs: &mut Vec<Glyph>,
        next_lig_id: &mut u16,
    ) -> bool {
        let can_skip =
            (lookup.flag & 0x0006 != 0) || (run_set.has_marks && lookup.flag & 0xFF18 != 0);
        let mut mutated = false;
        let mut index = 0;
        while index < glyphs.len() {
            let g = glyphs[index].id;
            if !lookup.filter.may_contain(g)
                || (required_mask != 0 && glyphs[index].indic_mask & required_mask == 0)
                || lookup
                    .wanted_form
                    .is_some_and(|form| glyphs[index].form != form)
                || (can_skip && gdef.skipped(self.data, lookup.flag, lookup.mark_filter_set, g))
            {
                index += 1;
                continue;
            }
            let mut applied = false;
            for sub in &lookup.subtables {
                if !sub.filter.may_contain(g) {
                    continue;
                }
                if let Some(advance) = self.apply_substitution(
                    gsub,
                    gdef,
                    (
                        lookup.kind,
                        lookup.flag,
                        lookup.mark_filter_set,
                        lookup.value,
                    ),
                    can_skip,
                    required_mask,
                    sub.offset,
                    glyphs,
                    index,
                    next_lig_id,
                ) {
                    index += advance;
                    applied = true;
                    mutated = true;
                    break;
                }
            }
            if !applied {
                index += 1;
            }
        }
        mutated
    }

    // applies one substitution subtable of a lookup's kind and flag, for a feature value, at a
    // position; returns how far to move on
    #[allow(clippy::too_many_arguments)]
    fn apply_substitution(
        &self,
        gsub: usize,
        gdef: &CachedGdef,
        (kind, flag, mark_filter_set, value): (u16, u16, Option<u16>, u32),
        can_skip: bool,
        required_mask: u16,
        subtable: usize,
        glyphs: &mut Vec<Glyph>,
        index: usize,
        next_lig_id: &mut u16,
    ) -> Option<usize> {
        let data = self.data;
        let glyph = glyphs[index].id;
        match kind {
            1 => {
                let covered = coverage(
                    data,
                    subtable + usize::from(u16_at(data, subtable + 2)?),
                    glyph,
                )?;
                glyphs[index].id = match u16_at(data, subtable)? {
                    1 => (glyph as i32 + i32::from(i16_at(data, subtable + 4)?)) as u16,
                    2 => u16_at(data, subtable + 6 + covered * 2)?,
                    _ => return None,
                };
                Some(1)
            }
            2 => {
                let covered = coverage(
                    data,
                    subtable + usize::from(u16_at(data, subtable + 2)?),
                    glyph,
                )?;
                let sequence = subtable + usize::from(u16_at(data, subtable + 6 + covered * 2)?);
                let count = usize::from(u16_at(data, sequence)?);
                self.room
                    .set(self.room.get().checked_sub(count.saturating_sub(1))?);
                let orig = glyphs[index];
                let replacement = (0..count)
                    .map(|position| {
                        u16_at(data, sequence + 2 + position * 2).map(|id| Glyph {
                            id,
                            cluster: orig.cluster,
                            form: orig.form,
                            lig_id: 0,
                            lig_comp: 0,
                            lig_components: 0,
                            indic_cat: orig.indic_cat,
                            indic_pos: orig.indic_pos,
                            indic_mask: orig.indic_mask,
                        })
                    })
                    .collect::<Option<Vec<_>>>()?;
                let length = replacement.len();
                glyphs.splice(index..=index, replacement);
                Some(length.max(1))
            }
            // the value picks an alternate from one, as harfbuzz does, and out of range picks none
            3 => {
                let covered = coverage(
                    data,
                    subtable + usize::from(u16_at(data, subtable + 2)?),
                    glyph,
                )?;
                let set = subtable + usize::from(u16_at(data, subtable + 6 + covered * 2)?);
                let count = u32::from(u16_at(data, set)?);
                if value == 0 || value > count {
                    return None;
                }
                glyphs[index].id = u16_at(data, set + 2 * value as usize)?;
                Some(1)
            }
            4 => {
                let covered = coverage(
                    data,
                    subtable + usize::from(u16_at(data, subtable + 2)?),
                    glyph,
                )?;
                let set = subtable + usize::from(u16_at(data, subtable + 6 + covered * 2)?);
                let count = usize::from(u16_at(data, set)?);
                let mut stack_pos = [0_usize; 8];
                for ligature in 0..count {
                    let table = set + usize::from(u16_at(data, set + 2 + ligature * 2)?);
                    let components = usize::from(u16_at(data, table + 2)?);
                    if components == 0 || index + components > glyphs.len() {
                        continue;
                    }
                    let mut heap_pos: Option<Vec<usize>> = None;
                    stack_pos[0] = index;
                    let mut pos_len = 1;
                    let mut next = index + 1;
                    let mut matched = true;
                    for component in 1..components {
                        if can_skip {
                            while next < glyphs.len()
                                && gdef.skipped(data, flag, mark_filter_set, glyphs[next].id)
                            {
                                next += 1;
                            }
                        }
                        if next >= glyphs.len()
                            || (required_mask != 0 && glyphs[next].indic_mask & required_mask == 0)
                            || Some(glyphs[next].id) != u16_at(data, table + 2 + component * 2)
                        {
                            matched = false;
                            break;
                        }
                        if let Some(vec) = &mut heap_pos {
                            vec.push(next);
                        } else if pos_len < stack_pos.len() {
                            stack_pos[pos_len] = next;
                            pos_len += 1;
                        } else {
                            let mut vec = Vec::with_capacity(components);
                            vec.extend_from_slice(&stack_pos);
                            vec.push(next);
                            heap_pos = Some(vec);
                        }
                        next += 1;
                    }
                    if matched {
                        let positions = heap_pos.as_deref().unwrap_or(&stack_pos[..pos_len]);
                        let lig_id = *next_lig_id;
                        *next_lig_id = next_lig_id.wrapping_add(1).max(1);
                        glyphs[index].id = u16_at(data, table)?;
                        glyphs[index].lig_id = lig_id;
                        glyphs[index].lig_comp = 0;
                        glyphs[index].lig_components = components as u16;
                        // tag interleaved marks with the component they followed for marktoligature
                        for comp_idx in 0..positions.len() {
                            let start = positions[comp_idx] + 1;
                            let end = if comp_idx + 1 < positions.len() {
                                positions[comp_idx + 1]
                            } else {
                                let mut tail = start;
                                while tail < glyphs.len() && gdef.is_mark(data, glyphs[tail].id) {
                                    tail += 1;
                                }
                                tail
                            };
                            for mark in &mut glyphs[start..end] {
                                mark.lig_id = lig_id;
                                mark.lig_comp = comp_idx as u16;
                            }
                        }
                        for &position in positions.iter().skip(1).rev() {
                            glyphs.remove(position);
                        }
                        return Some(1);
                    }
                }
                None
            }
            5 => self.context_subst(
                gsub,
                gdef,
                (flag, mark_filter_set, value),
                can_skip,
                required_mask,
                subtable,
                glyphs,
                index,
                next_lig_id,
            ),
            6 => self.chained_context(
                gsub,
                gdef,
                (flag, mark_filter_set, value),
                can_skip,
                required_mask,
                subtable,
                glyphs,
                index,
                next_lig_id,
            ),
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_input_positions(
        &self,
        gdef: &CachedGdef,
        flag: u16,
        mark_filter_set: Option<u16>,
        can_skip: bool,
        required_mask: u16,
        glyphs: &[Glyph],
        index: usize,
        count: usize,
    ) -> Option<Vec<usize>> {
        if count == 0 || index >= glyphs.len() {
            return None;
        }
        let mut positions = Vec::with_capacity(count);
        positions.push(index);
        let mut cur = index + 1;
        for _ in 1..count {
            if can_skip {
                while cur < glyphs.len()
                    && gdef.skipped(self.data, flag, mark_filter_set, glyphs[cur].id)
                {
                    cur += 1;
                }
            }
            if cur >= glyphs.len()
                || (required_mask != 0 && glyphs[cur].indic_mask & required_mask == 0)
            {
                return None;
            }
            positions.push(cur);
            cur += 1;
        }
        Some(positions)
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_backtrack_positions(
        &self,
        gdef: &CachedGdef,
        flag: u16,
        mark_filter_set: Option<u16>,
        can_skip: bool,
        glyphs: &[Glyph],
        index: usize,
        count: usize,
    ) -> Option<Vec<usize>> {
        let mut positions = Vec::with_capacity(count);
        let mut cur = index;
        for _ in 0..count {
            if cur == 0 {
                return None;
            }
            cur -= 1;
            if can_skip {
                while gdef.skipped(self.data, flag, mark_filter_set, glyphs[cur].id) {
                    if cur == 0 {
                        return None;
                    }
                    cur -= 1;
                }
            }
            positions.push(cur);
        }
        Some(positions)
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_lookahead_positions(
        &self,
        gdef: &CachedGdef,
        flag: u16,
        mark_filter_set: Option<u16>,
        can_skip: bool,
        glyphs: &[Glyph],
        after: usize,
        count: usize,
    ) -> Option<Vec<usize>> {
        let mut positions = Vec::with_capacity(count);
        let mut cur = after + 1;
        for _ in 0..count {
            if can_skip {
                while cur < glyphs.len()
                    && gdef.skipped(self.data, flag, mark_filter_set, glyphs[cur].id)
                {
                    cur += 1;
                }
            }
            if cur >= glyphs.len() {
                return None;
            }
            positions.push(cur);
            cur += 1;
        }
        Some(positions)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_seq_lookups(
        &self,
        gsub: usize,
        gdef: &CachedGdef,
        value: u32,
        records_at: usize,
        record_count: usize,
        mut input_positions: Vec<usize>,
        glyphs: &mut Vec<Glyph>,
        next_lig_id: &mut u16,
    ) -> usize {
        let data = self.data;
        let start = input_positions[0];
        let mut end = *input_positions.last().unwrap_or(&start) + 1;
        for record in 0..record_count {
            let Some(seq_idx) = u16_at(data, records_at + record * 4).map(usize::from) else {
                break;
            };
            let Some(lookup) = u16_at(data, records_at + 2 + record * 4) else {
                break;
            };
            let Some(&target_pos) = input_positions.get(seq_idx) else {
                continue;
            };
            if target_pos >= glyphs.len() {
                continue;
            }
            let Some(left) = self.nested.get().checked_sub(1) else {
                break;
            };
            self.nested.set(left);
            if let Some((kind, flag, mark_filter_set, subtables)) =
                lookup_table_info(data, gsub, lookup, 7)
            {
                // nested contexts are not followed further
                if matches!(kind, 5 | 6) {
                    continue;
                }
                let before_len = glyphs.len();
                for nested in subtables {
                    if self
                        .apply_substitution(
                            gsub,
                            gdef,
                            (kind, flag, mark_filter_set, value),
                            flag & 0xFF1E != 0,
                            0,
                            nested,
                            glyphs,
                            target_pos,
                            next_lig_id,
                        )
                        .is_some()
                    {
                        let delta = glyphs.len() as isize - before_len as isize;
                        if delta != 0 {
                            for pos in &mut input_positions {
                                if *pos > target_pos {
                                    *pos = (*pos as isize + delta).max(0) as usize;
                                }
                            }
                            end = (end as isize + delta).max(start as isize + 1) as usize;
                        }
                        break;
                    }
                }
            }
        }
        end.saturating_sub(start).max(1)
    }

    // contextual substitution (gsub type 5): formats 1 (glyph), 2 (class), and 3 (coverage)
    #[allow(clippy::too_many_arguments)]
    fn context_subst(
        &self,
        gsub: usize,
        gdef: &CachedGdef,
        (flag, mark_filter_set, value): (u16, Option<u16>, u32),
        can_skip: bool,
        required_mask: u16,
        subtable: usize,
        glyphs: &mut Vec<Glyph>,
        index: usize,
        next_lig_id: &mut u16,
    ) -> Option<usize> {
        let data = self.data;
        let glyph = glyphs[index].id;
        match u16_at(data, subtable)? {
            1 => {
                let cov_idx = coverage(
                    data,
                    subtable + usize::from(u16_at(data, subtable + 2)?),
                    glyph,
                )?;
                let set_count = usize::from(u16_at(data, subtable + 4)?);
                if cov_idx >= set_count {
                    return None;
                }
                let set_off = u16_at(data, subtable + 6 + cov_idx * 2)?;
                if set_off == 0 {
                    return None;
                }
                let set = subtable + usize::from(set_off);
                let rule_count = usize::from(u16_at(data, set)?);
                for r in 0..rule_count {
                    let rule = set + usize::from(u16_at(data, set + 2 + r * 2)?);
                    let glyph_count = usize::from(u16_at(data, rule)?);
                    let seq_count = usize::from(u16_at(data, rule + 2)?);
                    let Some(input_pos) = self.collect_input_positions(
                        gdef,
                        flag,
                        mark_filter_set,
                        can_skip,
                        required_mask,
                        glyphs,
                        index,
                        glyph_count,
                    ) else {
                        continue;
                    };
                    let matched = (1..glyph_count).all(|i| {
                        u16_at(data, rule + 4 + (i - 1) * 2) == Some(glyphs[input_pos[i]].id)
                    });
                    if matched {
                        let records_at = rule + 4 + (glyph_count - 1) * 2;
                        return Some(self.apply_seq_lookups(
                            gsub,
                            gdef,
                            value,
                            records_at,
                            seq_count,
                            input_pos,
                            glyphs,
                            next_lig_id,
                        ));
                    }
                }
                None
            }
            2 => {
                coverage(
                    data,
                    subtable + usize::from(u16_at(data, subtable + 2)?),
                    glyph,
                )?;
                let class_def = subtable + usize::from(u16_at(data, subtable + 4)?);
                let set_count = usize::from(u16_at(data, subtable + 6)?);
                let first_class = usize::from(class_of(data, class_def, glyph));
                if first_class >= set_count {
                    return None;
                }
                let set_off = u16_at(data, subtable + 8 + first_class * 2)?;
                if set_off == 0 {
                    return None;
                }
                let set = subtable + usize::from(set_off);
                let rule_count = usize::from(u16_at(data, set)?);
                for r in 0..rule_count {
                    let rule = set + usize::from(u16_at(data, set + 2 + r * 2)?);
                    let glyph_count = usize::from(u16_at(data, rule)?);
                    let seq_count = usize::from(u16_at(data, rule + 2)?);
                    let Some(input_pos) = self.collect_input_positions(
                        gdef,
                        flag,
                        mark_filter_set,
                        can_skip,
                        required_mask,
                        glyphs,
                        index,
                        glyph_count,
                    ) else {
                        continue;
                    };
                    let matched = (1..glyph_count).all(|i| {
                        u16_at(data, rule + 4 + (i - 1) * 2)
                            == Some(class_of(data, class_def, glyphs[input_pos[i]].id))
                    });
                    if matched {
                        let records_at = rule + 4 + (glyph_count - 1) * 2;
                        return Some(self.apply_seq_lookups(
                            gsub,
                            gdef,
                            value,
                            records_at,
                            seq_count,
                            input_pos,
                            glyphs,
                            next_lig_id,
                        ));
                    }
                }
                None
            }
            3 => {
                let glyph_count = usize::from(u16_at(data, subtable + 2)?);
                let seq_count = usize::from(u16_at(data, subtable + 4)?);
                let input_pos = self.collect_input_positions(
                    gdef,
                    flag,
                    mark_filter_set,
                    can_skip,
                    required_mask,
                    glyphs,
                    index,
                    glyph_count,
                )?;
                let matched = (0..glyph_count).all(|i| {
                    u16_at(data, subtable + 6 + i * 2).is_some_and(|off| {
                        coverage(data, subtable + usize::from(off), glyphs[input_pos[i]].id)
                            .is_some()
                    })
                });
                if !matched {
                    return None;
                }
                let records_at = subtable + 6 + glyph_count * 2;
                Some(self.apply_seq_lookups(
                    gsub,
                    gdef,
                    value,
                    records_at,
                    seq_count,
                    input_pos,
                    glyphs,
                    next_lig_id,
                ))
            }
            _ => None,
        }
    }

    // chained contextual substitution (gsub type 6): formats 1 (glyph), 2 (class), and 3 (coverage)
    #[allow(clippy::too_many_arguments)]
    fn chained_context(
        &self,
        gsub: usize,
        gdef: &CachedGdef,
        (flag, mark_filter_set, value): (u16, Option<u16>, u32),
        can_skip: bool,
        required_mask: u16,
        subtable: usize,
        glyphs: &mut Vec<Glyph>,
        index: usize,
        next_lig_id: &mut u16,
    ) -> Option<usize> {
        let data = self.data;
        let glyph = glyphs[index].id;
        match u16_at(data, subtable)? {
            1 => {
                let cov_idx = coverage(
                    data,
                    subtable + usize::from(u16_at(data, subtable + 2)?),
                    glyph,
                )?;
                let set_count = usize::from(u16_at(data, subtable + 4)?);
                if cov_idx >= set_count {
                    return None;
                }
                let set_off = u16_at(data, subtable + 6 + cov_idx * 2)?;
                if set_off == 0 {
                    return None;
                }
                let set = subtable + usize::from(set_off);
                let rule_count = usize::from(u16_at(data, set)?);
                for r in 0..rule_count {
                    let rule = set + usize::from(u16_at(data, set + 2 + r * 2)?);
                    let mut at = rule;
                    let bt_count = usize::from(u16_at(data, at)?);
                    let bt_at = at + 2;
                    at = bt_at.checked_add(bt_count * 2)?;
                    let in_count = usize::from(u16_at(data, at)?);
                    let in_at = at + 2;
                    at = in_at.checked_add(in_count.saturating_sub(1) * 2)?;
                    let la_count = usize::from(u16_at(data, at)?);
                    let la_at = at + 2;
                    at = la_at.checked_add(la_count * 2)?;
                    let seq_count = usize::from(u16_at(data, at)?);
                    let records_at = at + 2;
                    let (Some(in_pos), Some(bt_pos)) = (
                        self.collect_input_positions(
                            gdef,
                            flag,
                            mark_filter_set,
                            can_skip,
                            required_mask,
                            glyphs,
                            index,
                            in_count,
                        ),
                        self.collect_backtrack_positions(
                            gdef,
                            flag,
                            mark_filter_set,
                            can_skip,
                            glyphs,
                            index,
                            bt_count,
                        ),
                    ) else {
                        continue;
                    };
                    let Some(la_pos) = self.collect_lookahead_positions(
                        gdef,
                        flag,
                        mark_filter_set,
                        can_skip,
                        glyphs,
                        *in_pos.last()?,
                        la_count,
                    ) else {
                        continue;
                    };
                    let ok = (1..in_count)
                        .all(|i| u16_at(data, in_at + (i - 1) * 2) == Some(glyphs[in_pos[i]].id))
                        && (0..bt_count)
                            .all(|i| u16_at(data, bt_at + i * 2) == Some(glyphs[bt_pos[i]].id))
                        && (0..la_count)
                            .all(|i| u16_at(data, la_at + i * 2) == Some(glyphs[la_pos[i]].id));
                    if ok {
                        return Some(self.apply_seq_lookups(
                            gsub,
                            gdef,
                            value,
                            records_at,
                            seq_count,
                            in_pos,
                            glyphs,
                            next_lig_id,
                        ));
                    }
                }
                None
            }
            2 => {
                coverage(
                    data,
                    subtable + usize::from(u16_at(data, subtable + 2)?),
                    glyph,
                )?;
                let bt_class_def = subtable + usize::from(u16_at(data, subtable + 4)?);
                let in_class_def = subtable + usize::from(u16_at(data, subtable + 6)?);
                let la_class_def = subtable + usize::from(u16_at(data, subtable + 8)?);
                let set_count = usize::from(u16_at(data, subtable + 10)?);
                let first_class = usize::from(class_of(data, in_class_def, glyph));
                if first_class >= set_count {
                    return None;
                }
                let set_off = u16_at(data, subtable + 12 + first_class * 2)?;
                if set_off == 0 {
                    return None;
                }
                let set = subtable + usize::from(set_off);
                let rule_count = usize::from(u16_at(data, set)?);
                for r in 0..rule_count {
                    let rule = set + usize::from(u16_at(data, set + 2 + r * 2)?);
                    let mut at = rule;
                    let bt_count = usize::from(u16_at(data, at)?);
                    let bt_at = at + 2;
                    at = bt_at.checked_add(bt_count * 2)?;
                    let in_count = usize::from(u16_at(data, at)?);
                    let in_at = at + 2;
                    at = in_at.checked_add(in_count.saturating_sub(1) * 2)?;
                    let la_count = usize::from(u16_at(data, at)?);
                    let la_at = at + 2;
                    at = la_at.checked_add(la_count * 2)?;
                    let seq_count = usize::from(u16_at(data, at)?);
                    let records_at = at + 2;
                    let (Some(in_pos), Some(bt_pos)) = (
                        self.collect_input_positions(
                            gdef,
                            flag,
                            mark_filter_set,
                            can_skip,
                            required_mask,
                            glyphs,
                            index,
                            in_count,
                        ),
                        self.collect_backtrack_positions(
                            gdef,
                            flag,
                            mark_filter_set,
                            can_skip,
                            glyphs,
                            index,
                            bt_count,
                        ),
                    ) else {
                        continue;
                    };
                    let Some(la_pos) = self.collect_lookahead_positions(
                        gdef,
                        flag,
                        mark_filter_set,
                        can_skip,
                        glyphs,
                        *in_pos.last()?,
                        la_count,
                    ) else {
                        continue;
                    };
                    let ok = (1..in_count).all(|i| {
                        u16_at(data, in_at + (i - 1) * 2)
                            == Some(class_of(data, in_class_def, glyphs[in_pos[i]].id))
                    }) && (0..bt_count).all(|i| {
                        u16_at(data, bt_at + i * 2)
                            == Some(class_of(data, bt_class_def, glyphs[bt_pos[i]].id))
                    }) && (0..la_count).all(|i| {
                        u16_at(data, la_at + i * 2)
                            == Some(class_of(data, la_class_def, glyphs[la_pos[i]].id))
                    });
                    if ok {
                        return Some(self.apply_seq_lookups(
                            gsub,
                            gdef,
                            value,
                            records_at,
                            seq_count,
                            in_pos,
                            glyphs,
                            next_lig_id,
                        ));
                    }
                }
                None
            }
            3 => {
                let mut at = subtable + 2;
                let mut read_range = || -> Option<(usize, usize)> {
                    let count = usize::from(u16_at(data, at)?);
                    let offsets = at + 2;
                    let next = offsets.checked_add(count * 2)?;
                    if next > data.len() {
                        return None;
                    }
                    at = next;
                    Some((offsets, count))
                };
                let (backtrack_at, backtrack_len) = read_range()?;
                let (input_at, input_len) = read_range()?;
                let (lookahead_at, lookahead_len) = read_range()?;
                let in_pos = self.collect_input_positions(
                    gdef,
                    flag,
                    mark_filter_set,
                    can_skip,
                    required_mask,
                    glyphs,
                    index,
                    input_len,
                )?;
                let bt_pos = self.collect_backtrack_positions(
                    gdef,
                    flag,
                    mark_filter_set,
                    can_skip,
                    glyphs,
                    index,
                    backtrack_len,
                )?;
                let la_pos = self.collect_lookahead_positions(
                    gdef,
                    flag,
                    mark_filter_set,
                    can_skip,
                    glyphs,
                    *in_pos.last()?,
                    lookahead_len,
                )?;
                let matches = |offsets: usize, offset: usize, position: usize| {
                    u16_at(data, offsets + offset * 2).is_some_and(|table| {
                        coverage(data, subtable + usize::from(table), glyphs[position].id).is_some()
                    })
                };
                if !(0..input_len).all(|offset| matches(input_at, offset, in_pos[offset]))
                    || !(0..backtrack_len)
                        .all(|offset| matches(backtrack_at, offset, bt_pos[offset]))
                    || !(0..lookahead_len)
                        .all(|offset| matches(lookahead_at, offset, la_pos[offset]))
                {
                    return None;
                }
                let seq_count = usize::from(u16_at(data, at)?);
                Some(self.apply_seq_lookups(
                    gsub,
                    gdef,
                    value,
                    at + 2,
                    seq_count,
                    in_pos,
                    glyphs,
                    next_lig_id,
                ))
            }
            _ => None,
        }
    }

    // checks whether any lookup in a feature stage matches an exact glyph sequence
    fn would_substitute(&self, lookups: &[CachedGsubLookup], seq: &[u16]) -> bool {
        if seq.is_empty() || lookups.is_empty() {
            return false;
        }
        let first = seq[0];
        let data = self.data;
        for lookup in lookups {
            if !lookup.filter.may_contain(first) {
                continue;
            }
            for sub in &lookup.subtables {
                if !sub.filter.may_contain(first) {
                    continue;
                }
                let subtable = sub.offset;
                match (lookup.kind, seq.len()) {
                    (1, 1) => {
                        if u16_at(data, subtable + 2)
                            .and_then(|off| coverage(data, subtable + usize::from(off), first))
                            .is_some()
                        {
                            return true;
                        }
                    }
                    (4, len) if len >= 2 => {
                        let Some(cov_idx) = u16_at(data, subtable + 2)
                            .and_then(|off| coverage(data, subtable + usize::from(off), first))
                        else {
                            continue;
                        };
                        let Some(set_off) = u16_at(data, subtable + 6 + cov_idx * 2) else {
                            continue;
                        };
                        let set = subtable + usize::from(set_off);
                        let Some(count) = u16_at(data, set).map(usize::from) else {
                            continue;
                        };
                        for lig in 0..count {
                            let Some(lig_off) = u16_at(data, set + 2 + lig * 2) else {
                                continue;
                            };
                            let table = set + usize::from(lig_off);
                            let Some(comp_count) = u16_at(data, table + 2).map(usize::from) else {
                                continue;
                            };
                            if comp_count == len
                                && (1..len).all(|c| u16_at(data, table + 2 + c * 2) == Some(seq[c]))
                            {
                                return true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        false
    }

    fn apply_lookup_list(
        &self,
        gsub: usize,
        gdef: &CachedGdef,
        lookups: &[CachedGsubLookup],
        required_mask: u16,
        glyphs: &mut Vec<Glyph>,
        next_lig_id: &mut u16,
    ) -> bool {
        if lookups.is_empty() || glyphs.is_empty() {
            return false;
        }
        let mut any = false;
        let mut run_set = RunGlyphSet::from_glyphs(self.data, gdef, glyphs);
        for lookup in lookups {
            if !lookup.filter.may_overlap(run_set) {
                continue;
            }
            if self.substitute_cached(
                gsub,
                gdef,
                lookup,
                run_set,
                required_mask,
                glyphs,
                next_lig_id,
            ) {
                any = true;
                run_set = RunGlyphSet::from_glyphs(self.data, gdef, glyphs);
            }
            if glyphs.len() > MAX_SHAPED_GLYPHS {
                break;
            }
        }
        any
    }

    // opentype indic syllable reordering and staged gsub pipeline (dev2/deva and sibling scripts)
    fn shape_indic(
        &self,
        gsub: usize,
        gdef: &CachedGdef,
        indic: &IndicPlan,
        characters: &[char],
        glyphs: &mut Vec<Glyph>,
        next_lig_id: &mut u16,
    ) {
        classify_indic_glyphs(characters, glyphs);
        // stage 1: locl, ccmp, nukt, akhn run before syllable base selection
        self.apply_lookup_list(gsub, gdef, &indic.pre_reorder, 0, glyphs, next_lig_id);

        let syllables = segment_indic_syllables(glyphs);
        let mut out: Vec<Glyph> = Vec::with_capacity(glyphs.len());
        for (start, end, is_syllable) in syllables {
            if !is_syllable {
                out.extend_from_slice(&glyphs[start..end]);
                continue;
            }
            let mut syl: Vec<Glyph> = glyphs[start..end].to_vec();
            let syl_cluster = syl.iter().map(|g| g.cluster).min().unwrap_or(0);

            // detect leading ra + halant reph candidate when followed by another consonant
            let mut limit = 0;
            let has_reph_candidate = syl.len() >= 3
                && syl[0].indic_cat == IndicCat::Ra
                && syl[1].indic_cat == IndicCat::Halant
                && !matches!(syl[2].indic_cat, IndicCat::Zwj | IndicCat::Zwnj)
                && syl[2..]
                    .iter()
                    .any(|g| matches!(g.indic_cat, IndicCat::Consonant | IndicCat::Ra))
                && (self.would_substitute(&indic.rphf, &[syl[0].id, syl[1].id])
                    || indic
                        .rphf
                        .iter()
                        .any(|l| matches!(l.kind, 5 | 6) && l.filter.may_contain(syl[0].id)));
            if has_reph_candidate {
                syl[0].indic_pos = IndicPos::RaToBecomeReph;
                syl[1].indic_pos = IndicPos::RaToBecomeReph;
                syl[0].indic_mask |= MASK_RPHF;
                syl[1].indic_mask |= MASK_RPHF;
                limit = 2;
            }

            // locate base consonant right-to-left, skipping below-base/post-base/pre-base forms
            let mut base = None;
            let mut i = syl.len();
            while i > limit {
                i -= 1;
                if !matches!(syl[i].indic_cat, IndicCat::Consonant | IndicCat::Ra) {
                    continue;
                }
                let prev_halant = i > limit && syl[i - 1].indic_cat == IndicCat::Halant;
                if prev_halant && base.is_none() {
                    let h_id = syl[i - 1].id;
                    let c_id = syl[i].id;
                    let pair = if indic.is_v2 {
                        [h_id, c_id]
                    } else {
                        [c_id, h_id]
                    };
                    let has_prev_cons = i >= limit + 2
                        && matches!(syl[i - 2].indic_cat, IndicCat::Consonant | IndicCat::Ra);
                    let is_rkrf = has_prev_cons
                        && syl[i].indic_cat == IndicCat::Ra
                        && (self.would_substitute(&indic.rkrf, &[syl[i - 2].id, h_id, c_id])
                            || !indic.vatu.is_empty());
                    let is_blwf = self.would_substitute(&indic.blwf, &pair)
                        || (syl[i].indic_cat == IndicCat::Ra && !indic.blwf.is_empty());
                    let is_pstf = self.would_substitute(&indic.pstf, &pair);
                    let is_pref = self.would_substitute(&indic.pref, &pair);
                    if is_blwf || is_pstf || is_pref || is_rkrf {
                        let (pos, mask) = if is_pstf {
                            (IndicPos::PostC, MASK_PSTF)
                        } else if is_pref {
                            (IndicPos::BelowC, MASK_PREF)
                        } else {
                            (IndicPos::BelowC, MASK_BLWF)
                        };
                        syl[i - 1].indic_pos = pos;
                        syl[i].indic_pos = pos;
                        syl[i - 1].indic_mask |= mask;
                        syl[i].indic_mask |= mask;
                        continue;
                    }
                }
                if base.is_none() {
                    base = Some(i);
                    break;
                }
            }
            if base.is_none() {
                base = (limit..syl.len()).find(|&idx| {
                    matches!(
                        syl[idx].indic_cat,
                        IndicCat::Consonant | IndicCat::Ra | IndicCat::Vowel
                    )
                });
            }

            if let Some(base_idx) = base {
                syl[base_idx].indic_pos = IndicPos::BaseC;
                // consonants before base take half forms unless blocked by zwnj
                let mut k = limit;
                while k < base_idx {
                    let is_c = matches!(syl[k].indic_cat, IndicCat::Consonant | IndicCat::Ra);
                    if is_c {
                        let mut end_c = k + 1;
                        if end_c < base_idx && syl[end_c].indic_cat == IndicCat::Nukta {
                            end_c += 1;
                        }
                        if end_c < base_idx && syl[end_c].indic_cat == IndicCat::Halant {
                            let blocked_zwnj =
                                end_c + 1 < syl.len() && syl[end_c + 1].indic_cat == IndicCat::Zwnj;
                            for g in &mut syl[k..=end_c] {
                                g.indic_pos = IndicPos::PreC;
                                if !blocked_zwnj {
                                    g.indic_mask |= MASK_HALF;
                                }
                            }
                            k = end_c + 1;
                            continue;
                        }
                    }
                    if syl[k].indic_pos == IndicPos::Start {
                        syl[k].indic_pos = IndicPos::PreC;
                    }
                    k += 1;
                }
                // explicit trailing halant + zwj requests half form on the base consonant
                if base_idx + 2 < syl.len()
                    && syl[base_idx + 1].indic_cat == IndicCat::Halant
                    && syl[base_idx + 2].indic_cat == IndicCat::Zwj
                {
                    syl[base_idx].indic_mask |= MASK_HALF;
                    syl[base_idx + 1].indic_mask |= MASK_HALF;
                }
                // post-base halant + consonant entries take below/post/above/pre forms
                let mut k = base_idx + 1;
                while k < syl.len() {
                    if syl[k].indic_cat == IndicCat::Halant
                        && k + 1 < syl.len()
                        && matches!(syl[k + 1].indic_cat, IndicCat::Consonant | IndicCat::Ra)
                    {
                        if syl[k].indic_mask == 0 {
                            syl[k].indic_mask |= MASK_BLWF | MASK_PSTF | MASK_PREF | MASK_ABVF;
                            syl[k + 1].indic_mask |= MASK_BLWF | MASK_PSTF | MASK_PREF | MASK_ABVF;
                        }
                        // legacy v1 fonts expect consonant before halant for blwf/pstf/pref
                        if !indic.is_v2 {
                            syl.swap(k, k + 1);
                        }
                        k += 2;
                        continue;
                    }
                    k += 1;
                }
            }

            // initial reordering: move pre-base matras before the consonant cluster (after reph and zwnj)
            let pre_m_indices: Vec<usize> = syl
                .iter()
                .enumerate()
                .filter_map(|(idx, g)| (g.indic_pos == IndicPos::PreM).then_some(idx))
                .collect();
            if !pre_m_indices.is_empty() {
                let mut target = limit;
                // zwnj after a dead consonant stops pre-base matra from crossing it
                if let Some(zwnj_pos) = syl[limit..]
                    .iter()
                    .rposition(|g| g.indic_cat == IndicCat::Zwnj)
                {
                    target = (limit + zwnj_pos + 1).min(syl.len());
                }
                let mut moved_offset = 0;
                for orig_idx in pre_m_indices {
                    let cur_idx = orig_idx;
                    if cur_idx > target + moved_offset {
                        let matra = syl.remove(cur_idx);
                        syl.insert(target + moved_offset, matra);
                        moved_offset += 1;
                    }
                }
            }

            // stage 2: basic shaping features in strict opentype indic order
            let before_rphf = (syl.len(), syl.first().map(|g| g.id));
            let rphf_applied =
                self.apply_lookup_list(gsub, gdef, &indic.rphf, MASK_RPHF, &mut syl, next_lig_id);
            let has_reph = has_reph_candidate
                && (rphf_applied
                    || syl.len() != before_rphf.0
                    || syl.first().map(|g| g.id) != before_rphf.1);

            self.apply_lookup_list(gsub, gdef, &indic.rkrf, 0, &mut syl, next_lig_id);
            let pref_applied =
                self.apply_lookup_list(gsub, gdef, &indic.pref, MASK_PREF, &mut syl, next_lig_id);
            self.apply_lookup_list(gsub, gdef, &indic.blwf, MASK_BLWF, &mut syl, next_lig_id);
            self.apply_lookup_list(gsub, gdef, &indic.abvf, MASK_ABVF, &mut syl, next_lig_id);
            self.apply_lookup_list(gsub, gdef, &indic.half, MASK_HALF, &mut syl, next_lig_id);
            self.apply_lookup_list(gsub, gdef, &indic.pstf, MASK_PSTF, &mut syl, next_lig_id);
            self.apply_lookup_list(gsub, gdef, &indic.vatu, 0, &mut syl, next_lig_id);
            self.apply_lookup_list(gsub, gdef, &indic.cjct, 0, &mut syl, next_lig_id);

            // final reordering: place reph after base, below/post forms, and matras (before modifiers)
            if has_reph && !syl.is_empty() && syl[0].indic_pos == IndicPos::RaToBecomeReph {
                let mut dest = 1;
                while dest < syl.len() && syl[dest].indic_pos != IndicPos::Smvd {
                    dest += 1;
                }
                if dest > 1 {
                    let reph = syl.remove(0);
                    syl.insert(dest - 1, reph);
                }
            }
            // move any pref-formed pre-base consonant before the base/pre-base cluster
            if pref_applied {
                let mut idx = 0;
                while idx < syl.len() {
                    if syl[idx].indic_mask & MASK_PREF != 0 && idx > 0 {
                        let target = syl
                            .iter()
                            .position(|g| matches!(g.indic_pos, IndicPos::PreC | IndicPos::BaseC))
                            .unwrap_or(0);
                        if idx > target {
                            let g = syl.remove(idx);
                            syl.insert(target, g);
                        }
                    }
                    idx += 1;
                }
            }

            // drop joiners after basic shaping so presentation lookups and marks see adjacent glyphs
            syl.retain(|g| !matches!(g.indic_cat, IndicCat::Zwj | IndicCat::Zwnj));
            for g in &mut syl {
                g.cluster = syl_cluster;
            }
            out.extend(syl);
        }

        *glyphs = out;
        // stage 3: presentation features across the reordered glyph run
        self.apply_lookup_list(gsub, gdef, &indic.post_reorder, 0, glyphs, next_lig_id);
    }

    // applies gpos lookups (single, pair, mark-to-base, mark-to-ligature, mark-to-mark) and
    // falls back to legacy kern when gpos has no kern feature lookups; returns rtl x offsets
    fn apply_gpos(
        &self,
        glyphs: &mut [ShapedGlyph],
        meta: &[Glyph],
        plan: &ShapingPlan,
        precomputed_set: Option<RunGlyphSet>,
    ) -> Vec<f32> {
        let data = self.data;
        let len = glyphs.len();
        if plan.gpos_lookups.is_empty() {
            if let Some(kern) = plan.legacy_kern {
                for index in 0..len.saturating_sub(1) {
                    glyphs[index].advance +=
                        legacy_kern(data, kern, glyphs[index].glyph, glyphs[index + 1].glyph);
                }
            }
            return Vec::new();
        }
        let gdef = &plan.gdef;
        let run_set =
            precomputed_set.unwrap_or_else(|| RunGlyphSet::from_shaped(data, gdef, glyphs));
        let mut pos: Vec<GlyphPos> = Vec::new();
        let mut any_attached = false;
        let mut any_placed = false;

        for lookup in &plan.gpos_lookups {
            if !lookup.filter.may_overlap(run_set) {
                continue;
            }
            if matches!(lookup.kind, 4..=6) && !run_set.has_marks {
                continue;
            }
            let can_skip =
                (lookup.flag & 0x0006 != 0) || (run_set.has_marks && lookup.flag & 0xFF18 != 0);
            match lookup.kind {
                1 => {
                    for index in 0..len {
                        let g = glyphs[index].glyph;
                        if !lookup.filter.may_contain(g)
                            || (can_skip
                                && gdef.skipped(data, lookup.flag, lookup.mark_filter_set, g))
                        {
                            continue;
                        }
                        if let Some(vr) = lookup.subtables.iter().find_map(|sub| {
                            sub.filter
                                .may_contain(g)
                                .then(|| single_pos(data, self.face, sub.offset, g))
                                .flatten()
                        }) {
                            glyphs[index].advance += vr.x_advance;
                            if vr.x_place != 0.0 || vr.y_place != 0.0 {
                                if pos.is_empty() {
                                    pos.resize(len, GlyphPos::default());
                                }
                                pos[index].x_place += vr.x_place;
                                pos[index].y_place += vr.y_place;
                                any_placed = true;
                            }
                        }
                    }
                }
                2 => {
                    let mut index = 0;
                    while index + 1 < len {
                        let first = glyphs[index].glyph;
                        if !lookup.filter.may_contain(first)
                            || (can_skip
                                && gdef.skipped(data, lookup.flag, lookup.mark_filter_set, first))
                        {
                            index += 1;
                            continue;
                        }
                        let mut next = index + 1;
                        if can_skip {
                            while next < len
                                && gdef.skipped(
                                    data,
                                    lookup.flag,
                                    lookup.mark_filter_set,
                                    glyphs[next].glyph,
                                )
                            {
                                next += 1;
                            }
                            if next >= len {
                                break;
                            }
                        }
                        let second = glyphs[next].glyph;
                        if let Some((v1, v2, has_v2)) = lookup.subtables.iter().find_map(|sub| {
                            sub.filter
                                .may_contain(first)
                                .then(|| pair_pos(data, self.face, sub.offset, first, second))
                                .flatten()
                        }) {
                            glyphs[index].advance += v1.x_advance;
                            if v1.x_place != 0.0 || v1.y_place != 0.0 {
                                if pos.is_empty() {
                                    pos.resize(len, GlyphPos::default());
                                }
                                pos[index].x_place += v1.x_place;
                                pos[index].y_place += v1.y_place;
                                any_placed = true;
                            }
                            if has_v2 {
                                glyphs[next].advance += v2.x_advance;
                                if v2.x_place != 0.0 || v2.y_place != 0.0 {
                                    if pos.is_empty() {
                                        pos.resize(len, GlyphPos::default());
                                    }
                                    pos[next].x_place += v2.x_place;
                                    pos[next].y_place += v2.y_place;
                                    any_placed = true;
                                }
                                index = next + 1;
                                continue;
                            }
                        }
                        index += 1;
                    }
                }
                4 => {
                    let mut bases = Preceding::default();
                    for index in 1..len {
                        let mark = glyphs[index].glyph;
                        if !lookup.filter.may_contain(mark)
                            || (can_skip
                                && gdef.skipped(data, lookup.flag, lookup.mark_filter_set, mark))
                        {
                            continue;
                        }
                        // scan backward over marks to the preceding base glyph
                        let Some(base_idx) =
                            bases.before(index, |i| !gdef.is_mark(data, glyphs[i].glyph))
                        else {
                            continue;
                        };
                        let base = glyphs[base_idx].glyph;
                        if let Some((dx, dy)) = lookup.subtables.iter().find_map(|sub| {
                            sub.filter
                                .may_contain(mark)
                                .then(|| mark_base_pos(data, sub.offset, mark, base))
                                .flatten()
                        }) {
                            if pos.is_empty() {
                                pos.resize(len, GlyphPos::default());
                            }
                            pos[index].attach = Some((base_idx, dx, dy));
                            any_attached = true;
                        }
                    }
                }
                5 => {
                    let mut bases = Preceding::default();
                    for index in 1..len {
                        let mark = glyphs[index].glyph;
                        if !lookup.filter.may_contain(mark)
                            || (can_skip
                                && gdef.skipped(data, lookup.flag, lookup.mark_filter_set, mark))
                        {
                            continue;
                        }
                        let Some(lig_idx) =
                            bases.before(index, |i| !gdef.is_mark(data, glyphs[i].glyph))
                        else {
                            continue;
                        };
                        let lig = glyphs[lig_idx].glyph;
                        let comp = if meta[index].lig_id != 0
                            && meta[index].lig_id == meta[lig_idx].lig_id
                        {
                            Some(usize::from(meta[index].lig_comp))
                        } else {
                            None
                        };
                        if let Some((dx, dy)) = lookup.subtables.iter().find_map(|sub| {
                            sub.filter
                                .may_contain(mark)
                                .then(|| mark_lig_pos(data, sub.offset, mark, lig, comp))
                                .flatten()
                        }) {
                            if pos.is_empty() {
                                pos.resize(len, GlyphPos::default());
                            }
                            pos[index].attach = Some((lig_idx, dx, dy));
                            any_attached = true;
                        }
                    }
                }
                6 => {
                    let mut visible = Preceding::default();
                    for index in 1..len {
                        let mark1 = glyphs[index].glyph;
                        if !lookup.filter.may_contain(mark1)
                            || (can_skip
                                && gdef.skipped(data, lookup.flag, lookup.mark_filter_set, mark1))
                        {
                            continue;
                        }
                        // scan backward for the immediately preceding visible mark before any base
                        let Some(mark2_idx) = visible
                            .before(index, |i| {
                                let (flag, set) = (lookup.flag, lookup.mark_filter_set);
                                !(can_skip && gdef.skipped(data, flag, set, glyphs[i].glyph))
                            })
                            .filter(|&i| gdef.is_mark(data, glyphs[i].glyph))
                        else {
                            continue;
                        };
                        // marks belonging to different components of the same ligature do not stack
                        if meta[index].lig_id != 0
                            && meta[index].lig_id == meta[mark2_idx].lig_id
                            && meta[index].lig_comp != meta[mark2_idx].lig_comp
                        {
                            continue;
                        }
                        let mark2 = glyphs[mark2_idx].glyph;
                        if let Some((dx, dy)) = lookup.subtables.iter().find_map(|sub| {
                            sub.filter
                                .may_contain(mark1)
                                .then(|| mark_mark_pos(data, sub.offset, mark1, mark2))
                                .flatten()
                        }) {
                            if pos.is_empty() {
                                pos.resize(len, GlyphPos::default());
                            }
                            pos[index].attach = Some((mark2_idx, dx, dy));
                            any_attached = true;
                        }
                    }
                }
                _ => {}
            }
        }

        if let Some(kern) = plan.legacy_kern {
            for index in 0..len.saturating_sub(1) {
                glyphs[index].advance +=
                    legacy_kern(data, kern, glyphs[index].glyph, glyphs[index + 1].glyph);
            }
        }

        if !any_attached && !any_placed {
            return Vec::new();
        }

        // resolve direct placements and mark attachment chains in logical order
        let mut pen_x = Vec::with_capacity(len);
        let mut cursor = 0.0_f32;
        for g in glyphs.iter() {
            pen_x.push(cursor);
            cursor += g.advance;
        }
        let mut rtl_x = vec![0.0_f32; len];
        for i in 0..len {
            let p = pos[i];
            if let Some((target, dx, dy)) = p.attach {
                // align mark anchor onto target anchor (target < i so already resolved)
                let between_ltr = pen_x[i] - pen_x[target];
                let between_rtl =
                    (pen_x[i] + glyphs[i].advance) - (pen_x[target] + glyphs[target].advance);
                glyphs[i].offset = glyphs[target].offset + dx - between_ltr + p.x_place;
                rtl_x[i] = rtl_x[target] + dx + between_rtl + p.x_place;
                glyphs[i].y_offset = glyphs[target].y_offset + dy + p.y_place;
            } else {
                glyphs[i].offset = p.x_place;
                rtl_x[i] = p.x_place;
                glyphs[i].y_offset = p.y_place;
            }
        }
        rtl_x
    }
}

// the last glyph of a kind before each place asked about, in rising order; what is found is
// kept, so a run of many marks is looked over once and not again for each of them
#[derive(Default)]
struct Preceding {
    looked: usize,
    found: Option<usize>,
}

impl Preceding {
    fn before(&mut self, index: usize, wanted: impl Fn(usize) -> bool) -> Option<usize> {
        self.found = (self.looked..index)
            .rev()
            .find(|&at| wanted(at))
            .or(self.found);
        self.looked = index;
        self.found
    }
}

#[derive(Clone, Copy, Default)]
struct ValueRecord {
    x_place: f32,
    y_place: f32,
    x_advance: f32,
}

#[inline]
fn value_record_size(format: u16) -> usize {
    (format & 0x00FF).count_ones() as usize * 2
}

#[inline]
fn read_value_record(
    data: &[u8],
    mut at: usize,
    format: u16,
    subtable: usize,
    face: &FontFace,
) -> Option<ValueRecord> {
    if format == 0x0004 {
        return Some(ValueRecord {
            x_place: 0.0,
            y_place: 0.0,
            x_advance: f32::from(i16_at(data, at)?),
        });
    }
    let mut rec = ValueRecord::default();
    if format & 0x0001 != 0 {
        rec.x_place = f32::from(i16_at(data, at)?);
        at += 2;
    }
    if format & 0x0002 != 0 {
        rec.y_place = f32::from(i16_at(data, at)?);
        at += 2;
    }
    if format & 0x0004 != 0 {
        rec.x_advance = f32::from(i16_at(data, at)?);
        at += 2;
    }
    if format & 0x0008 != 0 {
        at += 2;
    }
    let mut vary = |bit: u16| -> Option<f32> {
        if format & bit == 0 {
            return Some(0.0);
        }
        let offset = u16_at(data, at)?;
        at += 2;
        Some(device_delta(data, subtable, offset, face))
    };
    rec.x_place += vary(0x0010)?;
    rec.y_place += vary(0x0020)?;
    rec.x_advance += vary(0x0040)?;
    Some(rec)
}

// a variable font moves a value at its instance through a device table's VariationIndex;
// the ppem hinting deltas of the other formats stay unapplied, as in chromium
fn device_delta(data: &[u8], subtable: usize, offset: u16, face: &FontFace) -> f32 {
    if offset == 0 {
        return 0.0;
    }
    let at = subtable + usize::from(offset);
    match (u16_at(data, at), u16_at(data, at + 2), u16_at(data, at + 4)) {
        (Some(outer), Some(inner), Some(0x8000)) => face.layout_delta(outer, inner),
        _ => 0.0,
    }
}

fn read_anchor(data: &[u8], table: usize) -> Option<(f32, f32)> {
    let format = u16_at(data, table)?;
    if !matches!(format, 1..=3) {
        return None;
    }
    let x = f32::from(i16_at(data, table + 2)?);
    let y = f32::from(i16_at(data, table + 4)?);
    Some((x, y))
}

fn read_mark_record(data: &[u8], mark_array: usize, index: usize) -> Option<(usize, (f32, f32))> {
    let count = usize::from(u16_at(data, mark_array)?);
    if index >= count {
        return None;
    }
    let rec = mark_array + 2 + index * 4;
    let mark_class = usize::from(u16_at(data, rec)?);
    let anchor_off = u16_at(data, rec + 2)?;
    if anchor_off == 0 {
        return None;
    }
    let anchor = read_anchor(data, mark_array + usize::from(anchor_off))?;
    Some((mark_class, anchor))
}

fn single_pos(data: &[u8], face: &FontFace, subtable: usize, glyph: u16) -> Option<ValueRecord> {
    let format = u16_at(data, subtable)?;
    let covered = coverage(
        data,
        subtable + usize::from(u16_at(data, subtable + 2)?),
        glyph,
    )?;
    let value_format = u16_at(data, subtable + 4)?;
    match format {
        1 => read_value_record(data, subtable + 6, value_format, subtable, face),
        2 => {
            let count = usize::from(u16_at(data, subtable + 6)?);
            if covered >= count {
                return None;
            }
            let record = subtable + 8 + covered * value_record_size(value_format);
            read_value_record(data, record, value_format, subtable, face)
        }
        _ => None,
    }
}

// returns (value1, value2, value_format2 != 0) for a gpos pairpos subtable
fn pair_pos(
    data: &[u8],
    face: &FontFace,
    subtable: usize,
    first: u16,
    second: u16,
) -> Option<(ValueRecord, ValueRecord, bool)> {
    let format = u16_at(data, subtable)?;
    let covered = coverage(
        data,
        subtable + usize::from(u16_at(data, subtable + 2)?),
        first,
    )?;
    let value_format1 = u16_at(data, subtable + 4)?;
    let value_format2 = u16_at(data, subtable + 6)?;
    let size1 = value_record_size(value_format1);
    let size2 = value_record_size(value_format2);
    let has_v2 = value_format2 != 0;
    let read_pair = |record: usize| -> Option<(ValueRecord, ValueRecord, bool)> {
        let v1 = read_value_record(data, record, value_format1, subtable, face)?;
        let v2 = if has_v2 {
            read_value_record(data, record + size1, value_format2, subtable, face)?
        } else {
            ValueRecord::default()
        };
        Some((v1, v2, has_v2))
    };
    match format {
        1 => {
            let pair_set_count = usize::from(u16_at(data, subtable + 8)?);
            if covered >= pair_set_count {
                return None;
            }
            let set = subtable + usize::from(u16_at(data, subtable + 10 + covered * 2)?);
            let count = usize::from(u16_at(data, set)?);
            let record_size = 2 + size1 + size2;
            let (mut low, mut high) = (0, count);
            while low < high {
                let middle = (low + high) / 2;
                let record = set + 2 + middle * record_size;
                match u16_at(data, record)?.cmp(&second) {
                    std::cmp::Ordering::Equal => return read_pair(record + 2),
                    std::cmp::Ordering::Less => low = middle + 1,
                    std::cmp::Ordering::Greater => high = middle,
                }
            }
            None
        }
        2 => {
            let class1 = usize::from(class_of(
                data,
                subtable + usize::from(u16_at(data, subtable + 8)?),
                first,
            ));
            let class2 = usize::from(class_of(
                data,
                subtable + usize::from(u16_at(data, subtable + 10)?),
                second,
            ));
            let class1_count = usize::from(u16_at(data, subtable + 12)?);
            let class2_count = usize::from(u16_at(data, subtable + 14)?);
            if class1 >= class1_count || class2 >= class2_count {
                return None;
            }
            let record_size = size1 + size2;
            let record = subtable + 16 + (class1 * class2_count + class2) * record_size;
            read_pair(record)
        }
        _ => None,
    }
}

fn mark_base_pos(data: &[u8], subtable: usize, mark: u16, base: u16) -> Option<(f32, f32)> {
    if u16_at(data, subtable)? != 1 {
        return None;
    }
    let mark_idx = coverage(
        data,
        subtable + usize::from(u16_at(data, subtable + 2)?),
        mark,
    )?;
    let base_idx = coverage(
        data,
        subtable + usize::from(u16_at(data, subtable + 4)?),
        base,
    )?;
    let mark_class_count = usize::from(u16_at(data, subtable + 6)?);
    let mark_array = subtable + usize::from(u16_at(data, subtable + 8)?);
    let base_array = subtable + usize::from(u16_at(data, subtable + 10)?);
    let (mark_class, mark_anchor) = read_mark_record(data, mark_array, mark_idx)?;
    if mark_class >= mark_class_count {
        return None;
    }
    let base_count = usize::from(u16_at(data, base_array)?);
    if base_idx >= base_count {
        return None;
    }
    let base_anchor_off = u16_at(
        data,
        base_array + 2 + (base_idx * mark_class_count + mark_class) * 2,
    )?;
    if base_anchor_off == 0 {
        return None;
    }
    let base_anchor = read_anchor(data, base_array + usize::from(base_anchor_off))?;
    Some((base_anchor.0 - mark_anchor.0, base_anchor.1 - mark_anchor.1))
}

fn mark_lig_pos(
    data: &[u8],
    subtable: usize,
    mark: u16,
    lig: u16,
    comp: Option<usize>,
) -> Option<(f32, f32)> {
    if u16_at(data, subtable)? != 1 {
        return None;
    }
    let mark_idx = coverage(
        data,
        subtable + usize::from(u16_at(data, subtable + 2)?),
        mark,
    )?;
    let lig_idx = coverage(
        data,
        subtable + usize::from(u16_at(data, subtable + 4)?),
        lig,
    )?;
    let mark_class_count = usize::from(u16_at(data, subtable + 6)?);
    let mark_array = subtable + usize::from(u16_at(data, subtable + 8)?);
    let lig_array = subtable + usize::from(u16_at(data, subtable + 10)?);
    let (mark_class, mark_anchor) = read_mark_record(data, mark_array, mark_idx)?;
    if mark_class >= mark_class_count {
        return None;
    }
    let lig_count = usize::from(u16_at(data, lig_array)?);
    if lig_idx >= lig_count {
        return None;
    }
    let attach_off = u16_at(data, lig_array + 2 + lig_idx * 2)?;
    if attach_off == 0 {
        return None;
    }
    let lig_attach = lig_array + usize::from(attach_off);
    let comp_count = usize::from(u16_at(data, lig_attach)?);
    if comp_count == 0 {
        return None;
    }
    let comp_idx = comp.map_or(comp_count - 1, |c| c.min(comp_count - 1));
    let anchor_off = u16_at(
        data,
        lig_attach + 2 + (comp_idx * mark_class_count + mark_class) * 2,
    )?;
    if anchor_off == 0 {
        return None;
    }
    let lig_anchor = read_anchor(data, lig_attach + usize::from(anchor_off))?;
    Some((lig_anchor.0 - mark_anchor.0, lig_anchor.1 - mark_anchor.1))
}

fn mark_mark_pos(data: &[u8], subtable: usize, mark1: u16, mark2: u16) -> Option<(f32, f32)> {
    if u16_at(data, subtable)? != 1 {
        return None;
    }
    let mark1_idx = coverage(
        data,
        subtable + usize::from(u16_at(data, subtable + 2)?),
        mark1,
    )?;
    let mark2_idx = coverage(
        data,
        subtable + usize::from(u16_at(data, subtable + 4)?),
        mark2,
    )?;
    let mark_class_count = usize::from(u16_at(data, subtable + 6)?);
    let mark1_array = subtable + usize::from(u16_at(data, subtable + 8)?);
    let mark2_array = subtable + usize::from(u16_at(data, subtable + 10)?);
    let (mark_class, mark1_anchor) = read_mark_record(data, mark1_array, mark1_idx)?;
    if mark_class >= mark_class_count {
        return None;
    }
    let mark2_count = usize::from(u16_at(data, mark2_array)?);
    if mark2_idx >= mark2_count {
        return None;
    }
    let mark2_anchor_off = u16_at(
        data,
        mark2_array + 2 + (mark2_idx * mark_class_count + mark_class) * 2,
    )?;
    if mark2_anchor_off == 0 {
        return None;
    }
    let mark2_anchor = read_anchor(data, mark2_array + usize::from(mark2_anchor_off))?;
    Some((
        mark2_anchor.0 - mark1_anchor.0,
        mark2_anchor.1 - mark1_anchor.1,
    ))
}

fn legacy_kern(data: &[u8], table: usize, first: u16, second: u16) -> f32 {
    let lookup = || -> Option<f32> {
        if u16_at(data, table)? != 0 {
            return None;
        }
        let subtable = table + 4;
        if u16_at(data, subtable + 4)? >> 8 != 0 {
            return None;
        }
        let pairs = usize::from(u16_at(data, subtable + 6)?);
        let key = (u32::from(first) << 16) | u32::from(second);
        let (mut low, mut high) = (0, pairs);
        while low < high {
            let middle = (low + high) / 2;
            let record = subtable + 14 + middle * 6;
            match u32_at(data, record)?.cmp(&key) {
                std::cmp::Ordering::Equal => return i16_at(data, record + 4).map(f32::from),
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
            }
        }
        None
    };
    lookup().unwrap_or(0.0)
}

fn joining_type(character: char) -> Option<u8> {
    let point = u32::from(character);
    JOINING_TYPE
        .binary_search_by(|&(first, last, _)| {
            if point < first {
                std::cmp::Ordering::Greater
            } else if point > last {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .ok()
        .map(|index| JOINING_TYPE[index].2)
        .or_else(|| {
            (crate::bidi::bidi_class(character) == crate::bidi::BidiClass::Nsm).then_some(b'T')
        })
}

// each letter's positional form from whether it joins the letters on either side, looking
// past transparent marks
fn assign_forms(characters: &[char], glyphs: &mut [Glyph]) {
    let kinds = characters
        .iter()
        .map(|character| joining_type(*character))
        .collect::<Vec<_>>();
    let joins_after = |kind: Option<u8>| matches!(kind, Some(b'D' | b'L' | b'C'));
    let joins_before = |kind: Option<u8>| matches!(kind, Some(b'D' | b'R' | b'C'));
    for (index, glyph) in glyphs.iter_mut().enumerate() {
        let Some(kind) = kinds.get(glyph.cluster).copied().flatten() else {
            continue;
        };
        if kind == b'T' || kind == b'U' {
            continue;
        }
        let neighbour = |range: &mut dyn Iterator<Item = usize>| {
            range
                .map(|position| kinds[position])
                .find(|kind| *kind != Some(b'T'))
                .flatten()
        };
        let previous = neighbour(&mut (0..index).rev());
        let next = neighbour(&mut (index + 1..kinds.len()));
        let from_previous = joins_after(previous) && joins_before(Some(kind));
        let to_next = joins_after(Some(kind)) && joins_before(next);
        glyph.form = match (from_previous, to_next) {
            (true, true) => Form::Medial,
            (true, false) => Form::Final,
            (false, true) => Form::Initial,
            (false, false) => Form::Isolated,
        };
    }
}

fn classify_indic_char(character: char) -> (IndicCat, IndicPos) {
    let u = u32::from(character);
    match u {
        0x200D => (IndicCat::Zwj, IndicPos::AfterMain),
        0x200C => (IndicCat::Zwnj, IndicPos::AfterMain),
        // devanagari (0900..=097f)
        0x0930 => (IndicCat::Ra, IndicPos::Start),
        0x0915..=0x092F | 0x0931..=0x0939 | 0x0958..=0x095F | 0x0978..=0x097F => {
            (IndicCat::Consonant, IndicPos::Start)
        }
        0x0904..=0x0914 | 0x0960..=0x0961 | 0x0972..=0x0977 => (IndicCat::Vowel, IndicPos::BaseC),
        0x093C => (IndicCat::Nukta, IndicPos::AfterMain),
        0x094D => (IndicCat::Halant, IndicPos::AfterMain),
        0x093F | 0x094E => (IndicCat::Matra, IndicPos::PreM),
        0x0941..=0x0944 | 0x0962..=0x0963 => (IndicCat::Matra, IndicPos::BelowM),
        0x093A | 0x0945..=0x0948 | 0x0955 => (IndicCat::Matra, IndicPos::AboveM),
        0x093B | 0x093E | 0x0940 | 0x0949..=0x094C | 0x094F => (IndicCat::Matra, IndicPos::PostM),
        0x0900..=0x0903 | 0x0951..=0x0954 | 0xA8E0..=0xA8F1 => (IndicCat::Modifier, IndicPos::Smvd),
        // bengali (0980..=09ff)
        0x09B0 | 0x09F0 => (IndicCat::Ra, IndicPos::Start),
        0x0995..=0x09AF | 0x09B2 | 0x09B6..=0x09B9 | 0x09DC..=0x09DF | 0x09F1 => {
            (IndicCat::Consonant, IndicPos::Start)
        }
        0x0985..=0x0994 | 0x09E0..=0x09E1 => (IndicCat::Vowel, IndicPos::BaseC),
        0x09BC => (IndicCat::Nukta, IndicPos::AfterMain),
        0x09CD => (IndicCat::Halant, IndicPos::AfterMain),
        0x09BF | 0x09C7 | 0x09C8 => (IndicCat::Matra, IndicPos::PreM),
        0x09C1..=0x09C4 | 0x09E2..=0x09E3 => (IndicCat::Matra, IndicPos::BelowM),
        0x09BE | 0x09C0 | 0x09CB..=0x09CC | 0x09D7 => (IndicCat::Matra, IndicPos::PostM),
        0x0981..=0x0983 => (IndicCat::Modifier, IndicPos::Smvd),
        // gurmukhi (0a00..=0a7f)
        0x0A30 => (IndicCat::Ra, IndicPos::Start),
        0x0A15..=0x0A2F | 0x0A32..=0x0A39 | 0x0A59..=0x0A5E => {
            (IndicCat::Consonant, IndicPos::Start)
        }
        0x0A05..=0x0A14 => (IndicCat::Vowel, IndicPos::BaseC),
        0x0A3C => (IndicCat::Nukta, IndicPos::AfterMain),
        0x0A4D => (IndicCat::Halant, IndicPos::AfterMain),
        0x0A3F => (IndicCat::Matra, IndicPos::PreM),
        0x0A41..=0x0A42 => (IndicCat::Matra, IndicPos::BelowM),
        0x0A47..=0x0A48 | 0x0A4B..=0x0A4C => (IndicCat::Matra, IndicPos::AboveM),
        0x0A3E | 0x0A40 => (IndicCat::Matra, IndicPos::PostM),
        0x0A01..=0x0A03 | 0x0A70..=0x0A71 => (IndicCat::Modifier, IndicPos::Smvd),
        // gujarati (0a80..=0aff)
        0x0AB0 => (IndicCat::Ra, IndicPos::Start),
        0x0A95..=0x0AAF | 0x0AB2..=0x0AB9 => (IndicCat::Consonant, IndicPos::Start),
        0x0A85..=0x0A94 | 0x0AE0..=0x0AE1 => (IndicCat::Vowel, IndicPos::BaseC),
        0x0ABC => (IndicCat::Nukta, IndicPos::AfterMain),
        0x0ACD => (IndicCat::Halant, IndicPos::AfterMain),
        0x0ABF => (IndicCat::Matra, IndicPos::PreM),
        0x0AC1..=0x0AC4 | 0x0AE2..=0x0AE3 => (IndicCat::Matra, IndicPos::BelowM),
        0x0AC5 | 0x0AC7..=0x0AC8 => (IndicCat::Matra, IndicPos::AboveM),
        0x0ABE | 0x0AC0 | 0x0AC9 | 0x0ACB..=0x0ACC => (IndicCat::Matra, IndicPos::PostM),
        0x0A81..=0x0A83 => (IndicCat::Modifier, IndicPos::Smvd),
        // oriya, tamil, telugu, kannada, malayalam core viramas and pre-base matras
        0x0B30 | 0x0BB0 | 0x0C30 | 0x0CB0 | 0x0D30 => (IndicCat::Ra, IndicPos::Start),
        0x0B15..=0x0B39 | 0x0B95..=0x0BB9 | 0x0C15..=0x0C39 | 0x0C95..=0x0CB9 | 0x0D15..=0x0D3A => {
            (IndicCat::Consonant, IndicPos::Start)
        }
        0x0B05..=0x0B14 | 0x0B85..=0x0B94 | 0x0C05..=0x0C14 | 0x0C85..=0x0C94 | 0x0D05..=0x0D14 => {
            (IndicCat::Vowel, IndicPos::BaseC)
        }
        0x0B3C | 0x0CBC => (IndicCat::Nukta, IndicPos::AfterMain),
        0x0B4D | 0x0BCD | 0x0C4D | 0x0CCD | 0x0D4D => (IndicCat::Halant, IndicPos::AfterMain),
        0x0B47 | 0x0BC6..=0x0BC8 | 0x0D46..=0x0D48 => (IndicCat::Matra, IndicPos::PreM),
        0x0B3E..=0x0B4C | 0x0BBE..=0x0BCC | 0x0C3E..=0x0C4C | 0x0CBE..=0x0CCC | 0x0D3E..=0x0D4C => {
            (IndicCat::Matra, IndicPos::PostM)
        }
        0x0B01..=0x0B03 | 0x0B82..=0x0B83 | 0x0C00..=0x0C04 | 0x0C80..=0x0C83 | 0x0D00..=0x0D03 => {
            (IndicCat::Modifier, IndicPos::Smvd)
        }
        _ => (IndicCat::Other, IndicPos::Start),
    }
}

fn classify_indic_glyphs(characters: &[char], glyphs: &mut [Glyph]) {
    for glyph in glyphs.iter_mut() {
        if let Some(&ch) = characters.get(glyph.cluster) {
            let (cat, pos) = classify_indic_char(ch);
            glyph.indic_cat = cat;
            glyph.indic_pos = pos;
        }
    }
}

fn segment_indic_syllables(glyphs: &[Glyph]) -> Vec<(usize, usize, bool)> {
    let mut out = Vec::new();
    let len = glyphs.len();
    let mut i = 0;
    while i < len {
        let cat = glyphs[i].indic_cat;
        if matches!(cat, IndicCat::Consonant | IndicCat::Ra) {
            let start = i;
            // (c [n]? h [zwj|zwnj]?)* c [n]? ([h [zwj|zwnj]?] | m* sm*)
            loop {
                i += 1;
                if i < len && glyphs[i].indic_cat == IndicCat::Nukta {
                    i += 1;
                }
                if i < len && glyphs[i].indic_cat == IndicCat::Halant {
                    i += 1;
                    if i < len && matches!(glyphs[i].indic_cat, IndicCat::Zwj | IndicCat::Zwnj) {
                        i += 1;
                    }
                    if i < len && matches!(glyphs[i].indic_cat, IndicCat::Consonant | IndicCat::Ra)
                    {
                        continue;
                    }
                    // trailing halant (optionally followed by joiner) closes the syllable
                    break;
                }
                break;
            }
            while i < len && matches!(glyphs[i].indic_cat, IndicCat::Matra | IndicCat::Nukta) {
                i += 1;
            }
            while i < len && glyphs[i].indic_cat == IndicCat::Modifier {
                i += 1;
            }
            out.push((start, i, true));
        } else if cat == IndicCat::Vowel {
            let start = i;
            i += 1;
            if i < len && glyphs[i].indic_cat == IndicCat::Nukta {
                i += 1;
            }
            while i < len && glyphs[i].indic_cat == IndicCat::Matra {
                i += 1;
            }
            while i < len && glyphs[i].indic_cat == IndicCat::Modifier {
                i += 1;
            }
            out.push((start, i, true));
        } else {
            let start = i;
            i += 1;
            while i < len
                && !matches!(
                    glyphs[i].indic_cat,
                    IndicCat::Consonant | IndicCat::Ra | IndicCat::Vowel
                )
            {
                i += 1;
            }
            out.push((start, i, false));
        }
    }
    out
}

fn reorder_indic_plain(characters: &[char], glyphs: &mut [Glyph]) {
    classify_indic_glyphs(characters, glyphs);
    let syllables = segment_indic_syllables(glyphs);
    for (start, end, is_syllable) in syllables {
        if !is_syllable {
            continue;
        }
        let slice = &mut glyphs[start..end];
        let mut moved = 0;
        for idx in 0..slice.len() {
            if slice[idx].indic_pos == IndicPos::PreM && idx > moved {
                let g = slice[idx];
                slice.copy_within(moved..idx, moved + 1);
                slice[moved] = g;
                moved += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_u16(buf: &mut Vec<u8>, v: u16) {
        buf.extend(v.to_be_bytes());
    }

    fn push_i16(buf: &mut Vec<u8>, v: i16) {
        buf.extend(v.to_be_bytes());
    }

    fn push_u32(buf: &mut Vec<u8>, v: u32) {
        buf.extend(v.to_be_bytes());
    }

    fn build_cov_f1(glyphs: &[u16]) -> Vec<u8> {
        let mut out = Vec::new();
        push_u16(&mut out, 1);
        push_u16(&mut out, glyphs.len() as u16);
        for &g in glyphs {
            push_u16(&mut out, g);
        }
        out
    }

    fn build_anchor(x: i16, y: i16) -> Vec<u8> {
        let mut out = Vec::new();
        push_u16(&mut out, 1);
        push_i16(&mut out, x);
        push_i16(&mut out, y);
        out
    }

    fn build_sfnt(tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut sorted: Vec<([u8; 4], Vec<u8>)> = tables.to_vec();
        sorted.sort_by_key(|(tag, _)| *tag);
        let n = sorted.len() as u16;
        let mut out = Vec::new();
        push_u32(&mut out, 0x0001_0000);
        push_u16(&mut out, n);
        push_u16(&mut out, 16);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        let mut offset = 12 + usize::from(n) * 16;
        let mut records = Vec::new();
        let mut payloads = Vec::new();
        for (tag, mut data) in sorted {
            let len = data.len() as u32;
            while data.len() % 4 != 0 {
                data.push(0);
            }
            records.push((tag, offset as u32, len));
            offset += data.len();
            payloads.push(data);
        }
        for (tag, off, len) in records {
            out.extend(tag);
            push_u32(&mut out, 0);
            push_u32(&mut out, off);
            push_u32(&mut out, len);
        }
        for p in payloads {
            out.extend(p);
        }
        out
    }

    // builds a minimal valid truetype font with custom gdef, gsub, and gpos tables
    fn build_test_font(
        cmap_pairs: &[(u16, u16)],
        advances: &[u16],
        gdef: Option<Vec<u8>>,
        gsub: Option<Vec<u8>>,
        gpos: Option<Vec<u8>>,
    ) -> FontFace {
        let num_glyphs = advances.len() as u16;
        let mut head = vec![0_u8; 54];
        head[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        head[18..20].copy_from_slice(&1000_u16.to_be_bytes());
        head[50..52].copy_from_slice(&0_i16.to_be_bytes());

        let mut hhea = vec![0_u8; 36];
        hhea[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        hhea[4..6].copy_from_slice(&800_i16.to_be_bytes());
        hhea[6..8].copy_from_slice(&(-200_i16).to_be_bytes());
        hhea[34..36].copy_from_slice(&num_glyphs.to_be_bytes());

        let mut maxp = vec![0_u8; 6];
        maxp[0..4].copy_from_slice(&0x0000_5000_u32.to_be_bytes());
        maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());

        let mut hmtx = Vec::new();
        for &adv in advances {
            push_u16(&mut hmtx, adv);
            push_i16(&mut hmtx, 0);
        }

        // cmap format 4 with one single-codepoint segment per pair
        let mut segs: Vec<(u16, u16)> = cmap_pairs.to_vec();
        segs.sort_by_key(|&(cp, _)| cp);
        let seg_count = (segs.len() + 1) as u16;
        let seg_count_x2 = seg_count * 2;
        let mut sub4 = Vec::new();
        push_u16(&mut sub4, 4);
        push_u16(&mut sub4, 14 + seg_count_x2 * 4 + 2);
        push_u16(&mut sub4, 0);
        push_u16(&mut sub4, seg_count_x2);
        push_u16(&mut sub4, 2);
        push_u16(&mut sub4, 0);
        push_u16(&mut sub4, 0);
        for &(cp, _) in &segs {
            push_u16(&mut sub4, cp);
        }
        push_u16(&mut sub4, 0xFFFF);
        push_u16(&mut sub4, 0);
        for &(cp, _) in &segs {
            push_u16(&mut sub4, cp);
        }
        push_u16(&mut sub4, 0xFFFF);
        for &(cp, gid) in &segs {
            push_i16(&mut sub4, gid.wrapping_sub(cp) as i16);
        }
        push_i16(&mut sub4, 1);
        for _ in 0..seg_count {
            push_u16(&mut sub4, 0);
        }
        let mut cmap = Vec::new();
        push_u16(&mut cmap, 0);
        push_u16(&mut cmap, 1);
        push_u16(&mut cmap, 3);
        push_u16(&mut cmap, 1);
        push_u32(&mut cmap, 12);
        cmap.extend(sub4);

        let loca = vec![0_u8; (usize::from(num_glyphs) + 1) * 2];
        let glyf = vec![0_u8; 4];

        let mut tables = vec![
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"maxp", maxp),
            (*b"hmtx", hmtx),
            (*b"cmap", cmap),
            (*b"loca", loca),
            (*b"glyf", glyf),
        ];
        if let Some(t) = gdef {
            tables.push((*b"GDEF", t));
        }
        if let Some(t) = gsub {
            tables.push((*b"GSUB", t));
        }
        if let Some(t) = gpos {
            tables.push((*b"GPOS", t));
        }
        let sfnt = build_sfnt(&tables);
        FontFace::parse(sfnt).expect("synthetic font should parse")
    }

    fn build_ot_layout(
        script: [u8; 4],
        features: &[([u8; 4], Vec<u16>)],
        lookups: &[(u16, u16, Vec<Vec<u8>>)],
    ) -> Vec<u8> {
        let mut out = vec![0_u8; 10];
        out[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        let script_list_off = out.len() as u16;
        out[4..6].copy_from_slice(&script_list_off.to_be_bytes());
        push_u16(&mut out, 1);
        out.extend(script);
        push_u16(&mut out, 8);
        push_u16(&mut out, 4);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0xFFFF);
        push_u16(&mut out, features.len() as u16);
        for i in 0..features.len() {
            push_u16(&mut out, i as u16);
        }
        let feature_list_off = out.len() as u16;
        out[6..8].copy_from_slice(&feature_list_off.to_be_bytes());
        push_u16(&mut out, features.len() as u16);
        let mut feat_tables = Vec::new();
        let header_size = 2 + features.len() * 6;
        let mut rel = header_size;
        for (tag, lidxs) in features {
            out.extend(tag);
            push_u16(&mut out, rel as u16);
            let mut ft = Vec::new();
            push_u16(&mut ft, 0);
            push_u16(&mut ft, lidxs.len() as u16);
            for &li in lidxs {
                push_u16(&mut ft, li);
            }
            rel += ft.len();
            feat_tables.push(ft);
        }
        for ft in feat_tables {
            out.extend(ft);
        }
        let lookup_list_off = out.len() as u16;
        out[8..10].copy_from_slice(&lookup_list_off.to_be_bytes());
        push_u16(&mut out, lookups.len() as u16);
        let mut ltables = Vec::new();
        let mut lrel = 2 + lookups.len() * 2;
        for (kind, flag, subs) in lookups {
            push_u16(&mut out, lrel as u16);
            let mut lt = Vec::new();
            push_u16(&mut lt, *kind);
            push_u16(&mut lt, *flag);
            push_u16(&mut lt, subs.len() as u16);
            let mut srel = 6 + subs.len() * 2;
            for sub in subs {
                push_u16(&mut lt, srel as u16);
                srel += sub.len();
            }
            for sub in subs {
                lt.extend(sub);
            }
            lrel += lt.len();
            ltables.push(lt);
        }
        for lt in ltables {
            out.extend(lt);
        }
        out
    }

    fn build_gdef_classes(classes: &[u16]) -> Vec<u8> {
        let mut out = Vec::new();
        push_u32(&mut out, 0x0001_0000);
        push_u16(&mut out, 12); // glyphclassdefoffset
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, 1);
        push_u16(&mut out, 0);
        push_u16(&mut out, classes.len() as u16);
        for &c in classes {
            push_u16(&mut out, c);
        }
        out
    }

    #[test]
    fn every_extension_subtable_of_a_lookup_is_followed() {
        let mut table = vec![0_u8; 24];
        table[8..10].copy_from_slice(&10_u16.to_be_bytes());
        for (at, value) in [
            (10, 1),
            (12, 4),
            (14, 9),
            (16, 0),
            (18, 2),
            (20, 10),
            (22, 18),
        ] {
            table[at..at + 2].copy_from_slice(&u16::to_be_bytes(value));
        }
        for offset in [256_u32, 512] {
            table.extend(1_u16.to_be_bytes());
            table.extend(2_u16.to_be_bytes());
            table.extend(offset.to_be_bytes());
        }
        assert_eq!(
            lookup_subtables(&table, 0, 0, 9),
            Some((2, 0, vec![24 + 256, 32 + 512]))
        );
    }

    #[test]
    fn gpos_mark_to_base_mark_to_mark_and_single_pos_work() {
        // glyphs: 0=.notdef, 1='a'(base, adv 600), 2=u+0301(mark1, adv 0), 3=u+0304(mark2, adv 0)
        // 4='1'(base, adv 400 -> tnum singlepos +200 advance = 600)
        let gdef = build_gdef_classes(&[0, 1, 3, 3, 1]);

        // lookup 0: markbasepos (type 4) attaching mark 2 (anchor 100,500) to base 1 (anchor 300,700)
        let mut mb = Vec::new();
        let mark_cov = build_cov_f1(&[2]);
        let base_cov = build_cov_f1(&[1]);
        let mut mark_arr = Vec::new();
        push_u16(&mut mark_arr, 1);
        push_u16(&mut mark_arr, 0); // class 0
        push_u16(&mut mark_arr, 6);
        mark_arr.extend(build_anchor(100, 500));
        let mut base_arr = Vec::new();
        push_u16(&mut base_arr, 1);
        push_u16(&mut base_arr, 4);
        base_arr.extend(build_anchor(300, 700));
        let off_mc = 12_u16;
        let off_bc = off_mc + mark_cov.len() as u16;
        let off_ma = off_bc + base_cov.len() as u16;
        let off_ba = off_ma + mark_arr.len() as u16;
        push_u16(&mut mb, 1);
        push_u16(&mut mb, off_mc);
        push_u16(&mut mb, off_bc);
        push_u16(&mut mb, 1);
        push_u16(&mut mb, off_ma);
        push_u16(&mut mb, off_ba);
        mb.extend(mark_cov);
        mb.extend(base_cov);
        mb.extend(mark_arr);
        mb.extend(base_arr);

        // lookup 1: markmarkpos (type 6) stacking mark 3 (anchor 50,0) onto mark 2 (anchor 100,250)
        let mut mm = Vec::new();
        let m1_cov = build_cov_f1(&[3]);
        let m2_cov = build_cov_f1(&[2]);
        let mut m1_arr = Vec::new();
        push_u16(&mut m1_arr, 1);
        push_u16(&mut m1_arr, 0);
        push_u16(&mut m1_arr, 6);
        m1_arr.extend(build_anchor(50, 0));
        let mut m2_arr = Vec::new();
        push_u16(&mut m2_arr, 1);
        push_u16(&mut m2_arr, 4);
        m2_arr.extend(build_anchor(100, 250));
        let off_m1c = 12_u16;
        let off_m2c = off_m1c + m1_cov.len() as u16;
        let off_m1a = off_m2c + m2_cov.len() as u16;
        let off_m2a = off_m1a + m1_arr.len() as u16;
        push_u16(&mut mm, 1);
        push_u16(&mut mm, off_m1c);
        push_u16(&mut mm, off_m2c);
        push_u16(&mut mm, 1);
        push_u16(&mut mm, off_m1a);
        push_u16(&mut mm, off_m2a);
        mm.extend(m1_cov);
        mm.extend(m2_cov);
        mm.extend(m1_arr);
        mm.extend(m2_arr);

        // lookup 2: singlepos (type 1, fmt 1) for 'tnum' adding xadvance +200, xplace +100 to glyph 4
        let mut sp = Vec::new();
        let sp_cov = build_cov_f1(&[4]);
        push_u16(&mut sp, 1);
        push_u16(&mut sp, 10); // coverage offset
        push_u16(&mut sp, 0x0005); // xplacement | xadvance
        push_i16(&mut sp, 100);
        push_i16(&mut sp, 200);
        sp.extend(sp_cov);

        let gpos = build_ot_layout(
            *b"latn",
            &[
                (*b"mark", vec![0]),
                (*b"mkmk", vec![1]),
                (*b"tnum", vec![2]),
            ],
            &[(4, 0, vec![mb]), (6, 0, vec![mm]), (1, 0, vec![sp])],
        );

        let face = build_test_font(
            &[(b'a' as u16, 1), (0x0301, 2), (0x0304, 3), (b'1' as u16, 4)],
            &[500, 600, 0, 0, 400],
            Some(gdef),
            None,
            Some(gpos),
        );
        let shaper = Shaper::new(&face);
        let shaped = shaper.shape(&['a', '\u{0301}', '\u{0304}'], &[]);
        assert_eq!(shaped.len(), 3);
        // mark 2: base_anchor(300,700) - mark_anchor(100,500) - advance(600) = (-400, +200)
        assert_eq!((shaped[1].offset, shaped[1].y_offset), (-400.0, 200.0));
        // mark 3 stacked onto mark 2: mark2(-400, 200) + (100-50, 250-0) = (-350, +450)
        assert_eq!((shaped[2].offset, shaped[2].y_offset), (-350.0, 450.0));

        // turning off mark disables marktobase while keeping mark2 relative to mark1
        let no_mark = shaper.shape(&['a', '\u{0301}', '\u{0304}'], &[(*b"mark", 0)]);
        assert_eq!((no_mark[1].offset, no_mark[1].y_offset), (0.0, 0.0));
        assert_eq!((no_mark[2].offset, no_mark[2].y_offset), (50.0, 250.0));

        // gpos tnum singlepos adjusts advance and x_place when enabled
        let normal_one = shaper.shape(&['1'], &[]);
        assert_eq!((normal_one[0].advance, normal_one[0].offset), (400.0, 0.0));
        let tabular_one = shaper.shape(&['1'], &[(*b"tnum", 1)]);
        assert_eq!(
            (tabular_one[0].advance, tabular_one[0].offset),
            (600.0, 100.0)
        );
    }

    #[test]
    fn gpos_mark_to_ligature_tracks_interleaved_component_marks() {
        // glyphs: 0=.notdef, 1='f'(base, 300), 2='i'(base, 300), 3=fi(lig, 600), 4=u+0301(mark, 0)
        let gdef = build_gdef_classes(&[0, 1, 1, 2, 3]);

        // gsub ligaturesubst (type 4, ignoremarks=0x0008): f + i -> fi (3)
        let mut lig_sub = Vec::new();
        let lig_cov = build_cov_f1(&[1]);
        let mut lig_set = Vec::new();
        push_u16(&mut lig_set, 1); // 1 ligature
        push_u16(&mut lig_set, 4); // offset to ligature table
        push_u16(&mut lig_set, 3); // ligglyph = 3
        push_u16(&mut lig_set, 2); // componentcount = 2
        push_u16(&mut lig_set, 2); // component[1] = glyph 2 ('i')
        let cov_off = 8_u16;
        let set_off = cov_off + lig_cov.len() as u16;
        push_u16(&mut lig_sub, 1);
        push_u16(&mut lig_sub, cov_off);
        push_u16(&mut lig_sub, 1);
        push_u16(&mut lig_sub, set_off);
        lig_sub.extend(lig_cov);
        lig_sub.extend(lig_set);
        let gsub = build_ot_layout(
            *b"latn",
            &[(*b"liga", vec![0])],
            &[(4, 0x0008, vec![lig_sub])],
        );

        // gpos markligpos (type 5): component 0 anchor=(150,700), component 1 anchor=(450,750)
        let mut ml = Vec::new();
        let mark_cov = build_cov_f1(&[4]);
        let lig_gpos_cov = build_cov_f1(&[3]);
        let mut mark_arr = Vec::new();
        push_u16(&mut mark_arr, 1);
        push_u16(&mut mark_arr, 0);
        push_u16(&mut mark_arr, 6);
        mark_arr.extend(build_anchor(50, 500));
        let mut lig_attach = Vec::new();
        push_u16(&mut lig_attach, 2);
        push_u16(&mut lig_attach, 6); // comp 0 anchor
        push_u16(&mut lig_attach, 12); // comp 1 anchor
        lig_attach.extend(build_anchor(150, 700));
        lig_attach.extend(build_anchor(450, 750));
        let mut lig_arr = Vec::new();
        push_u16(&mut lig_arr, 1);
        push_u16(&mut lig_arr, 4);
        lig_arr.extend(lig_attach);
        let off_mc = 12_u16;
        let off_lc = off_mc + mark_cov.len() as u16;
        let off_ma = off_lc + lig_gpos_cov.len() as u16;
        let off_la = off_ma + mark_arr.len() as u16;
        push_u16(&mut ml, 1);
        push_u16(&mut ml, off_mc);
        push_u16(&mut ml, off_lc);
        push_u16(&mut ml, 1);
        push_u16(&mut ml, off_ma);
        push_u16(&mut ml, off_la);
        ml.extend(mark_cov);
        ml.extend(lig_gpos_cov);
        ml.extend(mark_arr);
        ml.extend(lig_arr);
        let gpos = build_ot_layout(*b"latn", &[(*b"mark", vec![0])], &[(5, 0, vec![ml])]);

        let face = build_test_font(
            &[(b'f' as u16, 1), (b'i' as u16, 2), (0x0301, 4)],
            &[500, 300, 300, 600, 0],
            Some(gdef),
            Some(gsub),
            Some(gpos),
        );
        let shaper = Shaper::new(&face);
        // mark between f and i attaches to component 0; mark after i attaches to component 1
        let shaped = shaper.shape(&['f', '\u{0301}', 'i', '\u{0301}'], &[]);
        assert_eq!(shaped.len(), 3);
        assert_eq!(shaped[0].glyph, 3);
        // comp 0: (150 - 50 - 600, 700 - 500) = (-500, 200)
        assert_eq!((shaped[1].offset, shaped[1].y_offset), (-500.0, 200.0));
        // comp 1: (450 - 50 - 600, 750 - 500) = (-200, 250)
        assert_eq!((shaped[2].offset, shaped[2].y_offset), (-200.0, 250.0));
    }

    #[test]
    fn required_ligatures_form_in_latin_text_even_with_common_ligatures_off() {
        // glyphs: 0=.notdef, 1='a', 2='b', 3=ab under rlig alone, as icon fonts set them
        let mut lig_sub = Vec::new();
        let lig_cov = build_cov_f1(&[1]);
        let mut lig_set = Vec::new();
        push_u16(&mut lig_set, 1);
        push_u16(&mut lig_set, 4);
        push_u16(&mut lig_set, 3);
        push_u16(&mut lig_set, 2);
        push_u16(&mut lig_set, 2);
        let cov_off = 8_u16;
        let set_off = cov_off + lig_cov.len() as u16;
        push_u16(&mut lig_sub, 1);
        push_u16(&mut lig_sub, cov_off);
        push_u16(&mut lig_sub, 1);
        push_u16(&mut lig_sub, set_off);
        lig_sub.extend(lig_cov);
        lig_sub.extend(lig_set);
        let gsub = build_ot_layout(*b"latn", &[(*b"rlig", vec![0])], &[(4, 0, vec![lig_sub])]);
        let face = build_test_font(
            &[(b'a' as u16, 1), (b'b' as u16, 2)],
            &[500, 300, 300, 600],
            None,
            Some(gsub),
            None,
        );
        let shaper = Shaper::new(&face);
        let glyphs = |overrides: &[Feature]| -> Vec<u16> {
            shaper
                .shape(&['a', 'b'], overrides)
                .iter()
                .map(|glyph| glyph.glyph)
                .collect()
        };
        assert_eq!(glyphs(&[]), [3]);
        assert_eq!(glyphs(&[(*b"liga", 0), (*b"clig", 0)]), [3]);
    }

    fn build_single_sub_f2(pairs: &[(u16, u16)]) -> Vec<u8> {
        let mut sorted = pairs.to_vec();
        sorted.sort_by_key(|&(from, _)| from);
        let froms: Vec<u16> = sorted.iter().map(|&(f, _)| f).collect();
        let cov = build_cov_f1(&froms);
        let mut out = Vec::new();
        push_u16(&mut out, 2);
        push_u16(&mut out, (6 + sorted.len() * 2) as u16);
        push_u16(&mut out, sorted.len() as u16);
        for &(_, to) in &sorted {
            push_u16(&mut out, to);
        }
        out.extend(cov);
        out
    }

    #[test]
    fn a_feature_variation_swaps_a_features_lookups_where_its_conditions_hold() {
        let mut gsub = build_ot_layout(
            *b"DFLT",
            &[(*b"rvrn", vec![])],
            &[(1, 0, vec![build_single_sub_f2(&[(1, 2)])])],
        );
        gsub[2..4].copy_from_slice(&1_u16.to_be_bytes());
        // the header has no room for the offset of the variations, so everything moves by it
        gsub.splice(10..10, [0; 4]);
        for at in [4, 6, 8] {
            let offset = u16_at(&gsub, at).expect("offset") + 4;
            gsub[at..at + 2].copy_from_slice(&offset.to_be_bytes());
        }
        let variations = gsub.len() as u32;
        gsub[10..14].copy_from_slice(&variations.to_be_bytes());
        push_u32(&mut gsub, 0x0001_0000);
        push_u32(&mut gsub, 1);
        push_u32(&mut gsub, 16);
        push_u32(&mut gsub, 30);
        // one condition: the first axis from a half to its end
        push_u16(&mut gsub, 1);
        push_u32(&mut gsub, 6);
        for value in [1, 0, 0x2000, 0x4000] {
            push_u16(&mut gsub, value);
        }
        // the first feature is swapped for one that turns on the first lookup
        push_u32(&mut gsub, 0x0001_0000);
        push_u16(&mut gsub, 1);
        push_u16(&mut gsub, 0);
        push_u32(&mut gsub, 12);
        for value in [0, 1, 0] {
            push_u16(&mut gsub, value);
        }
        let lookups = |coordinates: &[f32]| {
            let swaps = feature_swaps(&gsub, 0, coordinates);
            feature_lookups(&gsub, (0, swaps), &[b"DFLT"], &[(*b"rvrn", 1)])
        };
        assert_eq!(lookups(&[]), []);
        assert_eq!(lookups(&[0.25]), []);
        assert_eq!(lookups(&[0.75]), [(0, (*b"rvrn", 1))]);
    }

    fn build_lig_sub_f1(first: u16, lig_gid: u16, rest: &[u16]) -> Vec<u8> {
        let cov = build_cov_f1(&[first]);
        let mut set = Vec::new();
        push_u16(&mut set, 1);
        push_u16(&mut set, 4);
        push_u16(&mut set, lig_gid);
        push_u16(&mut set, (rest.len() + 1) as u16);
        for &g in rest {
            push_u16(&mut set, g);
        }
        let mut out = Vec::new();
        push_u16(&mut out, 1);
        push_u16(&mut out, 8);
        push_u16(&mut out, 1);
        push_u16(&mut out, 8 + cov.len() as u16);
        out.extend(cov);
        out.extend(set);
        out
    }

    #[test]
    fn a_font_grows_a_run_only_so_far() {
        // lookup 0: 1 -> 3000 times 1
        let covered = build_cov_f1(&[1]);
        let mut multiple = Vec::new();
        for value in [1, 8, 1, 8 + covered.len() as u16] {
            push_u16(&mut multiple, value);
        }
        multiple.extend(&covered);
        push_u16(&mut multiple, 3000);
        (0..3000).for_each(|_| push_u16(&mut multiple, 1));
        // lookup 1: a context that applies lookup 0 to its one glyph ten thousand times
        let records = 10_000;
        let mut context = Vec::new();
        for value in [3, 1, records, 8 + records * 4] {
            push_u16(&mut context, value);
        }
        (0..records * 2).for_each(|_| push_u16(&mut context, 0));
        context.extend(&covered);
        let gsub = build_ot_layout(
            *b"latn",
            &[(*b"calt", vec![1])],
            &[(2, 0, vec![multiple]), (5, 0, vec![context])],
        );
        let face = build_test_font(&[(b'a' as u16, 1)], &[500, 500], None, Some(gsub), None);
        let shaper = Shaper::new(&face);
        let grown = 1 + GROWTH.1 / 2999 * 2999;
        for _ in 0..2 {
            assert_eq!(shaper.shape(&['a'], &[]).len(), grown);
        }
    }

    #[test]
    fn a_run_of_marks_is_looked_over_once() {
        let looked = Cell::new(0);
        let mut bases = Preceding::default();
        for index in 1..1000 {
            let found = bases.before(index, |at| {
                looked.set(looked.get() + 1);
                at == 3 || at == 500
            });
            let expected = match index {
                ..4 => None,
                4..501 => Some(3),
                _ => Some(500),
            };
            assert_eq!(found, expected);
        }
        assert_eq!(looked.get(), 999);
    }

    #[test]
    fn gsub_context_and_chained_context_formats_with_mark_skipping() {
        // 1='a', 2='b', 3='c', 4=mark(u+0301), 5='b_alt', 6='c_alt'
        let gdef = build_gdef_classes(&[0, 1, 1, 1, 3, 1, 1]);
        // lookup 0: single sub 2 -> 5
        let sub_b = build_single_sub_f2(&[(2, 5)]);
        // lookup 1: single sub 3 -> 6
        let sub_c = build_single_sub_f2(&[(3, 6)]);

        // lookup 2: type 6 format 3 (chained context coverage, ignoremarks=0x0008):
        // backtrack [1 ('a')], input [2 ('b')], lookahead [3 ('c')] -> apply lookup 0 at seq 0
        let bt_cov = build_cov_f1(&[1]);
        let in_cov = build_cov_f1(&[2]);
        let la_cov = build_cov_f1(&[3]);
        // header: fmt(2) + bt_cnt(2) + bt_off(2) + in_cnt(2) + in_off(2) + la_cnt(2) + la_off(2) + seq_cnt(2) + seq_rec(4) = 20
        let o_bt = 20_u16;
        let o_in = o_bt + bt_cov.len() as u16;
        let o_la = o_in + in_cov.len() as u16;
        let mut chain6 = Vec::new();
        push_u16(&mut chain6, 3); // format 3
        push_u16(&mut chain6, 1);
        push_u16(&mut chain6, o_bt);
        push_u16(&mut chain6, 1);
        push_u16(&mut chain6, o_in);
        push_u16(&mut chain6, 1);
        push_u16(&mut chain6, o_la);
        push_u16(&mut chain6, 1);
        push_u16(&mut chain6, 0);
        push_u16(&mut chain6, 0);
        chain6.extend(bt_cov);
        chain6.extend(in_cov);
        chain6.extend(la_cov);

        // lookup 3: type 5 format 3 (context coverage, ignoremarks=0x0008):
        // input [5 ('b_alt'), 3 ('c')] -> apply lookup 1 at seq 1
        let c5_cov0 = build_cov_f1(&[5]);
        let c5_cov1 = build_cov_f1(&[3]);
        // header: fmt(2) + glyph_cnt(2) + seq_cnt(2) + 2*off(4) + seq_rec(4) = 14
        let o_c0 = 14_u16;
        let o_c1 = o_c0 + c5_cov0.len() as u16;
        let mut ctx5 = Vec::new();
        push_u16(&mut ctx5, 3);
        push_u16(&mut ctx5, 2);
        push_u16(&mut ctx5, 1);
        push_u16(&mut ctx5, o_c0);
        push_u16(&mut ctx5, o_c1);
        push_u16(&mut ctx5, 1);
        push_u16(&mut ctx5, 1);
        ctx5.extend(c5_cov0);
        ctx5.extend(c5_cov1);

        let gsub = build_ot_layout(
            *b"latn",
            &[(*b"calt", vec![2, 3])],
            &[
                (1, 0, vec![sub_b]),
                (1, 0, vec![sub_c]),
                (6, 0x0008, vec![chain6]),
                (5, 0x0008, vec![ctx5]),
            ],
        );
        let face = build_test_font(
            &[
                (b'a' as u16, 1),
                (b'b' as u16, 2),
                (b'c' as u16, 3),
                (0x0301, 4),
            ],
            &[500, 500, 500, 500, 0, 500, 500],
            Some(gdef),
            Some(gsub),
            None,
        );
        let shaper = Shaper::new(&face);
        // marks between a, b, c are skipped by ignoremarks so both type 6 and type 5 match
        let shaped = shaper.shape(&['a', '\u{0301}', 'b', '\u{0301}', 'c'], &[]);
        let gids: Vec<u16> = shaped.iter().map(|g| g.glyph).collect();
        assert_eq!(gids, vec![1, 4, 5, 4, 6]);
        // without leading 'a', chained backtrack fails and neither substitution fires
        let unmatched = shaper.shape(&['b', 'c'], &[]);
        let ugids: Vec<u16> = unmatched.iter().map(|g| g.glyph).collect();
        assert_eq!(ugids, vec![2, 3]);
    }

    #[test]
    fn indic_devanagari_reph_prebase_matra_and_conjunct_stages() {
        // 1=ka, 2=ssa, 3=halant, 4=ra, 5=ya, 6=matra_i, 7=matra_e
        // 8=reph, 9=ka_half, 10=kssa, 11=ra_blwf, 12=ya_pstf, 13=ka_ra_blws, 14=ka_e_abvs, 15=ka_ya_psts
        let rphf = build_lig_sub_f1(4, 8, &[3]);
        let half = build_lig_sub_f1(1, 9, &[3]);
        let blwf = build_lig_sub_f1(3, 11, &[4]);
        let pstf = build_lig_sub_f1(3, 12, &[5]);
        let pres = build_lig_sub_f1(9, 10, &[2]);
        let blws = build_lig_sub_f1(1, 13, &[11]);
        let abvs = build_lig_sub_f1(1, 14, &[7]);
        let psts = build_lig_sub_f1(1, 15, &[12]);

        let gsub = build_ot_layout(
            *b"dev2",
            &[
                (*b"rphf", vec![0]),
                (*b"half", vec![1]),
                (*b"blwf", vec![2]),
                (*b"pstf", vec![3]),
                (*b"pres", vec![4]),
                (*b"blws", vec![5]),
                (*b"abvs", vec![6]),
                (*b"psts", vec![7]),
            ],
            &[
                (4, 0, vec![rphf]),
                (4, 0, vec![half]),
                (4, 0, vec![blwf]),
                (4, 0, vec![pstf]),
                (4, 0, vec![pres]),
                (4, 0, vec![blws]),
                (4, 0, vec![abvs]),
                (4, 0, vec![psts]),
            ],
        );
        let face = build_test_font(
            &[
                (0x0915, 1),
                (0x0937, 2),
                (0x094D, 3),
                (0x0930, 4),
                (0x092F, 5),
                (0x093F, 6),
                (0x0947, 7),
            ],
            &[500; 16],
            None,
            Some(gsub),
            None,
        );
        let shaper = Shaper::new(&face);
        let gids = |chars: &[char]| -> Vec<u16> {
            shaper.shape(chars, &[]).iter().map(|g| g.glyph).collect()
        };

        // reph + ka + pre-base matra i -> [matra_i(6), ka(1), reph(8)]
        assert_eq!(
            gids(&['\u{0930}', '\u{094D}', '\u{0915}', '\u{093F}']),
            vec![6, 1, 8]
        );
        // half + pres conjunct (kssa)
        assert_eq!(gids(&['\u{0915}', '\u{094D}', '\u{0937}']), vec![10]);
        // zwnj blocks half/pres and is stripped from final glyph stream
        assert_eq!(
            gids(&['\u{0915}', '\u{094D}', '\u{200C}', '\u{0937}']),
            vec![1, 3, 2]
        );
        // trailing halant + zwj requests half form
        assert_eq!(gids(&['\u{0915}', '\u{094D}', '\u{200D}']), vec![9]);
        // blwf + blws, abvs, pstf + psts
        assert_eq!(gids(&['\u{0915}', '\u{094D}', '\u{0930}']), vec![13]);
        assert_eq!(gids(&['\u{0915}', '\u{0947}']), vec![14]);
        assert_eq!(gids(&['\u{0915}', '\u{094D}', '\u{092F}']), vec![15]);
    }

    #[test]
    fn indic_devanagari_legacy_v1_deva_swaps_halant_consonant() {
        // v1 deva expects consonant before halant for blwf: ra(2) + halant(3) -> ra_v1(4)
        let blwf_v1 = build_lig_sub_f1(2, 4, &[3]);
        let gsub = build_ot_layout(*b"deva", &[(*b"blwf", vec![0])], &[(4, 0, vec![blwf_v1])]);
        let face = build_test_font(
            &[(0x0915, 1), (0x0930, 2), (0x094D, 3)],
            &[500, 600, 600, 400, 100],
            None,
            Some(gsub),
            None,
        );
        let shaper = Shaper::new(&face);
        let gids: Vec<u16> = shaper
            .shape(&['\u{0915}', '\u{094D}', '\u{0930}'], &[])
            .iter()
            .map(|g| g.glyph)
            .collect();
        assert_eq!(gids, vec![1, 4]);
    }

    #[test]
    fn glyph_offset_cache_rejects_recycled_pointer_with_different_sfnt_head() {
        let mut buf = vec![0x11_u8; 128];
        let shaped = [ShapedGlyph {
            glyph: 7,
            advance: 500.0,
            offset: 25.0,
            y_offset: 120.0,
            cluster: 0,
        }];
        cache_glyph_offsets(&buf, &[], &shaped, &[25.0]);
        let ptr = buf.as_ptr() as usize;
        let len = buf.len();
        let has_hit = |data: &[u8]| {
            let head = head_bytes::<64>(data, 0);
            GLYPH_OFFSETS.with(|table| {
                table.borrow().iter().any(|e| {
                    e.data_ptr == ptr
                        && e.data_len == len
                        && e.sfnt_head == head
                        && e.glyphs.as_slice() == [7]
                        && e.overrides.is_empty()
                })
            })
        };
        assert!(has_hit(&buf));

        // mutate sfnt header in place at the exact same pointer and length
        buf[0] = 0x22;
        assert!(
            !has_hit(&buf),
            "recycled buffer with different sfnt header must miss cache"
        );
    }
}
