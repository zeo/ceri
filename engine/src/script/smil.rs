// the animation elements of svg: animate, set, animateTransform and animateMotion. what they make
// of an attribute is written into the document, where layout and paint read it as any other, while
// the value the page gave it is kept here for script to read and write

use super::realm::Native;
use super::*;
use crate::css::Color;
use crate::dom::Namespace;
use crate::svg;

// how many intervals may start in one frame, which a ring of zero length elements would never end
const MAX_STARTS: usize = 2000;
// how often a page is looked at again while none of its animations is on show, in milliseconds
const UNSEEN_WAIT: u64 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Animate,
    Set,
    Transform,
    Motion,
}

impl Kind {
    fn of(name: &str) -> Option<Self> {
        Some(match name {
            "animate" => Self::Animate,
            "set" => Self::Set,
            _ if name.eq_ignore_ascii_case("animateTransform") => Self::Transform,
            _ if name.eq_ignore_ascii_case("animateMotion") => Self::Motion,
            _ => return None,
        })
    }
}

// a time of a begin or end list, in seconds
#[derive(Clone, Debug, PartialEq)]
enum Moment {
    At(f64),
    // when another animation, by its id, begins or ends
    Sync {
        id: String,
        ends: bool,
        offset: f64,
    },
    // when an event reaches an element, by its id, or the target
    Event {
        id: Option<String>,
        name: String,
        offset: f64,
    },
    Never,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Restart {
    Always,
    WhenNotActive,
    Never,
}

struct Animation {
    node: NodeId,
    kind: Kind,
    target: Option<NodeId>,
    attribute: String,
    begin: Vec<Moment>,
    end: Vec<Moment>,
    dur: Option<f64>,
    repeats: Option<f64>,
    repeat_dur: Option<f64>,
    restart: Restart,
    freezes: bool,
    // when it may begin and has to end, as far as that is known
    begins: Vec<f64>,
    ends: Vec<f64>,
    // the interval it is in or was in last
    interval: Option<(f64, f64)>,
    ended: bool,
    iteration: f64,
}

#[derive(Default)]
pub(super) struct Smil {
    animations: Vec<Animation>,
    // what each animated attribute was given by the page
    bases: HashMap<(NodeId, String), Option<String>>,
    scheduled: bool,
    // when the timeline began, on the clock of the page, and where a page has stopped it
    start: Option<u64>,
    paused: Option<f64>,
}

impl Smil {
    pub(super) fn forget(&mut self, gone: impl Fn(NodeId) -> bool) {
        self.animations.retain(|animation| !gone(animation.node));
        self.bases.retain(|(node, _), _| !gone(*node));
    }

