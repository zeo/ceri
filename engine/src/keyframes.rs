// keyframe effects as css animations and script's Element.animate both sample them: where the
// timing puts an effect at a time, and the value each animated property has there

use crate::css::{PropertySyntax, Timing, WritingMode};
use std::rc::Rc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Direction {
    #[default]
    Normal,
    Reverse,
    Alternate,
    AlternateReverse,
}

impl Direction {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "normal" => Self::Normal,
            "reverse" => Self::Reverse,
            "alternate" => Self::Alternate,
            "alternate-reverse" => Self::AlternateReverse,
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Reverse => "reverse",
            Self::Alternate => "alternate",
            Self::AlternateReverse => "alternate-reverse",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Composite {
    #[default]
    Replace,
    Add,
    Accumulate,
}

impl Composite {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "replace" => Self::Replace,
            "add" => Self::Add,
            "accumulate" => Self::Accumulate,
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Replace => "replace",
            Self::Add => "add",
            Self::Accumulate => "accumulate",
        }
    }
}

// times in milliseconds
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EffectTiming {
    pub(crate) delay: f64,
    pub(crate) end_delay: f64,
    pub(crate) duration: f64,
    // infinity for an effect that never ends
    pub(crate) iterations: f64,
    pub(crate) iteration_start: f64,
    pub(crate) direction: Direction,
    pub(crate) fill_backwards: bool,
    pub(crate) fill_forwards: bool,
}

