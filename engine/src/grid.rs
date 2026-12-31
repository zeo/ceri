// the CSS Grid values a style carries: track lists with repeat(), minmax() and line names,
// template areas, and item placement; lists and areas are interned so Style stays Copy

use crate::css::{Length, parse_length, starts_with_ignore_case};
use crate::hashing::HashMap;
use crate::intern::Table;
use std::cell::RefCell;
use std::rc::Rc;

// one end of a track's size range
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Breadth {
    Length(Length),
    Fr(f32),
    Auto,
    MinContent,
    MaxContent,
    // fit-content(limit), as a maximum
    FitContent(Length),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TrackSize {
    pub(crate) min: Breadth,
    pub(crate) max: Breadth,
}

impl TrackSize {
    fn single(breadth: Breadth) -> Self {
        match breadth {
            // a flexible track has an automatic minimum
            Breadth::Fr(_) | Breadth::FitContent(_) => Self {
                min: Breadth::Auto,
                max: breadth,
            },
            _ => Self {
                min: breadth,
                max: breadth,
            },
        }
    }

    pub(crate) const AUTO: Self = Self {
        min: Breadth::Auto,
        max: Breadth::Auto,
    };
}

// repeat(auto-fill, ...) or repeat(auto-fit, ...), expanded once the grid's size is known
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AutoRepeat {
    pub(crate) fit: bool,
    // where the repeated tracks go among the explicit ones
    pub(crate) at: usize,
    pub(crate) tracks: Vec<TrackSize>,
}

// repeat(auto-fill, <line-names>+) inside a subgrid line-name list
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SubgridNameRepeat {
    // zero-based line index where the repeated bracket groups begin
    pub(crate) at: usize,
    // each entry holds the line names inside one bracketed <line-names> group
    pub(crate) groups: Vec<Vec<String>>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct TrackList {
    pub(crate) tracks: Vec<TrackSize>,
    pub(crate) repeat: Option<AutoRepeat>,
    // line names, each with the index of the line it names when auto repeats run once
    pub(crate) names: Vec<(usize, String)>,
    pub(crate) subgrid: bool,
    pub(crate) subgrid_repeat: Option<SubgridNameRepeat>,
    pub(crate) subgrid_lines: usize,
}

impl TrackList {
    // expands subgrid local line names for a subgrid spanning `span` parent tracks (`span + 1` lines)
    pub(crate) fn subgrid_line_names(&self, span: usize) -> Vec<(usize, String)> {
        let Some(repeat) = &self.subgrid_repeat else {
            return self
                .names
                .iter()
                .filter(|(line, _)| *line <= span)
                .cloned()
                .collect();
        };
        let group_len = repeat.groups.len().max(1);
        let fixed = self.subgrid_lines.saturating_sub(group_len);
        let count = ((span + 1).saturating_sub(fixed) / group_len).max(1);
        let added = count * group_len;
        let shift = added - group_len;
        let after_at = repeat.at + group_len;
        let mut out = Vec::with_capacity(self.names.len() + added);
        for (line, name) in &self.names {
            let mapped = if *line >= after_at {
                *line + shift
            } else {
                *line
            };
            if mapped <= span {
                out.push((mapped, name.clone()));
            }
        }
        let mut cursor = repeat.at;
        for _ in 0..count {
            for group in &repeat.groups {
                if cursor <= span {
                    for name in group {
                        out.push((cursor, name.clone()));
                    }
                }
                cursor += 1;
            }
        }
        out.sort_by_key(|(line, _)| *line);
        out
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Tracks(u32);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Areas(u32);

// a named area's rows and columns as zero-based, end-exclusive line ranges
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NamedArea {
    pub(crate) name: String,
    pub(crate) rows: (usize, usize),
    pub(crate) columns: (usize, usize),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AreaMap {
    pub(crate) areas: Vec<NamedArea>,
    pub(crate) rows: usize,
    pub(crate) columns: usize,
}

thread_local! {
    // a style's id is one past the table's, as zero stands for none
    static TRACK_LISTS: RefCell<Table<TrackList>> = RefCell::new(Table::new());
    static AREA_MAPS: RefCell<Table<AreaMap>> = RefCell::new(Table::new());
    static LINE_NAMES: RefCell<Table<str>> = RefCell::new(Table::new());
    static CONTAINER_NAMES: RefCell<HashMap<String, u32>> = RefCell::new(HashMap::default());
}

impl Tracks {
    pub(crate) const NONE: Self = Self(0);

    pub(crate) fn list(self) -> Rc<TrackList> {
        self.known().unwrap_or_default()
    }

    fn known(self) -> Option<Rc<TrackList>> {
        let id = self.0.checked_sub(1)?;
        TRACK_LISTS.with(|lists| lists.borrow().get(id))
    }

    pub(crate) fn is_subgrid(self) -> bool {
        self.known().is_some_and(|list| list.subgrid)
    }

    pub(crate) fn parse_auto(value: &str) -> Option<Self> {
        let parsed = Self::parse(value)?;
        (!parsed.is_subgrid()).then_some(parsed)
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        let key = value.trim();
        if key.eq_ignore_ascii_case("none") {
            return Some(Self::NONE);
        }
        if let Some(id) = TRACK_LISTS.with(|lists| lists.borrow().find(key)) {
            return Some(Self(id.wrapping_add(1)));
        }
        let list = Rc::new(parse_track_list(key)?);
        let id = TRACK_LISTS.with(|lists| lists.borrow_mut().insert(key, list));
        Some(Self(id.wrapping_add(1)))
    }
}

impl Areas {
    pub(crate) const NONE: Self = Self(0);

    pub(crate) fn map(self) -> Rc<AreaMap> {
        self.0
            .checked_sub(1)
            .and_then(|id| AREA_MAPS.with(|maps| maps.borrow().get(id)))
            .unwrap_or_default()
    }

    // grid-template-areas: quoted rows of names, with dots for empty cells
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let key = value.trim();
        if key.eq_ignore_ascii_case("none") {
            return Some(Self::NONE);
        }
        if let Some(id) = AREA_MAPS.with(|maps| maps.borrow().find(key)) {
            return Some(Self(id.wrapping_add(1)));
        }
        let rows = key
            .split(['"', '\''])
            .skip(1)
            .step_by(2)
            .map(area_cells)
            .collect::<Option<Vec<_>>>()?;
        let columns = rows.first()?.len();
        if columns == 0 || rows.iter().any(|row| row.len() != columns) {
            return None;
        }
        let mut areas: Vec<NamedArea> = Vec::new();
        for (row_index, row) in rows.iter().enumerate() {
            for (column_index, cell) in row.iter().enumerate() {
                if cell.chars().all(|character| character == '.') {
                    continue;
                }
                match areas.iter_mut().find(|area| area.name == *cell) {
                    Some(area) => {
                        area.rows.0 = area.rows.0.min(row_index);
                        area.rows.1 = area.rows.1.max(row_index + 1);
                        area.columns.0 = area.columns.0.min(column_index);
                        area.columns.1 = area.columns.1.max(column_index + 1);
                    }
                    None => areas.push(NamedArea {
                        name: cell.to_string(),
                        rows: (row_index, row_index + 1),
                        columns: (column_index, column_index + 1),
                    }),
                }
            }
        }
        // an area is one filled rectangle
        let filled = |area: &NamedArea| {
            rows[area.rows.0..area.rows.1]
                .iter()
                .flat_map(|row| &row[area.columns.0..area.columns.1])
                .all(|cell| *cell == area.name)
        };
        if !areas.iter().all(filled) {
            return None;
        }
        let map = AreaMap {
            areas,
            rows: rows.len(),
            columns,
        };
        let id = AREA_MAPS.with(|maps| maps.borrow_mut().insert(key, Rc::new(map)));
        Some(Self(id.wrapping_add(1)))
    }
}

// the cells of a row, where dots need no space around them to stand apart from a name
fn area_cells(row: &str) -> Option<Vec<&str>> {
    let mut cells = Vec::new();
    let mut rest = row.trim_start();
    while let Some(first) = rest.chars().next() {
        let named = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_') || !c.is_ascii();
        let end = match first {
            '.' => rest.find(|c| c != '.'),
            _ if named(first) => rest.find(|c| !named(c)),
            _ => return None,
        };
        let (cell, after) = rest.split_at(end.unwrap_or(rest.len()));
        cells.push(cell);
        rest = after.trim_start();
    }
    Some(cells)
}

// a container's name, whose id parsed sheets keep, so it always stands for the same name
pub(crate) fn intern_name(name: &str) -> u32 {
    CONTAINER_NAMES.with(|names| {
        let mut names = names.borrow_mut();
        if let Some(id) = names.get(name) {
            return *id;
        }
        let id = names.len() as u32;
        names.insert(name.to_string(), id);
        id
    })
}

// the name of a line a style places an item at
pub(crate) fn line_name(id: u32) -> Rc<str> {
    LINE_NAMES
        .with(|names| names.borrow().get(id))
        .unwrap_or_else(|| "".into())
}

// one side of an item's placement
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum GridLine {
    #[default]
    Auto,
    // a one-based line number, negative counting from the end of the explicit grid
    Line(i32),
    Span(u32),
    // a named line or area, and which occurrence of it
    Named(u32, i32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GridPlacement {
    pub(crate) start: GridLine,
    pub(crate) end: GridLine,
}

impl GridPlacement {
    pub(crate) const AUTO: Self = Self {
        start: GridLine::Auto,
        end: GridLine::Auto,
    };
}

pub(crate) fn parse_line(value: &str) -> Option<GridLine> {
    let words = crate::css::split_words(value);
    let (span, words) = match words.split_first() {
        Some((first, rest)) if first.eq_ignore_ascii_case("span") => (true, rest),
        _ => match words.split_last() {
            Some((last, rest)) if last.eq_ignore_ascii_case("span") => (true, rest),
            _ => (false, words.as_slice()),
        },
    };
    let mut number = None;
    let mut named = None;
    for word in words {
        if word.eq_ignore_ascii_case("auto") {
            return Some(GridLine::Auto);
        }
        if let Some(value) = crate::css::math::eval_integer(word) {
            number = Some(value);
        } else {
            named = Some(LINE_NAMES.with(|names| names.borrow_mut().insert(word, Rc::from(*word))));
        }
    }
    Some(match (span, named, number) {
        (true, None, number) => GridLine::Span(number.unwrap_or(1).max(1) as u32),
        // a named span counts lines of that name; the name alone reads as one
        (true, Some(_), number) => GridLine::Span(number.unwrap_or(1).max(1) as u32),
        (false, Some(name), number) => GridLine::Named(name, number.unwrap_or(1)),
        (false, None, Some(number)) if number != 0 => GridLine::Line(number),
        _ => return None,
    })
}

fn split_top_level_slash(text: &str) -> Option<(&str, &str)> {
    let mut depth = 0_usize;
    for (index, character) in text.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            '/' if depth == 0 => return Some((text[..index].trim(), text[index + 1..].trim())),
            _ => {}
        }
    }
    None
}

// grid-column, grid-row: start, optionally followed by a slash and the end
pub(crate) fn parse_placement(value: &str) -> Option<GridPlacement> {
    let (start_text, end_text) = match split_top_level_slash(value) {
        Some((s, e)) => (s, Some(e)),
        None => (value.trim(), None),
    };
    let start = parse_line(start_text)?;
    let end = match end_text {
        Some(end) => parse_line(end)?,
        // a lone name places the item on both of that area's edges
        None => match start {
            GridLine::Named(..) => start,
            _ => GridLine::Auto,
        },
    };
    Some(GridPlacement { start, end })
}

fn parse_breadth(value: &str) -> Option<Breadth> {
    let value = value.trim();
    Some(match value {
        "auto" => Breadth::Auto,
        "min-content" => Breadth::MinContent,
        "max-content" => Breadth::MaxContent,
        _ => {
            if let Some(number) = value.strip_suffix("fr") {
                let number = number.trim().parse::<f32>().ok()?;
                if number < 0.0 {
                    return None;
                }
                Breadth::Fr(number)
            } else if let Some(argument) = value
                .strip_prefix("fit-content(")
                .and_then(|rest| rest.strip_suffix(')'))
            {
                Breadth::FitContent(parse_length(argument)?)
            } else if let Some(flex) = crate::css::math::eval_flex(value) {
                Breadth::Fr(flex)
            } else {
                match parse_length(value)? {
                    Length::Auto => Breadth::Auto,
                    length => Breadth::Length(length),
                }
            }
        }
    })
}

fn parse_track_size(value: &str) -> Option<TrackSize> {
    if let Some(arguments) = value
        .strip_prefix("minmax(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let (minimum, maximum) = split_top_level_comma(arguments)?;
        let min = parse_breadth(minimum)?;
        // a flexible minimum is not allowed
        if matches!(min, Breadth::Fr(_)) {
            return None;
        }
        return Some(TrackSize {
            min,
            max: parse_breadth(maximum)?,
        });
    }
    parse_breadth(value).map(TrackSize::single)
}

fn split_top_level_comma(text: &str) -> Option<(&str, &str)> {
    let mut depth = 0;
    for (index, character) in text.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => return Some((text[..index].trim(), text[index + 1..].trim())),
            _ => {}
        }
    }
    None
}

// splits a track list into top-level tokens: sizes, functions and bracketed names
fn tokens(value: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut depth = 0;
    let mut start = None;
    for (index, character) in value.char_indices() {
        // a closing bracket ends a token and a line name begins one, spaced or not
        match character {
            '(' | '[' => {
                if depth == 0
                    && character == '['
                    && let Some(begin) = start.take()
                {
                    tokens.push(&value[begin..index]);
                }
                if depth == 0 && start.is_none() {
                    start = Some(index);
                }
                depth += 1;
            }
            ')' | ']' => {
                depth -= 1;
                if depth == 0
                    && let Some(begin) = start.take()
                {
                    tokens.push(&value[begin..=index]);
                }
            }
            whitespace if whitespace.is_whitespace() && depth == 0 => {
                if let Some(begin) = start.take() {
                    tokens.push(&value[begin..index]);
                }
            }
            _ => {
                if start.is_none() {
                    start = Some(index);
                }
            }
        }
    }
    if let Some(begin) = start {
        tokens.push(&value[begin..]);
    }
    tokens
}

fn parse_bracket_groups(mut rest: &str) -> Option<Vec<Vec<String>>> {
    let mut groups = Vec::new();
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let after_open = rest.strip_prefix('[')?;
        let close = after_open.find(']')?;
        let inside = &after_open[..close];
        if inside.contains('[') {
            return None;
        }
        let names = inside
            .split_ascii_whitespace()
            .map(str::to_string)
            .collect::<Vec<_>>();
        groups.push(names);
        rest = &after_open[close + 1..];
    }
    (!groups.is_empty()).then_some(groups)
}

// parses `subgrid [<line-name-list>]?` per css grid 2
fn parse_subgrid_track_list(mut rest: &str) -> Option<TrackList> {
    let mut list = TrackList {
        subgrid: true,
        ..TrackList::default()
    };
    let mut line = 0usize;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        if let Some(after_open) = rest.strip_prefix('[') {
            let close = after_open.find(']')?;
            let inside = &after_open[..close];
            if inside.contains('[') {
                return None;
            }
            for name in inside.split_ascii_whitespace() {
                list.names.push((line, name.to_string()));
            }
            line += 1;
            rest = &after_open[close + 1..];
            continue;
        }
        if starts_with_ignore_case(rest, "repeat(") {
            let after_open = &rest[7..];
            let mut depth = 1usize;
            let mut close = None;
            for (index, ch) in after_open.char_indices() {
                match ch {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(index);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let close = close?;
            let arguments = &after_open[..close];
            let (count_raw, body) = split_top_level_comma(arguments)?;
            let groups = parse_bracket_groups(body)?;
            let count_lower = count_raw.trim().to_ascii_lowercase();
            if count_lower == "auto-fill" {
                if list.subgrid_repeat.is_some() {
                    return None;
                }
                let group_len = groups.len();
                list.subgrid_repeat = Some(SubgridNameRepeat { at: line, groups });
                line += group_len;
            } else {
                let count = crate::css::math::eval_integer(&count_lower)
                    .filter(|&count| count > 0)? as usize;
                for _ in 0..count.min(10_000) {
                    for group in &groups {
                        for name in group {
                            list.names.push((line, name.clone()));
                        }
                        line += 1;
                    }
                }
            }
            rest = &after_open[close + 1..];
            continue;
        }
        return None;
    }
    list.subgrid_lines = line;
    Some(list)
}

fn parse_track_list(value: &str) -> Option<TrackList> {
    let trimmed = value.trim();
    if starts_with_ignore_case(trimmed, "subgrid")
        && trimmed
            .as_bytes()
            .get(7)
            .is_none_or(|byte| byte.is_ascii_whitespace() || *byte == b'[')
    {
        return parse_subgrid_track_list(&trimmed[7..]);
    }
    let mut list = TrackList::default();
    for token in tokens(value) {
        if let Some(names) = token
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            // lines past an auto repeat count its tracks once
            let line =
                list.tracks.len() + list.repeat.as_ref().map_or(0, |repeat| repeat.tracks.len());
            list.names.extend(
                names
                    .split_ascii_whitespace()
                    .map(|name| (line, name.to_string())),
            );
            continue;
        }
        // line names keep their case; sizes and functions do not
        let token = token.to_ascii_lowercase();
        let token = token.as_str();
        if let Some(arguments) = token
            .strip_prefix("repeat(")
            .and_then(|rest| rest.strip_suffix(')'))
        {
            let (count, body) = split_top_level_comma(arguments)?;
            let repeated = tokens(body)
                .into_iter()
                .filter(|token| !token.starts_with('['))
                .map(parse_track_size)
                .collect::<Option<Vec<_>>>()?;
            if repeated.is_empty() {
                return None;
            }
            match count {
                "auto-fill" | "auto-fit" => {
                    if list.repeat.is_some() {
                        return None;
                    }
                    list.repeat = Some(AutoRepeat {
                        fit: count == "auto-fit",
                        at: list.tracks.len(),
                        tracks: repeated,
                    });
                }
                count => {
                    let count =
                        crate::css::math::eval_integer(count).filter(|&count| count > 0)? as usize;
                    for _ in 0..count.min(10_000) {
                        list.tracks.extend_from_slice(&repeated);
                    }
                }
            }
            continue;
        }
        list.tracks.push(parse_track_size(token)?);
    }
    Some(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_lists_need_no_space_after_a_function_or_around_line_names() {
        let list = Tracks::parse("minmax(0,3fr)minmax(0,2fr)")
            .expect("unspaced functions should parse")
            .list();
        assert_eq!(list.tracks.len(), 2);
        let list = Tracks::parse("100px[mid]1fr")
            .expect("unspaced line names should parse")
            .list();
        assert_eq!((list.tracks.len(), list.names.len()), (2, 1));
        assert_eq!(list.names[0], (1, "mid".to_string()));
        let list = Tracks::parse("repeat(2,50px)auto")
            .expect("unspaced repeat should parse")
            .list();
        assert_eq!(list.tracks.len(), 3);
    }

    #[test]
    fn letters_past_ascii_are_not_cut_in_two() {
        for value in [
            "aaaaaa\u{e9}",
            "subgrid aaaaaa\u{e9}",
            "subgrid\u{e9}",
            "repea\u{20ac}(2, 1px)",
        ] {
            assert_eq!(Tracks::parse(value), None, "{value}");
        }
    }

    #[test]
    fn values_made_without_end_give_way_and_names_stay_apart() {
        let first = Tracks::parse("1.5px").expect("a track");
        let area = Areas::parse("'a'").expect("an area");
        let line = |name: &str| match parse_line(name) {
            Some(GridLine::Named(id, _)) => id,
            other => panic!("{other:?}"),
        };
        let start = line("start");
        assert_eq!(&*line_name(start), "start");
        let container = intern_name("start");
        for index in 0..5000 {
            Tracks::parse(&format!("{index}px")).expect("a track");
            Areas::parse(&format!("'a{index}'")).expect("an area");
            line(&format!("line{index}"));
        }
        assert_eq!(*first.list(), TrackList::default());
        assert_eq!(*area.map(), AreaMap::default());
        assert_eq!(&*line_name(start), "");
        assert_eq!(&*line_name(line("start")), "start");
        assert_eq!(intern_name("start"), container);
        let last = Tracks::parse("4999px").expect("a track").list();
        assert_eq!(last.tracks.len(), 1);
    }

    #[test]
    fn parses_track_lists_areas_and_placements() {
        let list = Tracks::parse("[full-start] 100px repeat(2, minmax(10px, 1fr)) [full-end] auto")
            .expect("track list should parse")
            .list();
        assert_eq!(list.tracks.len(), 4);
        assert_eq!(
            list.tracks[0],
            TrackSize::single(Breadth::Length(Length::px(100.0)))
        );
        assert_eq!(
            list.tracks[1],
            TrackSize {
                min: Breadth::Length(Length::px(10.0)),
                max: Breadth::Fr(1.0),
            }
        );
        assert_eq!(
            list.names,
            vec![(0, "full-start".to_string()), (3, "full-end".to_string())]
        );
        let fill = Tracks::parse("repeat(auto-fill, minmax(120px, 1fr))")
            .expect("auto-fill should parse")
            .list();
        assert!(
            fill.repeat
                .as_ref()
                .is_some_and(|repeat| !repeat.fit && repeat.at == 0)
        );
        let areas = Areas::parse("\"head head\" \"side main\"")
            .expect("areas should parse")
            .map();
        assert_eq!(areas.columns, 2);
        assert_eq!(
            areas.areas[0],
            NamedArea {
                name: "head".to_string(),
                rows: (0, 1),
                columns: (0, 2),
            }
        );
        let touching = Areas::parse("\"nav head head.\" \"nav main...side\"")
            .expect("dots apart from names")
            .map();
        assert_eq!(touching.columns, 4);
        assert_eq!(touching.areas[1].columns, (1, 3));
        assert_eq!(touching.areas[3].columns, (3, 4));
        for invalid in [
            "\"a b\" \"a\"",
            "\"a b\" \"b a\"",
            "\"a b a\"",
            "\"a / b\"",
        ] {
            assert_eq!(Areas::parse(invalid), None, "should reject {invalid}");
        }
        assert_eq!(
            parse_placement("2 / span 3"),
            Some(GridPlacement {
                start: GridLine::Line(2),
                end: GridLine::Span(3),
            })
        );
        assert!(matches!(
            parse_placement("main").map(|placement| placement.start),
            Some(GridLine::Named(..))
        ));
        assert_eq!(Tracks::parse("minmax(1fr, 2fr)"), None);
    }

    #[test]
    fn parses_subgrid_line_names_repeats_and_rejects_invalid_forms() {
        let bare = Tracks::parse("subgrid").expect("bare subgrid");
        assert!(bare.is_subgrid());
        assert!(bare.list().subgrid_line_names(3).is_empty());

        let named = Tracks::parse("SUBGRID [a] [b c] [] [d]").expect("named subgrid");
        assert!(named.is_subgrid());
        assert_eq!(
            named.list().subgrid_line_names(3),
            vec![
                (0, "a".to_string()),
                (1, "b".to_string()),
                (1, "c".to_string()),
                (3, "d".to_string()),
            ]
        );
        // excess line names beyond span + 1 lines are ignored
        assert_eq!(
            named.list().subgrid_line_names(2),
            vec![
                (0, "a".to_string()),
                (1, "b".to_string()),
                (1, "c".to_string()),
            ]
        );

        let adjacent = Tracks::parse("subgrid [x][y]").expect("adjacent brackets");
        assert_eq!(
            adjacent.list().subgrid_line_names(2),
            vec![(0, "x".to_string()), (1, "y".to_string())]
        );

        let counted = Tracks::parse("subgrid [head] repeat(2, [s] [e]) [tail]")
            .expect("counted subgrid repeat");
        assert_eq!(
            counted.list().subgrid_line_names(5),
            vec![
                (0, "head".to_string()),
                (1, "s".to_string()),
                (2, "e".to_string()),
                (3, "s".to_string()),
                (4, "e".to_string()),
                (5, "tail".to_string()),
            ]
        );

        let auto_fill = Tracks::parse("subgrid [start] repeat(auto-fill, [a] [b]) [end]")
            .expect("auto-fill subgrid repeat");
        assert_eq!(
            auto_fill.list().subgrid_line_names(5),
            vec![
                (0, "start".to_string()),
                (1, "a".to_string()),
                (2, "b".to_string()),
                (3, "a".to_string()),
                (4, "b".to_string()),
                (5, "end".to_string()),
            ]
        );

        for invalid in [
            "subgrid 100px",
            "subgrid [a] 1fr",
            "subgrid repeat(auto-fit, [a])",
            "subgrid repeat(0, [a])",
            "subgrid repeat(auto-fill, [a]) repeat(auto-fill, [b])",
            "subgrid [unclosed",
            "subgrid repeat(2, 10px)",
        ] {
            assert_eq!(Tracks::parse(invalid), None, "should reject {invalid}");
        }
        assert_eq!(Tracks::parse_auto("subgrid"), None);
    }
}