    pub(super) fn is_empty(&self) -> bool {
        self.animations.is_empty()
    }
}

// a clock value in seconds: 1:02:03.5, 2:03, 90, 1.5s, 200ms, 2min or 1h
fn clock_value(text: &str) -> Option<f64> {
    let text = text.trim();
    let number = |text: &str| -> Option<f64> {
        let plain = text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.');
        text.parse::<f64>()
            .ok()
            .filter(|_| plain && !text.is_empty())
    };
    if text.contains(':') {
        let parts: Option<Vec<f64>> = text.split(':').map(number).collect();
        return match parts?[..] {
            [minutes, seconds] if seconds < 60.0 => Some(minutes * 60.0 + seconds),
            [hours, minutes, seconds] if minutes < 60.0 && seconds < 60.0 => {
                Some(hours * 3600.0 + minutes * 60.0 + seconds)
            }
            _ => None,
        };
    }
    for (unit, seconds) in [("ms", 0.001), ("min", 60.0), ("s", 1.0), ("h", 3600.0)] {
        if let Some(rest) = text.strip_suffix(unit) {
            return Some(number(rest)? * seconds);
        }
    }
    number(text)
}

fn offset(text: &str) -> Option<f64> {
    let text = text.trim();
    match text.as_bytes().first() {
        Some(b'+') => clock_value(&text[1..]),
        Some(b'-') => Some(-clock_value(&text[1..])?),
        _ => clock_value(text),
    }
}

fn moment(text: &str) -> Option<Moment> {
    let text = text.trim();
    if text == "indefinite" {
        return Some(Moment::Never);
    }
    if let Some(at) = offset(text) {
        return Some(Moment::At(at));
    }
    if !text.starts_with(|c: char| c.is_alphabetic() || c == '_') {
        return None;
    }
    // the sign of an offset has a clock value after it, where the dash of an id does not
    let (base, shift) = text
        .char_indices()
        .filter(|&(_, c)| matches!(c, '+' | '-'))
        .find_map(|(at, _)| Some((text[..at].trim(), offset(&text[at..])?)))
        .unwrap_or((text, 0.0));
    let (id, name) = match base.rsplit_once('.') {
        Some((id, name)) => (Some(id.replace('\\', "")), name),
        None => (None, base),
    };
    Some(match (id, name) {
        (Some(id), "begin" | "end") => Moment::Sync {
            id,
            ends: name == "end",
            offset: shift,
        },
        (id, name) => Moment::Event {
            id,
            name: name.to_string(),
            offset: shift,
        },
    })
}

fn moments(text: Option<&str>) -> Vec<Moment> {
    text.map(|text| text.split(';').filter_map(moment).collect())
        .unwrap_or_default()
}

// how far a cubic bezier from 0 to 1 has come where its x is
fn spline(points: [f64; 4], x: f64) -> f64 {
    let [x1, y1, x2, y2] = points;
    let along = |a: f64, b: f64, t: f64| {
        let u = 1.0 - t;
        3.0 * u * u * t * a + 3.0 * u * t * t * b + t * t * t
    };
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..30 {
        let middle = (low + high) / 2.0;
        if along(x1, x2, middle) < x {
            low = middle;
        } else {
            high = middle;
        }
    }
    along(y1, y2, (low + high) / 2.0)
}

// a value taken apart into its numbers and what stands between them
fn numbers_apart(text: &str) -> (Vec<f64>, Vec<String>) {
    let bytes = text.as_bytes();
    let (mut numbers, mut between) = (Vec::new(), vec![String::new()]);
    let mut at = 0;
    while at < bytes.len() {
        let mut end = at;
        let mut digits = false;
        if matches!(bytes[end], b'+' | b'-') {
            end += 1;
        }
        let mut dotted = false;
        while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.' && !dotted) {
            digits |= bytes[end].is_ascii_digit();
            dotted |= bytes[end] == b'.';
            end += 1;
        }
        if digits && matches!(bytes.get(end), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
            let from = end + 1 + sign;
            let exponent = bytes[from.min(bytes.len())..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            if exponent > 0 {
                end = from + exponent;
            }
        }
        if digits && let Ok(number) = text[at..end].parse::<f64>() {
            numbers.push(number);
            between.push(String::new());
            at = end;
        } else {
            let length = text[at..].chars().next().map_or(1, char::len_utf8);
            between
                .last_mut()
                .expect("there is always a last one")
                .push_str(&text[at..at + length]);
            at += length;
        }
    }
    (numbers, between)
}

// two values of one form, number by number, with only their spaces and commas left to differ
fn matched(from: &str, to: &str) -> Option<(Vec<f64>, Vec<f64>, Vec<String>)> {
    let ((a, left), (b, right)) = (numbers_apart(from), numbers_apart(to));
    let bare = |text: &String| -> String {
        text.chars()
            .filter(|c| !c.is_whitespace() && *c != ',')
            .collect()
    };
    let same =
        a.len() == b.len() && !a.is_empty() && left.iter().map(bare).eq(right.iter().map(bare));
    if !same {
        return None;
    }
    // two numbers that touched, as in 10-5, may no longer be told apart by a sign
    let joints = left.len() - 1;
    let between = left
        .into_iter()
        .enumerate()
        .map(
            |(at, text)| match text.is_empty() && at > 0 && at < joints {
                true => " ".to_string(),
                false => text,
            },
        )
        .collect();
    Some((a, b, between))
}

fn put_together(numbers: &[f64], between: &[String]) -> String {
    let mut text = between[0].clone();
    for (number, after) in numbers.iter().zip(&between[1..]) {
        text.push_str(&((number * 1e6).round() / 1e6).to_string());
        text.push_str(after);
    }
    text
}

fn color_of(text: &str) -> Option<Color> {
    // a number alone is no colour, however the parser takes it
    let first = text.trim().chars().next()?;
    (first == '#' || first.is_ascii_alphabetic())
        .then(|| crate::css::parse_color(text.trim()))
        .flatten()
}

// the value a part of the way from one to another, none where there is nothing between them
fn between(from: &str, to: &str, part: f64) -> Option<String> {
    if let (Some(a), Some(b)) = (color_of(from), color_of(to)) {
        let mix = |a: u8, b: u8| (f64::from(a) + (f64::from(b) - f64::from(a)) * part).round();
        return Some(format!(
            "rgba({},{},{},{})",
            mix(a.red, b.red),
            mix(a.green, b.green),
            mix(a.blue, b.blue),
            mix(a.alpha, b.alpha) / 255.0
        ));
    }
    let (a, b, joints) = matched(from, to)?;
    let numbers: Vec<f64> = a.iter().zip(&b).map(|(a, b)| a + (b - a) * part).collect();
    Some(put_together(&numbers, &joints))
}

fn plus(base: &str, more: &str, times: f64) -> Option<String> {
    if let (Some(a), Some(b)) = (color_of(base), color_of(more)) {
        let sum = |a: u8, b: u8| {
            (f64::from(a) + f64::from(b) * times)
                .clamp(0.0, 255.0)
                .round()
        };
        return Some(format!(
            "rgb({},{},{})",
            sum(a.red, b.red),
            sum(a.green, b.green),
            sum(a.blue, b.blue)
        ));
    }
    let (a, b, joints) = matched(base, more)?;
    let numbers: Vec<f64> = a.iter().zip(&b).map(|(a, b)| a + b * times).collect();
    Some(put_together(&numbers, &joints))
}

// a transform's numbers, with those it leaves out
fn transform_numbers(kind: &str, text: &str) -> Option<Vec<f64>> {
    let mut numbers: Vec<f64> = numbers_apart(text).0;
    let wanted = match (kind, numbers.len()) {
        (_, 0) => return None,
        ("translate" | "scale", _) => 2,
        ("rotate", _) => 3,
        _ => 1,
    };
    let filler = if kind == "scale" { numbers[0] } else { 0.0 };
    numbers.resize(wanted, filler);
    Some(numbers)
}

fn list(text: &str) -> Vec<String> {
    let mut values: Vec<String> = text.split(';').map(|it| it.trim().to_string()).collect();
    if values.last().is_some_and(String::is_empty) {
        values.pop();
    }
    values
}

// whether an attribute is one the svg standard has animations act on. a handler, an inline style
// or an id written by one would be a way around what checks markup for scripts
fn animates(attribute: &str) -> bool {
    let handler = attribute
        .get(..2)
        .is_some_and(|start| start.eq_ignore_ascii_case("on"));
    !handler && !attribute.is_empty() && !matches!(attribute, "id" | "style" | "lang" | "tabindex")
}

// an address that runs a script, however it is spaced
fn runs_script(address: &str) -> bool {
    let mut letters = address
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'));
    "javascript:".chars().all(|wanted| {
        letters
            .next()
            .is_some_and(|c| c.eq_ignore_ascii_case(&wanted))
    })
}

// where in a list of values a part of the simple duration falls: the value before, the one after
// and how far between them
fn segment(
    count: usize,
    part: f64,
    discrete: bool,
    key_times: &[f64],
    key_splines: &[[f64; 4]],
) -> (usize, usize, f64) {
    let last = count - 1;
    if last == 0 {
        return (0, 0, 0.0);
    }
    if discrete {
        let at = match key_times.len() == count {
            true => key_times
                .iter()
                .rposition(|&time| time <= part)
                .unwrap_or(0),
            false => ((part * count as f64) as usize).min(last),
        };
        return (at, at, 0.0);
    }
    if part >= 1.0 {
        return (last, last, 0.0);
    }
    let (at, along) = if key_times.len() == count {
        let at = key_times[..last]
            .iter()
            .rposition(|&time| time <= part)
            .unwrap_or(0);
        let span = key_times[at + 1] - key_times[at];
        let along = if span > 0.0 {
            (part - key_times[at]) / span
        } else {
            1.0
        };
        (at, along.clamp(0.0, 1.0))
    } else {
        let place = part * last as f64;
        (place as usize, place.fract())
    };
    let along = key_splines
        .get(at)
        .map_or(along, |&points| spline(points, along));
    (at, at + 1, along)
}

impl Animation {
    // how long an interval lasts that nothing ends early
    fn lasts(&self) -> f64 {
        let simple = self.dur.unwrap_or(f64::INFINITY);
        let repeated = self.repeats.map(|count| match simple.is_finite() {
            true => simple * count,
            false => simple,
        });
        match (repeated, self.repeat_dur) {
            (None, None) => simple,
            (Some(length), None) | (None, Some(length)) => length,
            (Some(first), Some(second)) => first.min(second),
        }
    }