impl Default for EffectTiming {
    fn default() -> Self {
        Self {
            delay: 0.0,
            end_delay: 0.0,
            duration: 0.0,
            iterations: 1.0,
            iteration_start: 0.0,
            direction: Direction::Normal,
            fill_backwards: false,
            fill_forwards: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Phase {
    Before,
    Active,
    After,
}

// where an effect stands in its iterations: which one, and how far through it as its
// direction plays it
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Moment {
    pub(crate) iteration: f64,
    pub(crate) progress: f64,
}

impl EffectTiming {
    pub(crate) fn active_duration(&self) -> f64 {
        if self.duration <= 0.0 || self.iterations <= 0.0 {
            0.0
        } else {
            self.duration * self.iterations
        }
    }

    pub(crate) fn end_time(&self) -> f64 {
        (self.delay + self.active_duration() + self.end_delay).max(0.0)
    }

    pub(crate) fn phase(&self, local: f64, rate: f64) -> Phase {
        let end = self.end_time();
        let start = self.delay.min(end).max(0.0);
        let finish = (self.delay + self.active_duration()).min(end).max(0.0);
        if local < start || (rate < 0.0 && local == start) {
            Phase::Before
        } else if local > finish || (rate >= 0.0 && local == finish) {
            Phase::After
        } else {
            Phase::Active
        }
    }

    // none where the effect leaves the element alone
    pub(crate) fn moment(&self, local: f64, rate: f64) -> Option<Moment> {
        let phase = self.phase(local, rate);
        let active = self.active_duration();
        let elapsed = match phase {
            Phase::Before if self.fill_backwards => (local - self.delay).max(0.0),
            Phase::Active => local - self.delay,
            Phase::After if self.fill_forwards => (local - self.delay).clamp(0.0, active),
            _ => return None,
        };
        let overall = self.iteration_start
            + if self.duration > 0.0 {
                elapsed / self.duration
            } else if phase == Phase::Before {
                0.0
            } else {
                self.iterations
            };
        let mut progress = if overall.is_infinite() {
            self.iteration_start % 1.0
        } else {
            overall % 1.0
        };
        // an effect ends at the end of its last iteration, not the start of the next
        if progress == 0.0 && phase != Phase::Before && elapsed == active && self.iterations != 0.0
        {
            progress = 1.0;
        }
        let iteration = if phase == Phase::After && self.iterations.is_infinite() {
            f64::INFINITY
        } else if progress == 1.0 {
            overall.floor() - 1.0
        } else {
            overall.floor()
        };
        let odd = iteration.is_finite() && iteration % 2.0 == 1.0;
        let forward = match self.direction {
            Direction::Normal => true,
            Direction::Reverse => false,
            Direction::Alternate => !odd,
            Direction::AlternateReverse => odd,
        };
        Some(Moment {
            iteration,
            progress: if forward { progress } else { 1.0 - progress },
        })
    }

    fn plays_forward(&self, moment: &Moment) -> bool {
        let odd = moment.iteration % 2.0 == 1.0;
        match self.direction {
            Direction::Normal => true,
            Direction::Reverse => false,
            Direction::Alternate => !odd,
            Direction::AlternateReverse => odd,
        }
    }
}

// the clock an effect runs on: counting from a page time at a rate, or held at a local time
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EffectClock {
    pub(crate) start: f64,
    pub(crate) rate: f64,
    pub(crate) held: Option<f64>,
}

impl EffectClock {
    pub(crate) fn from(start: f64) -> Self {
        Self {
            start,
            rate: 1.0,
            held: None,
        }
    }

    pub(crate) fn held(time: f64) -> Self {
        Self {
            start: 0.0,
            rate: 1.0,
            held: Some(time),
        }
    }

    pub(crate) fn local(&self, now: f64) -> f64 {
        self.held.unwrap_or((now - self.start) * self.rate)
    }

    pub(crate) fn pause(&mut self, now: f64) {
        self.held = Some(self.local(now));
    }

    pub(crate) fn resume(&mut self, now: f64) {
        if let Some(time) = self.held.take() {
            self.start = now - time / self.rate;
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Stop {
    pub(crate) offset: f64,
    // none takes the effect's own
    pub(crate) easing: Option<Timing>,
    pub(crate) composite: Option<Composite>,
    pub(crate) value: String,
    // what the value is of where the property takes a part of it, which shows only once its
    // var() functions are replaced
    pub(crate) whole: Option<Whole>,
}

// a shorthand, and the directions that logical ones go by
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Whole {
    pub(crate) property: String,
    pub(crate) mode: WritingMode,
    pub(crate) rtl: bool,
}

impl Stop {
    // the value it gives a property, none where a var() function in it has none
    pub(crate) fn given(
        &self,
        property: &str,
        substitute: &dyn Fn(&str, &str) -> Option<String>,
    ) -> Option<String> {
        let Some(whole) = &self.whole else {
            return substitute(property, &self.value);
        };
        let value = substitute(&whole.property, &self.value)?;
        crate::css::part_in_motion(whole, property, &value)
    }
}

// one property's values through the keyframes, in the order of their offsets
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Track {
    pub(crate) property: String,
    pub(crate) stops: Vec<Stop>,
}

pub(crate) fn track<'a>(tracks: &'a mut Vec<Track>, property: &str) -> &'a mut Track {
    let at = tracks
        .iter()
        .position(|track| track.property == property)
        .unwrap_or_else(|| {
            tracks.push(Track {
                property: property.to_string(),
                stops: Vec::new(),
            });
            tracks.len() - 1
        });
    &mut tracks[at]
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Effect {
    pub(crate) tracks: Rc<Vec<Track>>,
    pub(crate) timing: EffectTiming,
    // eases a whole iteration, where a keyframe's own easing runs to the next keyframe
    pub(crate) easing: Timing,
    pub(crate) keyframe_easing: Timing,
    pub(crate) composite: Composite,
    pub(crate) clock: EffectClock,
}

// what sampling needs to know of the element
pub(crate) struct Underlying<'a, 's> {
    // the value a property has without the effect
    pub(crate) value: &'a dyn Fn(&str) -> Option<String>,
    pub(crate) syntax: &'a dyn Fn(&str) -> Option<&'s PropertySyntax>,
    // what a property's value in a keyframe is once its var() functions are replaced, none where
    // one has no value
    pub(crate) substitute: &'a dyn Fn(&str, &str) -> Option<String>,
}

impl Effect {
    // the progress through the keyframes at a page time, none where the effect has no say
    pub(crate) fn progress(&self, now: u64) -> Option<f64> {
        let local = self.clock.local(now as f64);
        self.timing
            .moment(local, self.clock.rate)
            .map(|moment| self.easing.ease(moment.progress))
    }

    // the custom properties it sets, or the others, whose values may read those
    pub(crate) fn values(
        &self,
        now: u64,
        custom: bool,
        underlying: &Underlying<'_, '_>,
    ) -> Vec<(&str, String)> {
        let Some(progress) = self.progress(now) else {
            return Vec::new();
        };
        let value = |track| self.value_at(track, progress, underlying);
        self.tracks
            .iter()
            .filter(|track| track.property.starts_with("--") == custom)
            .filter_map(|track| Some((track.property.as_str(), value(track)?)))
            .collect()
    }

    // the keyframes on either side of a progress: the offset, easing, composite and value of
    // each, where a missing first or last one has no value of its own
    fn interval<'a>(&'a self, track: &'a Track, progress: f64) -> Option<(Side<'a>, Side<'a>)> {
        let side = |stop: &'a Stop| Side {
            offset: stop.offset,
            easing: stop.easing.as_ref().unwrap_or(&self.keyframe_easing),
            composite: stop.composite.unwrap_or(self.composite),
            stop: Some(stop),
        };
        let missing = |offset: f64| Side {
            offset,
            easing: &self.keyframe_easing,
            composite: Composite::Replace,
            stop: None,
        };
        let stops = &track.stops;
        let (first, last) = (stops.first()?, stops.last()?);
        if progress < 0.0 && stops.iter().filter(|stop| stop.offset == 0.0).count() > 1 {
            return Some((side(first), side(first)));
        }
        if progress >= 1.0 && stops.iter().filter(|stop| stop.offset == 1.0).count() > 1 {
            return Some((side(last), side(last)));
        }
        let before = stops
            .iter()
            .rposition(|stop| stop.offset <= progress && stop.offset < 1.0)
            .or_else(|| stops.iter().rposition(|stop| stop.offset == 0.0));
        let from = before.map_or_else(|| missing(0.0), |at| side(&stops[at]));
        let to = stops
            .get(before.map_or(0, |at| at + 1))
            .map_or_else(|| missing(1.0), side);
        Some((from, to))
    }

    fn value_at(
        &self,
        track: &Track,
        progress: f64,
        underlying: &Underlying<'_, '_>,
    ) -> Option<String> {
        let property = track.property.as_str();
        let (from, to) = self.interval(track, progress)?;
        let span = to.offset - from.offset;
        let distance = if span > 0.0 {
            from.easing.ease((progress - from.offset) / span)
        } else {
            0.0
        };
        let resolve = |side: &Side<'_>| -> Option<String> {
            let given = |stop: &Stop| stop.given(property, underlying.substitute);
            let Some(value) = side.stop.and_then(given) else {
                return (underlying.value)(property);
            };
            if side.composite == Composite::Replace {
                return Some(value);
            }
            Some(
                (underlying.value)(property)
                    .and_then(|base| crate::interpolate::add_values(property, &base, &value))
                    .unwrap_or(value),
            )
        };
        if distance == 0.0 {
            return resolve(&from);
        }
        if distance == 1.0 {
            return resolve(&to);
        }
        let (from, to) = match (resolve(&from), resolve(&to)) {
            (Some(from), Some(to)) => (from, to),
            (from, to) => return if distance < 0.5 { from } else { to },
        };
        let distance = distance as f32;
        if property.starts_with("--") {
            return Some(crate::interpolate::interpolate_custom_property(
                (underlying.syntax)(property),
                &from,
                &to,
                distance,
            ));
        }
        Some(
            crate::interpolate::interpolate_value(property, &from, &to, distance)
                .unwrap_or(if distance < 0.5 { from } else { to }),
        )
    }

    // milliseconds until its values next change: the end of its delay, the next step of a
    // stepped easing, at once for a continuous one, and never once it is over or held
    pub(crate) fn next_change(&self, now: u64) -> Option<u64> {
        let rate = self.clock.rate;
        if self.clock.held.is_some() || rate == 0.0 {
            return None;
        }
        let local = self.clock.local(now as f64);
        let wait = |target: f64| Some(((target - local) / rate).ceil().max(0.0) as u64);
        let (start, finish) = (
            self.timing.delay.max(0.0),
            self.timing.delay + self.timing.active_duration(),
        );
        match (self.timing.phase(local, rate), rate > 0.0) {
            (Phase::Before, true) => return wait(start),
            (Phase::After, false) => return wait(finish),
            (Phase::Active, _) => {}
            _ => return None,
        }
        let ends = if rate > 0.0 { finish } else { start };
        let Some(moment) = self.timing.moment(local, rate) else {
            return wait(ends);
        };
        let forward = self.timing.plays_forward(&moment) == (rate > 0.0);
        // the least progress to the next step of any track, none when one of them is continuous
        let step = if self.easing == Timing::Linear {
            self.tracks.iter().try_fold(1.0_f64, |least, track| {
                let (from, to) = self.interval(track, moment.progress)?;
                let Timing::Steps(count, _) = from.easing else {
                    return None;
                };
                let width = (to.offset - from.offset) / f64::from((*count).max(1));
                let into = (moment.progress - from.offset) / width;
                // rounding may leave a step boundary a hair away
                let left = if forward {
                    (into + 1e-9).floor() + 1.0 - into
                } else {
                    into - ((into - 1e-9).ceil() - 1.0)
                };
                Some(least.min(left * width))
            })
        } else if let Timing::Steps(count, _) = self.easing {
            let width = 1.0 / f64::from(count.max(1));
            let into = moment.progress / width;
            let left = if forward {
                (into + 1e-9).floor() + 1.0 - into
            } else {
                into - ((into - 1e-9).ceil() - 1.0)
            };
            Some(left * width)
        } else {
            None
        };
        let Some(step) = step else {
            return Some(0);
        };
        let to_end = ((ends - local) / rate).ceil().max(0.0);
        Some(((step * self.timing.duration / rate.abs()).ceil()).min(to_end) as u64)
    }
}

struct Side<'a> {
    offset: f64,
    easing: &'a Timing,
    composite: Composite,
    stop: Option<&'a Stop>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::StepPosition;

    fn effect(stops: &[(f64, &str)], timing: EffectTiming, keyframe_easing: Timing) -> Effect {
        Effect {
            tracks: Rc::new(vec![Track {
                property: "width".to_string(),
                stops: stops
                    .iter()
                    .map(|(offset, value)| Stop {
                        offset: *offset,
                        easing: None,
                        composite: None,
                        value: (*value).to_string(),
                        whole: None,
                    })
                    .collect(),
            }]),
            timing,
            easing: Timing::Linear,
            keyframe_easing,
            composite: Composite::Replace,
            clock: EffectClock::from(0.0),
        }
    }

    fn width(effect: &Effect, now: u64) -> Option<String> {
        let underlying = Underlying {
            value: &|_| Some("100px".to_string()),
            syntax: &|_| None,
            substitute: &|_, value| Some(value.to_string()),
        };
        effect
            .values(now, false, &underlying)
            .pop()
            .map(|(_, value)| value)
    }

    #[test]
    fn an_effect_fills_alternates_and_builds_on_the_value_below_it() {
        let second = EffectTiming {
            duration: 1000.0,
            ..EffectTiming::default()
        };
        let at = |effect: &Effect, times: &[u64]| {
            times
                .iter()
                .map(|now| width(effect, *now).unwrap_or_else(|| "-".to_string()))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let full = [(0.0, "0px"), (1.0, "200px")];
        let plain = effect(&full, second, Timing::Linear);
        assert_eq!(at(&plain, &[0, 500, 1000]), "0px 100px -");
        // a missing end takes the element's own value
        let to = effect(&[(1.0, "200px")], second, Timing::Linear);
        assert_eq!(at(&to, &[0, 500]), "100px 150px");
        let middle = effect(&[(0.5, "300px")], second, Timing::Linear);
        assert_eq!(at(&middle, &[250, 500, 750]), "200px 300px 200px");
        let both = EffectTiming {
            iterations: 2.5,
            direction: Direction::Alternate,
            fill_backwards: true,
            fill_forwards: true,
            ..second
        };
        assert_eq!(
            at(
                &effect(&full, both, Timing::Linear),
                &[0, 500, 1250, 1500, 2250, 2500, 3000]
            ),
            "0px 100px 150px 100px 50px 100px 100px"
        );
        let mut early = plain.clone();
        early.timing.delay = -250.0;
        assert_eq!(at(&early, &[0, 500, 750]), "50px 150px -");
        let mut added = plain.clone();
        added.composite = Composite::Add;
        assert_eq!(at(&added, &[0, 250]), "100px 150px");
        let mut held = plain;
        held.clock = EffectClock::held(250.0);
        assert_eq!(at(&held, &[0, 9000]), "50px 50px");
        assert_eq!(held.next_change(0), None);
    }

    #[test]
    fn an_effect_wakes_for_its_next_step_and_never_once_it_is_over() {
        let timing = EffectTiming {
            delay: 200.0,
            duration: 1000.0,
            iterations: f64::INFINITY,
            ..EffectTiming::default()
        };
        let full = [(0.0, "0px"), (1.0, "200px")];
        let stepped = effect(&full, timing, Timing::Steps(2, StepPosition::End));
        assert_eq!(stepped.next_change(50), Some(150), "waits out the delay");
        assert_eq!(stepped.next_change(200), Some(500));
        assert_eq!(stepped.next_change(950), Some(250));
        assert_eq!(stepped.next_change(1300), Some(400));
        assert_eq!(
            effect(&full, timing, Timing::Linear).next_change(600),
            Some(0)
        );
        let once = EffectTiming {
            iterations: 1.0,
            ..timing
        };
        let once = effect(&full, once, Timing::Steps(4, StepPosition::End));
        assert_eq!(once.next_change(1100), Some(100));
        assert_eq!(once.next_change(1200), None);
        // a blinking caret steps between keyframes, not over the whole iteration
        let blink = effect(
            &[(0.0, "0px"), (0.5, "9px")],
            timing,
            Timing::Steps(1, StepPosition::End),
        );
        assert_eq!(blink.next_change(300), Some(400));
        assert_eq!(blink.next_change(700), Some(500));
    }
}