    // where the interval it was in at a time leaves it: how often it has repeated, and what part
    // of the simple duration is over
    fn progress(&self, now: f64) -> Option<(f64, f64)> {
        let (begin, end) = self.interval?;
        let over = now >= end;
        if now < begin || over && !self.freezes {
            return None;
        }
        let gone = now.min(end) - begin;
        let Some(simple) = self.dur.filter(|simple| *simple > 0.0) else {
            return Some((0.0, 0.0));
        };
        let turns = gone / simple;
        let (times, part) = (turns.floor(), turns.fract());
        // one that ends as a repeat does shows its last value and not its first
        match over && part < 1e-9 && times > 0.0 {
            true => Some((times - 1.0, 1.0)),
            false => Some((times, part)),
        }
    }
}

impl ScriptRuntime {
    fn smil_now(&self) -> f64 {
        let start = self.smil.start.unwrap_or(self.clock);
        self.smil
            .paused
            .unwrap_or_else(|| self.clock.saturating_sub(start) as f64 / 1000.0)
    }

    // takes up the animation elements that have come into the document since the last look
    pub(super) fn start_smil(&mut self) {
        let new = {
            let mut document = self.document.borrow_mut();
            if document.has_new_animations() {
                document.take_new_animations()
            } else {
                Vec::new()
            }
        };
        for node in new {
            self.read_animation(node);
        }
        if !self.smil.is_empty() && !self.smil.scheduled && self.smil.paused.is_none() {
            self.schedule_smil(self.frame_interval);
        }
    }

    fn schedule_smil(&mut self, wait: u64) {
        self.smil.scheduled = true;
        self.tasks.push(ScheduledTask {
            id: 0,
            due: self.clock.saturating_add(wait),
            asked: 0,
            chain: 0,
            callback: Value::builtin(Builtin::native(Native::SmilFrame)),
            arguments: Vec::new(),
            kind: TaskKind::AnimationFrame,
            handle: None,
        });
    }

    fn read_animation(&mut self, node: NodeId) {
        let document = self.document.borrow();
        let Some(element) = document.element(node) else {
            return;
        };
        let Some(kind) = Kind::of(&element.name).filter(|_| element.namespace == Namespace::Svg)
        else {
            return;
        };
        let text = |name: &str| element.attr(name).map(str::trim);
        let begin = match text("begin") {
            Some(times) => moments(Some(times)),
            None => vec![Moment::At(0.0)],
        };
        let end = moments(text("end"));
        let fixed = |list: &[Moment]| -> Vec<f64> {
            list.iter()
                .filter_map(|moment| match moment {
                    Moment::At(at) => Some(*at),
                    _ => None,
                })
                .collect()
        };
        let attribute = match kind {
            Kind::Transform => text("attributeName").unwrap_or("transform").to_string(),
            Kind::Motion => "transform".to_string(),
            _ => text("attributeName").unwrap_or_default().to_string(),
        };
        let animation = Animation {
            node,
            kind,
            target: None,
            attribute,
            begins: fixed(&begin),
            ends: fixed(&end),
            begin,
            end,
            dur: text("dur").and_then(clock_value).filter(|dur| *dur > 0.0),
            repeats: match text("repeatCount") {
                Some("indefinite") => Some(f64::INFINITY),
                count => count
                    .and_then(|count| count.parse::<f64>().ok())
                    .filter(|count| *count > 0.0),
            },
            repeat_dur: match text("repeatDur") {
                Some("indefinite") => Some(f64::INFINITY),
                length => length.and_then(clock_value),
            },
            restart: match text("restart") {
                Some("whenNotActive") => Restart::WhenNotActive,
                Some("never") => Restart::Never,
                _ => Restart::Always,
            },
            freezes: text("fill") == Some("freeze"),
            interval: None,
            ended: false,
            iteration: 0.0,
        };
        drop(document);
        self.smil.start.get_or_insert(self.clock);
        // one that is there twice, as after a change to it, goes on from where it was
        let held = &mut self.smil.animations;
        match held.iter_mut().find(|held| held.node == node) {
            Some(held) => {
                let (interval, ended) = (held.interval, held.ended);
                *held = Animation {
                    interval,
                    ended,
                    iteration: held.iteration,
                    ..animation
                };
            }
            None => held.push(animation),
        }
    }

    // an attribute of an animation element was written
    pub(super) fn animation_changed(&mut self, node: NodeId) {
        if self.smil.animations.iter().any(|held| held.node == node) {
            self.read_animation(node);
            self.start_smil();
        }
    }

    fn animation_target(&self, node: NodeId) -> Option<NodeId> {
        let document = self.document.borrow();
        match document.element(node).and_then(svg::href) {
            Some(reference) => {
                let id = reference.trim().strip_prefix('#')?;
                let root = document.tree_root(node);
                document
                    .descendants(root)
                    .find(|&found| document.attribute(found, "id") == Some(id))
            }
            None => document.parent_element(node),
        }
    }

    // begins and ends intervals up to now, in the order they come, as one may begin another
    fn step_intervals(&mut self, now: f64) -> Vec<(NodeId, &'static str)> {
        let ids: Vec<Option<String>> = {
            let document = self.document.borrow();
            (self.smil.animations.iter())
                .map(|held| document.attribute(held.node, "id").map(str::to_string))
                .collect()
        };
        let mut told = Vec::new();
        for _ in 0..MAX_STARTS {
            let next = (self.smil.animations.iter().enumerate())
                .filter_map(|(at, held)| {
                    let from = match (held.interval, held.restart) {
                        (Some(_), Restart::Never) => return None,
                        (Some((begin, _)), Restart::Always) => begin,
                        (Some((_, end)), Restart::WhenNotActive) => end,
                        (None, _) => f64::NEG_INFINITY,
                    };
                    let later = |begin: &f64| match held.interval {
                        Some((begun, _)) => *begin > begun && *begin >= from,
                        None => true,
                    };
                    let begin = (held.begins.iter().copied())
                        .filter(|begin| *begin <= now && later(begin))
                        .min_by(f64::total_cmp)?;
                    Some((at, begin))
                })
                .min_by(|a, b| a.1.total_cmp(&b.1));
            let Some((at, begin)) = next else {
                break;
            };
            let held = &mut self.smil.animations[at];
            let full = begin + held.lasts();
            let end = (held.ends.iter().copied())
                .filter(|end| *end > begin)
                .min_by(f64::total_cmp)
                .map_or(full, |end| end.min(full));
            // an end list whose times are all past keeps an interval from beginning
            let barred = !held.end.is_empty()
                && !held.ends.is_empty()
                && held.ends.iter().all(|end| *end <= begin)
                && held.end.iter().all(|end| matches!(end, Moment::At(_)));
            held.interval = Some((begin, if barred { begin } else { end }));
            held.ended = false;
            held.iteration = 0.0;
            if barred {
                continue;
            }
            told.push((held.node, "beginEvent"));
            if let Some(id) = ids[at].clone() {
                self.tell_dependants(&id, begin, end);
            }
        }
        for held in &mut self.smil.animations {
            let Some((begin, end)) = held.interval else {
                continue;
            };
            if !held.ended && now >= end && end > begin {
                held.ended = true;
                told.push((held.node, "endEvent"));
            } else if let Some((iteration, _)) = held.progress(now)
                && !held.ended
                && iteration > held.iteration
            {
                held.iteration = iteration;
                told.push((held.node, "repeatEvent"));
            }
            // times that are over and done with are of no more use
            held.begins.retain(|at| *at >= begin);
        }
        told
    }

    fn tell_dependants(&mut self, wanted: &str, begin: f64, end: f64) {
        for held in &mut self.smil.animations {
            let heard = |list: &[Moment]| -> Vec<f64> {
                list.iter()
                    .filter_map(|moment| match moment {
                        Moment::Sync { id, ends, offset } if id == wanted => {
                            let at = if *ends { end } else { begin };
                            at.is_finite().then_some(at + offset)
                        }
                        _ => None,
                    })
                    .collect()
            };
            let (begins, ends) = (heard(&held.begin), heard(&held.end));
            held.begins.extend(begins);
            held.ends.extend(ends);
        }
    }

    // an event some begin or end list waits for
    pub(super) fn note_smil_event(&mut self, target: NodeId, event: &str) {
        let waits = |list: &[Moment]| {
            list.iter()
                .any(|moment| matches!(moment, Moment::Event { name, .. } if name == event))
        };
        if !(self.smil.animations.iter()).any(|held| waits(&held.begin) || waits(&held.end)) {
            return;
        }
        let now = self.smil_now();
        let chain: Vec<NodeId> = {
            let document = self.document.borrow();
            std::iter::once(target)
                .chain(document.ancestors(target))
                .collect()
        };
        let heard: Vec<(usize, Vec<f64>, Vec<f64>)> = (self.smil.animations.iter().enumerate())
            .map(|(at, held)| {
                let own = self.animation_target(held.node);
                let document = self.document.borrow();
                let times = |list: &[Moment]| -> Vec<f64> {
                    list.iter()
                        .filter_map(|moment| match moment {
                            Moment::Event { id, name, offset } if name == event => {
                                let hit = match id {
                                    Some(id) => chain.iter().any(|&node| {
                                        document.attribute(node, "id") == Some(id.as_str())
                                    }),
                                    None => own.is_some_and(|own| chain.contains(&own)),
                                };
                                hit.then_some(now + offset)
                            }
                            _ => None,
                        })
                        .collect()
                };
                (at, times(&held.begin), times(&held.end))
            })
            .collect();
        for (at, begins, ends) in heard {
            let held = &mut self.smil.animations[at];
            held.begins.extend(begins);
            if let (Some((begin, end)), Some(&stop)) = (&mut held.interval, ends.first())
                && stop > *begin
            {
                *end = end.min(stop);
            }
            held.ends.extend(ends);
        }
        self.start_smil();
    }

    // one frame of every animation
    pub(super) fn step_smil(&mut self) -> Result<Value, ScriptError> {
        self.smil.scheduled = false;
        let now = self.smil_now();
        let told = self.step_intervals(now);
        for at in 0..self.smil.animations.len() {
            let node = self.smil.animations[at].node;
            let there = self.document.borrow().is_connected(node);
            let target = self.animation_target(node).filter(|&target| {
                there
                    && self
                        .document
                        .borrow()
                        .element(target)
                        .is_some_and(|element| {
                            element.namespace == Namespace::Svg && element.name != "script"
                        })
            });
            self.smil.animations[at].target = target;
        }
        self.show_animations(now);
        for (node, kind) in told {
            if self.has_listeners(ListenerTarget::Node(node)) {
                self.dispatch_event(node, kind)?;
            }
        }
        let connected = {
            let document = self.document.borrow();
            let connected = |node: &NodeId| document.is_connected(*node);
            (self.smil.animations.iter()).any(|held| connected(&held.node))
        };
        // nothing moves once every animation has ended and none is to begin
        let goes_on = connected
            && self.smil.paused.is_none()
            && self.smil.animations.iter().any(|held| {
                // a value set for good needs no more frames
                let moves = held.kind != Kind::Set && held.dur.is_some();
                let running =
                    (held.interval).is_some_and(|(_, end)| end > now && (end.is_finite() || moves));
                running || held.begins.iter().any(|begin| *begin > now)
            });
        if goes_on && !self.smil.scheduled {
            let still = (self.smil.animations.iter()).all(|held| {
                held.interval.is_none_or(|(_, end)| end <= now)
                    || held
                        .target
                        .is_none_or(|target| self.svg_root_is_hidden(target))
            });
            let wait = if still {
                UNSEEN_WAIT
            } else {
                self.frame_interval
            };
            self.schedule_smil(wait);
        }
        Ok(Value::Undefined)
    }

    fn svg_root_is_hidden(&self, node: NodeId) -> bool {
        let root = {
            let document = self.document.borrow();
            std::iter::once(node)
                .chain(document.ancestors(node))
                .filter(|&at| {
                    document.element(at).is_some_and(|element| {
                        element.namespace == Namespace::Svg && element.name == "svg"
                    })
                })
                .last()
        };
        root.is_none_or(|root| self.layout_inputs.is_some() && self.node_boxes(root).is_empty())
    }

    // works out every animated attribute, each from the animations that act on it in the order
    // they began, and writes those that differ from what is shown
    fn show_animations(&mut self, now: f64) {
        let mut acting: Vec<(f64, usize)> = (self.smil.animations.iter().enumerate())
            .filter_map(|(at, held)| {
                held.progress(now)?;
                Some((held.interval?.0, at))
            })
            .collect();
        acting.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut shown: HashMap<(NodeId, String), String> = HashMap::default();
        for (_, at) in acting {
            let held = &self.smil.animations[at];
            let Some(target) = held.target.filter(|_| animates(&held.attribute)) else {
                continue;
            };
            let key = (target, held.attribute.clone());
            let base = self.smil_base(&key);
            let under = shown.get(&key).cloned().or(base);
            if let Some(value) = self.animation_value(held, now, under)
                && !(held.attribute.ends_with("href") && runs_script(&value))
            {
                shown.insert(key, value);
            }
        }
        let over: Vec<(NodeId, String)> = (self.smil.bases.keys())
            .filter(|key| !shown.contains_key(*key))
            .cloned()
            .collect();
        for key in over {
            let base = self.smil.bases.remove(&key).flatten();
            self.show_attribute(&key, base);
        }
        for (key, value) in shown {
            if !self.smil.bases.contains_key(&key) {
                let base = self.smil_base(&key);
                self.smil.bases.insert(key.clone(), base);
            }
            self.show_attribute(&key, Some(value));
        }
    }

    // what the page gave an attribute, whatever an animation shows in its place
    pub(super) fn smil_base(&self, key: &(NodeId, String)) -> Option<String> {
        match self.smil.bases.get(key) {
            Some(base) => base.clone(),
            None => (self.document.borrow())
                .attribute(key.0, &key.1)
                .map(str::to_string),
        }
    }

    // the page's own value of an attribute that is animated, and none for one that is not
    pub(super) fn animated_base(&self, node: NodeId, name: &str) -> Option<Option<String>> {
        if self.smil.bases.is_empty() {
            return None;
        }
        (self.smil.bases.iter())
            .find(|((held, attribute), _)| *held == node && attribute.eq_ignore_ascii_case(name))
            .map(|(_, base)| base.clone())
    }

    // keeps what the page writes to an animated attribute until the animation lets go of it
    pub(super) fn write_animated(
        &mut self,
        node: NodeId,
        name: &str,
        value: Option<String>,
    ) -> bool {
        let held = (self.smil.bases.iter_mut())
            .find(|((held, attribute), _)| *held == node && attribute.eq_ignore_ascii_case(name));
        match held {
            Some((_, base)) => {
                *base = value;
                true
            }
            None => false,
        }
    }

    fn show_attribute(&mut self, (node, name): &(NodeId, String), value: Option<String>) {
        let mut document = self.document.borrow_mut();
        if document.attribute(*node, name) != value.as_deref() {
            document.show_attribute(*node, name, value);
        }
    }

    fn animation_value(&self, held: &Animation, now: f64, under: Option<String>) -> Option<String> {
        let (iteration, part) = held.progress(now)?;
        let document = self.document.borrow();
        let element = document.element(held.node)?;
        let text = |name: &str| element.attr(name);
        if held.kind == Kind::Set {
            return text("to").map(str::to_string);
        }
        let numbers = |name: &str| -> Vec<f64> {
            text(name)
                .map(|text| {
                    let words = text.split(';').map(str::trim);
                    words.filter_map(|word| word.parse().ok()).collect()
                })
                .unwrap_or_default()
        };
        let mut discrete = text("calcMode") == Some("discrete");
        let key_times = numbers("keyTimes");
        let splines: Vec<[f64; 4]> = match text("calcMode") {
            Some("spline") => text("keySplines")
                .unwrap_or_default()
                .split(';')
                .filter_map(|curve| <[f64; 4]>::try_from(numbers_apart(curve).0).ok())
                .collect(),
            _ => Vec::new(),
        };
        if held.kind == Kind::Motion {
            let place =
                self.motion_place(&document, held.node, part, discrete, &key_times, &splines)?;
            return Some(match under {
                Some(under) => format!("{place} {under}"),
                None => place,
            });
        }
        let transform = (held.kind == Kind::Transform).then(|| text("type").unwrap_or("translate"));
        let mut adds = text("additive") == Some("sum");
        let base = under.clone();
        let values = match (text("values"), text("from"), text("to"), text("by")) {
            (Some(values), ..) => list(values),
            (_, Some(from), Some(to), _) => vec![from.trim().to_string(), to.trim().to_string()],
            (_, Some(from), None, Some(by)) => {
                let (from, by) = (from.trim(), by.trim());
                vec![from.to_string(), plus(from, by, 1.0)?]
            }
            // to an end from wherever the attribute stands, which adds nothing to anything
            (_, None, Some(to), _) => {
                adds = false;
                let from = match transform {
                    Some(_) => None,
                    None => base.clone(),
                };
                let from = from.or_else(|| {
                    let (count, joints) = numbers_apart(to);
                    let still = if transform == Some("scale") { 1.0 } else { 0.0 };
                    (!count.is_empty()).then(|| put_together(&vec![still; count.len()], &joints))
                });
                match from {
                    Some(from) => vec![from, to.trim().to_string()],
                    None => vec![to.trim().to_string()],
                }
            }
            (_, None, None, Some(by)) => {
                adds = true;
                let (count, joints) = numbers_apart(by);
                let still = if transform == Some("scale") { 1.0 } else { 0.0 };
                vec![
                    put_together(&vec![still; count.len()], &joints),
                    by.trim().to_string(),
                ]
            }
            _ => return None,
        };
        if values.is_empty() {
            return None;
        }
        let accumulates = text("accumulate") == Some("sum") && iteration > 0.0;
        if let Some(kind) = transform {
            let lists: Option<Vec<Vec<f64>>> = values
                .iter()
                .map(|value| transform_numbers(kind, value))
                .collect();
            let lists = lists?;
            let (from, to, along) = segment(lists.len(), part, discrete, &key_times, &splines);
            let last = &lists[lists.len() - 1];
            let numbers: Vec<String> = (lists[from].iter().zip(&lists[to]).zip(last))
                .map(|((a, b), last)| {
                    let mut number = a + (b - a) * along;
                    if accumulates {
                        number += last * iteration;
                    }
                    ((number * 1e6).round() / 1e6).to_string()
                })
                .collect();
            let value = format!("{kind}({})", numbers.join(" "));
            return Some(match under.filter(|_| adds) {
                Some(under) => format!("{under} {value}"),
                None => value,
            });
        }
        let (mut from, mut to, mut along) =
            segment(values.len(), part, discrete, &key_times, &splines);
        let mut value = match from == to {
            true => Some(values[from].clone()),
            false => between(&values[from], &values[to], along),
        };
        if value.is_none() {
            // words have nothing between them and take turns
            discrete = true;
            (from, to, along) = segment(values.len(), part, discrete, &key_times, &splines);
            value = Some(values[from].clone());
        }
        debug_assert!(!discrete || from == to && along == 0.0);
        let mut value = value?;
        if accumulates && let Some(sum) = plus(&value, &values[values.len() - 1], iteration) {
            value = sum;
        }
        if adds
            && let Some(under) = &under
            && let Some(sum) = plus(under, &value, 1.0)
        {
            value = sum;
        }
        Some(value)
    }

    // where animateMotion has brought its target, as a transform
    fn motion_place(
        &self,
        document: &Document,
        node: NodeId,
        part: f64,
        discrete: bool,
        key_times: &[f64],
        splines: &[[f64; 4]],
    ) -> Option<String> {
        let element = document.element(node)?;
        let text = |name: &str| element.attr(name);
        let points = |text: &str| numbers_apart(text).0;
        let mpath = document.element_children(node).find_map(|child| {
            let child = document
                .element(child)
                .filter(|child| child.name == "mpath")?;
            let id = svg::href(child)?.trim().strip_prefix('#')?;
            let root = document.tree_root(node);
            (document.descendants(root))
                .find(|&found| document.attribute(found, "id") == Some(id))
                .and_then(|found| document.element(found)?.attr("d"))
        });
        let along_path = match mpath.or(text("path")) {
            Some(path) => path.to_string(),
            None => {
                let stops: Vec<Vec<f64>> =
                    match (text("values"), text("from"), text("to"), text("by")) {
                        (Some(values), ..) => {
                            list(values).iter().map(|stop| points(stop)).collect()
                        }
                        (_, from, Some(to), _) => {
                            vec![from.map_or(vec![0.0, 0.0], points), points(to)]
                        }
                        (_, from, None, Some(by)) => {
                            let from = from.map_or(vec![0.0, 0.0], points);
                            let to = from.iter().zip(points(by)).map(|(a, b)| a + b).collect();
                            vec![from, to]
                        }
                        _ => return None,
                    };
                let mut path = String::new();
                for (at, stop) in stops.iter().enumerate() {
                    let [x, y] = stop[..] else {
                        return None;
                    };
                    path.push_str(&format!("{}{x} {y}", if at == 0 { "M" } else { "L" }));
                }
                path
            }
        };
        let outline = svg::parse_path(&along_path);
        let (length, _) = svg::point_along(&outline, 0.0);
        // key points say how far along the path each key time is
        let key_points: Vec<f64> = text("keyPoints")
            .map(|text| {
                let words = text.split(';').map(str::trim);
                words.filter_map(|word| word.parse().ok()).collect()
            })
            .unwrap_or_default();
        let part = match key_points.is_empty() {
            true => part,
            false => {
                let (from, to, along) =
                    segment(key_points.len(), part, discrete, key_times, splines);
                key_points[from] + (key_points[to] - key_points[from]) * along
            }
        };
        let distance = length * part as f32;
        let (_, (x, y)) = svg::point_along(&outline, distance);
        let turn = match text("rotate").map(str::trim) {
            Some(mode @ ("auto" | "auto-reverse")) => {
                let step = (length / 1000.0).max(0.01);
                let (_, before) = svg::point_along(&outline, (distance - step).max(0.0));
                let (_, after) = svg::point_along(&outline, (distance + step).min(length));
                let angle = (after.1 - before.1).atan2(after.0 - before.0).to_degrees();
                angle + if mode == "auto-reverse" { 180.0 } else { 0.0 }
            }
            Some(angle) => angle.parse().unwrap_or(0.0),
            None => 0.0,
        };
        Some(match turn == 0.0 {
            true => format!("translate({x} {y})"),
            false => format!("translate({x} {y}) rotate({turn})"),
        })
    }

    // the members of an animation element, and those of an svg element for its timeline
    pub(super) fn smil_member(
        &mut self,
        name: &str,
        handle: &ElementHandle,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let node = handle.id;
        self.start_smil();
        let now = self.smil_now();
        let seconds = |runtime: &mut Self| -> Result<f64, ScriptError> {
            let given = arguments.first().cloned().unwrap_or(Value::Undefined);
            let number = runtime.coerce_number(given)?;
            match number.is_finite() {
                true => Ok(number),
                false => Err(runtime.type_error("The provided float value is non-finite.")),
            }
        };
        let place = (self.smil.animations.iter()).position(|held| held.node == node);
        Ok(match name {
            "targetElement" => {
                let target = self.animation_target(node);
                self.optional_node(target)
            }
            "getCurrentTime" => Value::Number(now),
            "setCurrentTime" => {
                let to = seconds(self)?.max(0.0);
                match &mut self.smil.paused {
                    Some(paused) => *paused = to,
                    None => {
                        self.smil.start = Some(self.clock.saturating_sub((to * 1000.0) as u64));
                    }
                }
                for held in &mut self.smil.animations {
                    let begin = held.interval.map(|(begin, _)| begin);
                    held.begins.extend(begin);
                    held.interval = None;
                }
                self.step_smil()?;
                Value::Undefined
            }
            "pauseAnimations" => {
                self.smil.paused.get_or_insert(now);
                Value::Undefined
            }
            "unpauseAnimations" => {
                if let Some(at) = self.smil.paused.take() {
                    self.smil.start = Some(self.clock.saturating_sub((at * 1000.0) as u64));
                    self.start_smil();
                }
                Value::Undefined
            }
            "animationsPaused" => Value::Bool(self.smil.paused.is_some()),
            "getStartTime" => {
                let begin = place.and_then(|at| {
                    let held = &self.smil.animations[at];
                    let next = held.begins.iter().copied().min_by(f64::total_cmp);
                    held.interval.map(|(begin, _)| begin).or(next)
                });
                match begin {
                    Some(begin) => Value::Number(begin),
                    None => {
                        return Err(self.throw_value(dom_exception(
                            "InvalidStateError",
                            "Failed to execute 'getStartTime' on 'SVGAnimationElement': No current interval.",
                        )));
                    }
                }
            }
            "getSimpleDuration" => match place.and_then(|at| self.smil.animations[at].dur) {
                Some(dur) => Value::Number(dur),
                None => {
                    return Err(self.throw_value(dom_exception(
                            "NotSupportedError",
                            "Failed to execute 'getSimpleDuration' on 'SVGAnimationElement': No simple duration defined.",
                        )));
                }
            },
            _ => {
                let later = match name {
                    "beginElementAt" | "endElementAt" => seconds(self)?,
                    _ => 0.0,
                };
                if let Some(at) = place {
                    let held = &mut self.smil.animations[at];
                    let time = now + later;
                    if name.starts_with("begin") {
                        held.begins.push(time);
                    } else {
                        if let Some((begin, end)) = &mut held.interval
                            && time >= *begin
                        {
                            *end = end.min(time);
                        }
                        held.ends.push(time);
                    }
                    self.start_smil();
                }
                Value::Undefined
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(markup: &str) -> ScriptRuntime {
        let document = Document::parse(markup).expect("a page");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime.start_smil();
        runtime
    }

    fn shown(runtime: &ScriptRuntime, id: &str, name: &str) -> String {
        let document = runtime.document.borrow();
        let node = document.find_element_by_id(id).expect("an element");
        document.attribute(node, name).unwrap_or("none").to_string()
    }

    // the attribute at each of these times, in milliseconds
    fn course(markup: &str, name: &str, times: &[u64]) -> Vec<String> {
        let mut runtime = page(markup);
        let mut at = 0;
        times
            .iter()
            .map(|&time| {
                runtime.advance_time(time - at).expect("frames run");
                // the frames before it need not fall on the very moment
                runtime.step_smil().expect("a frame runs");
                at = time;
                shown(&runtime, "t", name)
            })
            .collect()
    }

    #[test]
    fn clock_values_and_moments_read_as_smil_has_them() {
        for (text, seconds) in [
            ("1.5s", Some(1.5)),
            ("200ms", Some(0.2)),
            ("2min", Some(120.0)),
            ("1h", Some(3600.0)),
            ("90", Some(90.0)),
            ("01:30", Some(90.0)),
            ("1:00:01.5", Some(3601.5)),
            ("x", None),
            ("1:75", None),
        ] {
            assert_eq!(clock_value(text), seconds, "{text}");
        }
        assert_eq!(moment("-2s"), Some(Moment::At(-2.0)));
        assert_eq!(moment("indefinite"), Some(Moment::Never));
        assert_eq!(
            moment("a-b.end+0.5s"),
            Some(Moment::Sync {
                id: "a-b".to_string(),
                ends: true,
                offset: 0.5
            })
        );
        assert_eq!(
            moment("click"),
            Some(Moment::Event {
                id: None,
                name: "click".to_string(),
                offset: 0.0
            })
        );
    }

    #[test]
    fn an_attribute_moves_between_its_values_and_goes_back_after() {
        let markup = |rest: &str| {
            format!(
                "<svg><rect id=t width=10><animate attributeName=width dur=1s {rest} /></rect></svg>"
            )
        };
        let at = |rest: &str, times: &[u64]| course(&markup(rest), "width", times);
        assert_eq!(at("from=0 to=100", &[500, 1100]), ["50", "10"]);
        assert_eq!(at("from=0 to=100 fill=freeze", &[250, 1100]), ["25", "100"]);
        assert_eq!(at("to=100", &[500]), ["55"]);
        assert_eq!(at("by=100", &[500]), ["60"]);
        assert_eq!(
            at("values='0;10;40' repeatCount=indefinite", &[250, 750, 1250]),
            ["5", "25", "5"]
        );
        assert_eq!(
            at("values='0;10' calcMode=discrete", &[400, 600]),
            ["0", "10"]
        );
        assert_eq!(
            at("values='0;100;0' keyTimes='0;0.2;1'", &[100, 200, 600]),
            ["50", "100", "50"]
        );
        assert_eq!(at("from=0 to=100 begin=1s", &[500, 1500]), ["10", "50"]);
        assert_eq!(
            at(
                "from=0 to=100 repeatCount=2 accumulate=sum fill=freeze",
                &[1500, 2500]
            ),
            ["150", "200"]
        );
    }

    #[test]
    fn transforms_colours_and_paths_have_values_between_them() {
        let one = |tag: &str, name: &str, base: &str| {
            course(
                &format!("<svg><path id=t {base}>{tag}</path></svg>"),
                name,
                &[500],
            )
            .remove(0)
        };
        assert_eq!(
            one(
                "<animateTransform attributeName=transform type=rotate from='0 5 5' to='360 5 5' dur=1s />",
                "transform",
                ""
            ),
            "rotate(180 5 5)"
        );
        assert_eq!(
            one(
                "<animateTransform attributeName=transform type=scale from=1 to=2 dur=1s additive=sum />",
                "transform",
                "transform='translate(3)'"
            ),
            "translate(3) scale(1.5 1.5)"
        );
        assert_eq!(
            one(
                "<animate attributeName=fill from=red to='#0000ff' dur=1s />",
                "fill",
                ""
            ),
            "rgba(128,0,128,1)"
        );
        assert_eq!(
            one(
                "<animate attributeName=d from='M0 0L10-5' to='M10,10 L20-15' dur=1s />",
                "d",
                "d='M0 0'"
            ),
            "M5 5L15 -10"
        );
        assert_eq!(
            one(
                "<animate attributeName=visibility from=hidden to=visible dur=1s />",
                "visibility",
                ""
            ),
            "visible"
        );
        assert_eq!(
            one(
                "<animateMotion path='M0 0H100' dur=1s rotate=90 />",
                "transform",
                ""
            ),
            "translate(50 0) rotate(90)"
        );
        assert_eq!(
            one("<set attributeName=class to=on dur=1s />", "class", ""),
            "on"
        );
    }

    #[test]
    fn animations_begin_one_after_another() {
        let markup = "<svg><circle id=t r=1><animate id=a attributeName=r from=0 to=10 dur=1s begin='0;b.end'/>\
                      <animate id=b attributeName=r from=100 to=200 dur=1s begin=a.end /></circle></svg>";
        assert_eq!(
            course(markup, "r", &[500, 1500, 2500, 3500]),
            ["5", "150", "5", "150"]
        );
    }

    #[test]
    fn script_reads_and_writes_the_page_s_own_value_and_steers_animations() {
        let mut runtime = page(
            "<svg id=s><rect id=t width=10 height=4><animate id=a attributeName=width from=0 to=100 dur=1s begin=indefinite fill=freeze /></rect></svg>",
        );
        let says = |runtime: &mut ScriptRuntime, source: &str| {
            runtime.eval_script_value(source).unwrap().string_value()
        };
        assert_eq!(
            says(
                &mut runtime,
                "[a.targetElement === t, a.getSimpleDuration(), a instanceof SVGAnimationElement].join()"
            ),
            "true,1,true"
        );
        says(&mut runtime, "a.beginElement()");
        runtime.advance_time(520).unwrap();
        let half = shown(&runtime, "t", "width").parse::<f64>().unwrap();
        assert!((45.0..=55.0).contains(&half), "{half}");
        assert_eq!(says(&mut runtime, "t.getAttribute('width')"), "10");
        assert_eq!(
            says(
                &mut runtime,
                "t.setAttribute('width', 20), t.getAttribute('width') + t.width.baseVal.value"
            ),
            "2020"
        );
        assert_ne!(shown(&runtime, "t", "width"), "20");
        says(&mut runtime, "s.pauseAnimations()");
        runtime.advance_time(20).unwrap();
        let held = shown(&runtime, "t", "width");
        runtime.advance_time(400).unwrap();
        assert_eq!(shown(&runtime, "t", "width"), held);
        assert_eq!(says(&mut runtime, "s.animationsPaused()"), "true");
        says(&mut runtime, "s.unpauseAnimations()");
        runtime.advance_time(1000).unwrap();
        assert_eq!(shown(&runtime, "t", "width"), "100");
        says(&mut runtime, "a.remove()");
        runtime.advance_time(50).unwrap();
        assert_eq!(shown(&runtime, "t", "width"), "20");
    }

    #[test]
    fn an_animation_brings_in_no_script() {
        let after = |name: &str, to: &str| {
            let markup = format!("<svg><a id=t><set attributeName='{name}' to='{to}' /></a></svg>");
            course(&markup, name, &[50]).remove(0)
        };
        assert_eq!(after("href", "javascript:alert(1)"), "none");
        assert_eq!(after("xlink:href", " JAVA&#10;script:alert(1)"), "none");
        assert_eq!(
            after("href", "https://example.com/"),
            "https://example.com/"
        );
        assert_eq!(after("onclick", "alert(1)"), "none");
        assert_eq!(after("style", "fill:red"), "none");
        let markup = "<p id=t>x</p><svg><set href='#t' attributeName=title to=x /></svg>";
        assert_eq!(course(markup, "title", &[50]), ["none"]);
    }

    #[test]
    fn a_click_begins_what_waits_for_it() {
        let mut runtime = page(
            "<svg><rect id=t width=10><animate attributeName=width from=0 to=100 dur=1s begin=click /></rect></svg>",
        );
        runtime.advance_time(300).unwrap();
        assert_eq!(shown(&runtime, "t", "width"), "10");
        runtime
            .eval_script_value("t.dispatchEvent(new MouseEvent('click', { bubbles: true }))")
            .unwrap();
        runtime.advance_time(520).unwrap();
        let half = shown(&runtime, "t", "width").parse::<f64>().unwrap();
        assert!((40.0..=60.0).contains(&half), "{half}");
    }
}
