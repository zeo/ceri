// the graph behind an AudioContext, rendered in quanta of 128 frames. script shares each node's
// unit and parameters with the renderer, so a node keeps its state however the graph is rewired

use std::collections::{HashMap, VecDeque};
use std::f64::consts::{FRAC_1_SQRT_2, FRAC_PI_2, PI};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::audio::{
    AnalyserTap, AudioRender, BiquadFilter, BiquadFilterType, BiquadParams, ConvolverNode,
    DynamicsCompressorNode, DynamicsCompressorParams, StereoPannerNode, WaveShaperNode, fft_radix2,
};
use crate::bridge::Waker;

pub(crate) const QUANTUM: usize = 128;

pub(crate) fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Automation {
    Set(f32),
    Linear(f32),
    Exponential(f32),
    Target { goal: f32, constant: f64 },
    Curve { values: Arc<[f32]>, duration: f64 },
}

impl Automation {
    fn is_ramp(&self) -> bool {
        matches!(self, Self::Linear(_) | Self::Exponential(_))
    }
}

#[derive(Clone, Debug)]
struct Event {
    time: f64,
    kind: Automation,
}

impl Event {
    // the value once this event has begun, from the value it began with
    fn value(&self, from: f32, time: f64) -> f32 {
        match &self.kind {
            Automation::Set(value) | Automation::Linear(value) | Automation::Exponential(value) => {
                *value
            }
            Automation::Target { goal, constant } => {
                if *constant <= 0.0 {
                    return *goal;
                }
                let left = (-(time - self.time) / constant).exp();
                (f64::from(*goal) + (f64::from(from) - f64::from(*goal)) * left) as f32
            }
            Automation::Curve { values, duration } => {
                let last = values.len() - 1;
                let at = (time - self.time) / duration * last as f64;
                if at >= last as f64 {
                    return values[last];
                }
                let index = at as usize;
                let (low, high) = (f64::from(values[index]), f64::from(values[index + 1]));
                (low + (high - low) * at.fract()) as f32
            }
        }
    }

    fn end(&self) -> f64 {
        match &self.kind {
            Automation::Curve { duration, .. } => self.time + duration,
            _ => self.time,
        }
    }
}

#[derive(Debug)]
struct Timeline {
    // the value before the first event
    start: f32,
    events: VecDeque<Event>,
    // what the renderer last used, which is what script reads
    value: f32,
    default: f32,
    min: f32,
    max: f32,
    k_rate: bool,
}

impl Timeline {
    fn at(&self, time: f64) -> f32 {
        let mut value = self.start;
        let mut begun = 0;
        while let Some(event) = self.events.get(begun)
            && event.time <= time
        {
            begun += 1;
            let until = self
                .events
                .get(begun)
                .map_or(time, |next| next.time.min(time));
            value = event.value(value, until);
        }
        if begun == 0 {
            return value;
        }
        let from = self.events[begun - 1].end();
        let Some(next) = self.events.get(begun) else {
            return value;
        };
        if from >= time {
            return value;
        }
        let along = (time - from) / (next.time - from);
        let base = f64::from(value);
        match next.kind {
            Automation::Linear(goal) => (base + (f64::from(goal) - base) * along) as f32,
            Automation::Exponential(goal) if value * goal > 0.0 => {
                (base * (f64::from(goal) / base).powf(along)) as f32
            }
            _ => value,
        }
    }

    // drops the events another has already followed
    fn advance(&mut self, time: f64) {
        while self.events.len() > 1 && self.events[1].time <= time {
            self.start = self.events[0].value(self.start, self.events[1].time);
            self.events.pop_front();
        }
        if let Some(event) = self.events.front_mut()
            && let Automation::Target { goal, .. } = event.kind
            && event.time <= time
            && (event.value(self.start, time) - goal).abs() < 1e-9
        {
            event.kind = Automation::Set(goal);
        }
    }

    fn is_steady(&self, from: f64, to: f64) -> bool {
        let still = |event: Option<&Event>| {
            event.is_none_or(|event| event.time > to && !event.kind.is_ramp())
        };
        match self.events.front() {
            Some(event) if event.time <= from => {
                let settled = match event.kind {
                    Automation::Target { .. } => false,
                    _ => event.end() <= from,
                };
                settled && still(self.events.get(1))
            }
            first => still(first),
        }
    }

    fn overlaps(&self, time: f64, kind: &Automation) -> bool {
        let end = match kind {
            Automation::Curve { duration, .. } => time + duration,
            _ => time,
        };
        self.events.iter().enumerate().any(|(index, event)| {
            let held = self
                .events
                .get(index + 1)
                .map_or(event.end(), |next| next.time.min(event.end()));
            match (&event.kind, kind) {
                (Automation::Curve { .. }, Automation::Curve { .. }) => {
                    time < held && event.time < end
                }
                (Automation::Curve { .. }, _) => time > event.time && time < held,
                (_, Automation::Curve { .. }) => event.time > time && event.time < end,
                _ => false,
            }
        })
    }

    fn insert(&mut self, time: f64, kind: Automation, now: f64) -> bool {
        self.advance(now);
        if self.overlaps(time, &kind) {
            return false;
        }
        if let Some(same) = self.events.iter_mut().find(|event| {
            event.time == time
                && std::mem::discriminant(&event.kind) == std::mem::discriminant(&kind)
        }) {
            same.kind = kind;
            return true;
        }
        let mut index = self.events.partition_point(|event| event.time <= time);
        if kind.is_ramp() {
            // a ramp runs from the event before it, so there has to be one with a fixed value
            match index.checked_sub(1).map(|before| &self.events[before]) {
                None => {
                    let held = Event {
                        time: now.min(time),
                        kind: Automation::Set(self.value),
                    };
                    self.events.push_front(held);
                    index += 1;
                }
                Some(before) if matches!(before.kind, Automation::Target { .. }) => {
                    let began = before.time;
                    let from = began.max(now.min(time));
                    let kind = Automation::Set(self.at(from));
                    let held = Event { time: from, kind };
                    if began < from {
                        self.events.insert(index, held);
                        index += 1;
                    } else {
                        self.events[index - 1] = held;
                    }
                }
                Some(_) => {}
            }
        }
        self.events.insert(index, Event { time, kind });
        true
    }

    fn cancel(&mut self, time: f64, now: f64) {
        self.advance(now);
        let held = self.at(now);
        self.events.retain(|event| {
            event.time < time
                && !(matches!(event.kind, Automation::Curve { .. }) && event.end() > time)
        });
        if self.events.is_empty() {
            self.start = held;
        }
    }

    fn hold(&mut self, time: f64, now: f64) {
        let time = time.max(now);
        self.advance(now);
        let value = self.at(time);
        let begun = self.events.partition_point(|event| event.time <= time);
        let ramp = self.events.get(begun).map(|event| &event.kind);
        let kind = match ramp {
            Some(Automation::Linear(_)) => Some(Automation::Linear(value)),
            Some(Automation::Exponential(_)) => Some(Automation::Exponential(value)),
            _ => match begun.checked_sub(1).map(|last| &self.events[last]) {
                Some(event)
                    if matches!(event.kind, Automation::Target { .. }) || event.end() > time =>
                {
                    Some(Automation::Set(value))
                }
                _ => None,
            },
        };
        self.events.truncate(begun);
        if let Some(kind) = kind {
            self.events.push_back(Event { time, kind });
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Param(Arc<Mutex<Timeline>>);

impl Param {
    pub(crate) fn new(value: f32, min: f32, max: f32) -> Self {
        Self(Arc::new(Mutex::new(Timeline {
            start: value,
            events: VecDeque::new(),
            value,
            default: value,
            min,
            max,
            k_rate: false,
        })))
    }

    pub(crate) fn k_rate(self) -> Self {
        self.set_k_rate(true);
        self
    }

    pub(crate) fn is_k_rate(&self) -> bool {
        lock(&self.0).k_rate
    }

    pub(crate) fn set_k_rate(&self, k_rate: bool) {
        lock(&self.0).k_rate = k_rate;
    }

    pub(crate) fn value(&self) -> f32 {
        lock(&self.0).value
    }

    pub(crate) fn default_value(&self) -> f32 {
        lock(&self.0).default
    }

    // what the parameter falls back to when a constructor's option starts it elsewhere
    pub(crate) fn range(&self) -> (f32, f32) {
        let line = lock(&self.0);
        (line.min, line.max)
    }

    // false when the time falls inside a value curve
    pub(crate) fn set(&self, value: f32, now: f64) -> bool {
        let mut line = lock(&self.0);
        let value = value.clamp(line.min, line.max);
        if !line.insert(now, Automation::Set(value), now) {
            return false;
        }
        if line.events.len() == 1 {
            line.start = value;
            line.events.clear();
        }
        line.value = value;
        true
    }

    pub(crate) fn schedule(&self, time: f64, kind: Automation, now: f64) -> bool {
        lock(&self.0).insert(time.max(now), kind, now)
    }

    pub(crate) fn cancel(&self, time: f64, now: f64) {
        lock(&self.0).cancel(time, now);
    }

    pub(crate) fn hold(&self, time: f64, now: f64) {
        lock(&self.0).hold(time, now);
    }

    fn read(&self, quantum: Quantum) -> f32 {
        let mut line = lock(&self.0);
        let time = quantum.time(0);
        line.advance(time);
        let value = line.at(time).clamp(line.min, line.max);
        line.value = value;
        value
    }

    fn fill(&self, quantum: Quantum, modulation: Option<&[f32; QUANTUM]>, out: &mut Values) {
        let mut line = lock(&self.0);
        let start = quantum.time(0);
        line.advance(start);
        let steady = line.k_rate || line.is_steady(start, quantum.time(QUANTUM - 1));
        if steady {
            out.data.fill(line.at(start));
        } else {
            for (index, slot) in out.data.iter_mut().enumerate() {
                let time = quantum.time(index);
                line.advance(time);
                *slot = line.at(time);
            }
        }
        line.value = out.data[QUANTUM - 1].clamp(line.min, line.max);
        out.constant = steady && (line.k_rate || modulation.is_none());
        if let Some(modulation) = modulation {
            for (index, slot) in out.data.iter_mut().enumerate() {
                *slot += modulation[if line.k_rate { 0 } else { index }];
            }
        }
        for slot in &mut out.data {
            *slot = if slot.is_nan() {
                line.default
            } else {
                slot.clamp(line.min, line.max)
            };
        }
    }
}

// a parameter's value at every frame of a quantum
#[derive(Clone, Debug)]
pub(crate) struct Values {
    pub(crate) constant: bool,
    pub(crate) data: [f32; QUANTUM],
}

impl Default for Values {
    fn default() -> Self {
        Self {
            constant: true,
            data: [0.0; QUANTUM],
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Quantum {
    pub(crate) frame: u64,
    pub(crate) rate: u32,
}

impl Quantum {
    fn time(self, index: usize) -> f64 {
        (self.frame + index as u64) as f64 / f64::from(self.rate)
    }

    // the first frame at or after a time, and how far past the time it falls
    fn frame_of(self, time: f64) -> (u64, f64) {
        let exact = time.max(0.0) * f64::from(self.rate);
        let nearest = exact.round();
        if (exact - nearest).abs() < 1e-6 {
            (nearest as u64, 0.0)
        } else {
            (exact.ceil() as u64, exact.ceil() - exact)
        }
    }
}

// a quantum of interleaved samples
#[derive(Clone, Debug, Default)]
pub(crate) struct Block {
    // zero only for an input with no connections
    pub(crate) channels: usize,
    pub(crate) silent: bool,
    pub(crate) data: Vec<f32>,
}

impl Block {
    fn reset(&mut self, channels: usize) {
        self.channels = channels;
        self.silent = true;
        self.data.clear();
        self.data.resize(channels * QUANTUM, 0.0);
    }

    fn copy(&mut self, from: &Self) {
        self.channels = from.channels;
        self.silent = from.silent;
        self.data.clone_from(&from.data);
    }

    fn add(&mut self, from: &Self, speakers: bool) {
        if from.silent {
            return;
        }
        self.silent = false;
        let (to, of) = (self.channels, from.channels);
        let mut route = |source: usize, target: usize, gain: f32| {
            let sources = from.data[source..].iter().step_by(of);
            for (slot, sample) in self.data[target..].iter_mut().step_by(to).zip(sources) {
                *slot += sample * gain;
            }
        };
        const HALF: f32 = FRAC_1_SQRT_2 as f32;
        let table: &[(usize, usize, f32)] = match (speakers, of, to) {
            (true, 1, 2 | 4) => &[(0, 0, 1.0), (0, 1, 1.0)],
            (true, 1, 6) => &[(0, 2, 1.0)],
            (true, 2, 1) => &[(0, 0, 0.5), (1, 0, 0.5)],
            (true, 4, 1) => &[(0, 0, 0.25), (1, 0, 0.25), (2, 0, 0.25), (3, 0, 0.25)],
            (true, 4, 2) => &[(0, 0, 0.5), (2, 0, 0.5), (1, 1, 0.5), (3, 1, 0.5)],
            (true, 4, 6) => &[(0, 0, 1.0), (1, 1, 1.0), (2, 4, 1.0), (3, 5, 1.0)],
            (true, 6, 1) => &[
                (0, 0, HALF),
                (1, 0, HALF),
                (2, 0, 1.0),
                (4, 0, 0.5),
                (5, 0, 0.5),
            ],
            (true, 6, 2) => &[
                (0, 0, 1.0),
                (2, 0, HALF),
                (4, 0, HALF),
                (1, 1, 1.0),
                (2, 1, HALF),
                (5, 1, HALF),
            ],
            (true, 6, 4) => &[
                (0, 0, 1.0),
                (2, 0, HALF),
                (1, 1, 1.0),
                (2, 1, HALF),
                (4, 2, 1.0),
                (5, 3, 1.0),
            ],
            _ => {
                for channel in 0..of.min(to) {
                    route(channel, channel, 1.0);
                }
                return;
            }
        };
        for &(source, target, gain) in table {
            route(source, target, gain);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CountMode {
    Max,
    ClampedMax,
    Explicit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mixing {
    pub(crate) count: usize,
    pub(crate) mode: CountMode,
    pub(crate) speakers: bool,
}

impl Default for Mixing {
    fn default() -> Self {
        Self {
            count: 2,
            mode: CountMode::Max,
            speakers: true,
        }
    }
}

const TABLES_PER_OCTAVE: f64 = 3.0;

// a waveform in tables that each hold only the partials a range of pitches can carry
#[derive(Debug)]
pub(crate) struct Wave {
    pub(crate) shape: &'static str,
    tables: Vec<Vec<f32>>,
    rate: f64,
}

impl Wave {
    // the partials' cosine and sine terms, from the second entry on; the first is ignored
    pub(crate) fn new(real: &[f32], imag: &[f32], normalize: bool, rate: u32) -> Self {
        let size: usize = match rate {
            0..=24_000 => 2048,
            24_001..=88_200 => 4096,
            _ => 16_384,
        };
        let ranges = (TABLES_PER_OCTAVE * (size as f64).log2()).round() as usize;
        let mut scale = 1.0;
        let tables = (0..ranges)
            .map(|range| {
                let kept = (-(range as f64) / TABLES_PER_OCTAVE).exp2() * (size / 2) as f64;
                let partials = (kept as usize).min(real.len() - 1).min(size / 2 - 1);
                let (mut re, mut im) = (vec![0.0; size], vec![0.0; size]);
                for index in 1..=partials {
                    let (a, b) = (f64::from(real[index]) / 2.0, f64::from(imag[index]) / 2.0);
                    // a forward transform of the conjugate spectrum is the inverse one
                    (re[index], im[index]) = (a, b);
                    (re[size - index], im[size - index]) = (a, -b);
                }
                fft_radix2(&mut re, &mut im);
                if range == 0 && normalize {
                    let peak = re.iter().fold(0.0f64, |peak, value| peak.max(value.abs()));
                    if peak > 0.0 {
                        scale = 1.0 / peak;
                    }
                }
                re.iter().map(|value| (value * scale) as f32).collect()
            })
            .collect();
        Self {
            shape: "custom",
            tables,
            rate: f64::from(rate),
        }
    }

    pub(crate) fn named(shape: &'static str, rate: u32) -> Arc<Self> {
        static MADE: Mutex<Vec<(u32, Arc<Wave>)>> = Mutex::new(Vec::new());
        let mut made = lock(&MADE);
        if let Some((_, wave)) = made
            .iter()
            .find(|(at, wave)| wave.shape == shape && *at == rate)
        {
            return wave.clone();
        }
        let sines: Vec<f32> = (0..8192)
            .map(|index| {
                let n = f64::from(index);
                let sign = if index % 2 == 0 { 1.0 } else { -1.0 };
                let term = match shape {
                    _ if index == 0 => 0.0,
                    "square" => 2.0 / (n * PI) * (1.0 - sign),
                    "sawtooth" => -2.0 / (n * PI) * sign,
                    "triangle" => 8.0 * (n * FRAC_PI_2).sin() / (n * PI).powi(2),
                    _ => f64::from(u8::from(index == 1)),
                };
                term as f32
            })
            .collect();
        let wave = Arc::new(Self {
            shape,
            ..Self::new(&vec![0.0; sines.len()], &sines, true, rate)
        });
        made.push((rate, wave.clone()));
        wave
    }

    // a phase counted in periods, for a tone of this frequency
    fn sample(&self, phase: f64, frequency: f64) -> f32 {
        let size = self.tables[0].len();
        let lowest = self.rate / size as f64;
        let above = (frequency.abs() / lowest).log2();
        let pitch = (1.0 + above * TABLES_PER_OCTAVE).clamp(0.0, (self.tables.len() - 1) as f64);
        let range = pitch as usize;
        let at = phase * size as f64;
        let index = at as usize & (size - 1);
        let along = at.fract() as f32;
        let read =
            |table: &[f32]| table[index] + (table[(index + 1) & (size - 1)] - table[index]) * along;
        let low = read(&self.tables[range]);
        match self.tables.get(range + 1) {
            Some(next) => low + (read(next) - low) * pitch.fract() as f32,
            None => low,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Schedule {
    pub(crate) start: Option<f64>,
    pub(crate) stop: Option<f64>,
    pub(crate) done: bool,
}

impl Schedule {
    fn is_live(self) -> bool {
        self.start.is_some() && !self.done
    }

    // the frames of the quantum it sounds in, and how far past its start the first one falls
    fn span(&mut self, quantum: Quantum) -> (usize, usize, f64) {
        let Some(start) = self.start.filter(|_| !self.done) else {
            return (0, 0, 0.0);
        };
        let (first, past) = quantum.frame_of(start);
        let index = |frame: u64| frame.saturating_sub(quantum.frame).min(QUANTUM as u64) as usize;
        let end = match self.stop {
            Some(stop) => {
                let last = quantum.frame_of(stop).0;
                self.done = last <= quantum.frame + QUANTUM as u64;
                index(last)
            }
            None => QUANTUM,
        };
        let past = if first < quantum.frame { 0.0 } else { past };
        (index(first).min(end), end, past)
    }
}

pub(crate) struct Oscillator {
    pub(crate) schedule: Schedule,
    pub(crate) wave: Arc<Wave>,
    phase: f64,
    begun: bool,
}

impl Oscillator {
    pub(crate) fn new(wave: Arc<Wave>) -> Self {
        Self {
            schedule: Schedule::default(),
            wave,
            phase: 0.0,
            begun: false,
        }
    }

    fn run(&mut self, params: &[Values], out: &mut Block, quantum: Quantum) {
        let (first, end, past) = self.schedule.span(quantum);
        let rate = f64::from(quantum.rate);
        out.silent = first >= end;
        for index in first..end {
            let detune = params[1].data[index];
            let bend = if detune == 0.0 {
                1.0
            } else {
                (f64::from(detune) / 1200.0).exp2()
            };
            let nyquist = rate / 2.0;
            let frequency = (f64::from(params[0].data[index]) * bend).clamp(-nyquist, nyquist);
            let step = frequency / rate;
            if !self.begun {
                self.begun = true;
                self.phase = (past * step).rem_euclid(1.0);
            }
            out.data[index] = self.wave.sample(self.phase, frequency);
            self.phase = (self.phase + step).rem_euclid(1.0);
        }
    }
}

#[derive(Default)]
pub(crate) struct Player {
    pub(crate) schedule: Schedule,
    pub(crate) channels: Vec<Arc<[f32]>>,
    pub(crate) buffer_rate: f64,
    pub(crate) looped: bool,
    // in seconds, as is everything script sets
    pub(crate) loop_start: f64,
    pub(crate) loop_end: f64,
    pub(crate) offset: f64,
    pub(crate) duration: Option<f64>,
    position: f64,
    played: f64,
    begun: bool,
    in_loop: bool,
}

impl Player {
    fn run(&mut self, params: &[Values], out: &mut Block, quantum: Quantum) {
        let (first, end, past) = self.schedule.span(quantum);
        let length = self.channels.first().map_or(0, |channel| channel.len()) as f64;
        out.silent = first >= end || length == 0.0;
        if out.silent {
            return;
        }
        let bend = (f64::from(params[1].data[0]) / 1200.0).exp2();
        let step = f64::from(params[0].data[0]) * bend * self.buffer_rate / f64::from(quantum.rate);
        let step = if step.is_finite() { step } else { 0.0 };
        if !self.begun {
            self.begun = true;
            self.position = (self.offset * self.buffer_rate).clamp(0.0, length) + past * step;
            self.played = past * step.abs();
        }
        let (mut low, mut high) = (0.0, length);
        if self.loop_start >= 0.0 && self.loop_end > self.loop_start {
            let bounded = (self.loop_start * self.buffer_rate).min(length);
            let until = (self.loop_end * self.buffer_rate).min(length);
            if bounded < until {
                (low, high) = (bounded, until);
            }
        }
        let limit = self.duration.map(|duration| duration * self.buffer_rate);
        for index in first..end {
            if limit.is_some_and(|limit| self.played >= limit - 1e-6) {
                self.schedule.done = true;
                break;
            }
            if self.looped {
                self.in_loop |= self.position >= low && self.position < high;
                if self.position >= high || self.in_loop && self.position < low {
                    self.position = low + (self.position - low).rem_euclid(high - low);
                    self.in_loop = true;
                }
            } else if self.position < 0.0 || self.position >= length {
                self.schedule.done = true;
                break;
            }
            let at = self.position.max(0.0);
            let whole = at as usize;
            let along = at.fract() as f32;
            for (channel, samples) in self.channels.iter().enumerate() {
                let here = samples[whole];
                out.data[index * out.channels + channel] = if along == 0.0 {
                    here
                } else if self.in_loop && self.looped && (whole + 1) as f64 >= high {
                    here + (samples[low as usize] - here) * along
                } else {
                    match samples.get(whole + 1) {
                        Some(next) => here + (next - here) * along,
                        // past the last sample the line through the last two goes on
                        None => {
                            let before = whole.checked_sub(1).map_or(here, |back| samples[back]);
                            here + (here - before) * along
                        }
                    }
                };
            }
            self.position += step;
            self.played += step.abs();
        }
        if !self.looped && (self.position < 0.0 || self.position >= length) {
            self.schedule.done = true;
        }
    }
}

pub(crate) struct DelayLine {
    // interleaved by channel after frame, as long as the longest delay and a quantum
    ring: Vec<f32>,
    channels: usize,
    frames: usize,
    write: usize,
}

impl DelayLine {
    pub(crate) fn new(longest: f64, rate: u32) -> Self {
        let frames = (longest * f64::from(rate)).ceil() as usize + QUANTUM + 1;
        Self {
            ring: vec![0.0; frames],
            channels: 1,
            frames,
            write: 0,
        }
    }

    fn store(&mut self, input: &Block, speakers: bool, quiet: bool) {
        if input.channels > self.channels || quiet && input.channels != self.channels {
            let channels = input.channels;
            let mut ring = vec![0.0; self.frames * channels];
            if !quiet {
                for (to, from) in ring
                    .chunks_exact_mut(channels)
                    .zip(self.ring.chunks_exact(self.channels))
                {
                    if self.channels == 1 && channels <= 4 && speakers {
                        to[..2].fill(from[0]);
                    } else {
                        to[..from.len()].copy_from_slice(from);
                    }
                }
            }
            self.ring = ring;
            self.channels = channels;
        }
        let mut wide = Block::default();
        let input = if input.channels == self.channels {
            input
        } else {
            wide.reset(self.channels);
            wide.add(input, speakers);
            &wide
        };
        for (index, frame) in input.data.chunks_exact(self.channels).enumerate() {
            let at = (self.write + index) % self.frames * self.channels;
            self.ring[at..at + self.channels].copy_from_slice(frame);
        }
        self.write = (self.write + QUANTUM) % self.frames;
    }

    // `ahead` reads before this quantum's input is stored, which takes a delay of at least one
    fn load(&self, delay: &Values, out: &mut Block, rate: u32, ahead: bool) {
        out.reset(self.channels);
        out.silent = false;
        let start = if ahead {
            self.write
        } else {
            self.write + self.frames - QUANTUM
        };
        let least = if ahead { QUANTUM as f64 } else { 0.0 };
        let most = (self.frames - 1 - if ahead { 0 } else { QUANTUM }) as f64;
        for (index, frame) in out.data.chunks_exact_mut(self.channels).enumerate() {
            let back =
                (f64::from(delay.data[index]) * f64::from(rate)).clamp(least, most.max(least));
            let back = if (back - back.round()).abs() < 1e-3 {
                back.round()
            } else {
                back
            };
            let whole = back as usize;
            let along = back.fract() as f32;
            let near = (start + index + self.frames - whole) % self.frames;
            let far = (near + self.frames - 1) % self.frames;
            for (channel, slot) in frame.iter_mut().enumerate() {
                let here = self.ring[near * self.channels + channel];
                *slot = if along == 0.0 {
                    here
                } else {
                    here + (self.ring[far * self.channels + channel] - here) * along
                };
            }
        }
    }
}

pub(crate) struct Iir {
    forward: Vec<f64>,
    back: Vec<f64>,
    state: Vec<Vec<f64>>,
}

impl Iir {
    // the first feedback coefficient is not zero
    pub(crate) fn new(forward: &[f64], back: &[f64]) -> Self {
        let order = forward.len().max(back.len());
        let scaled = |terms: &[f64]| {
            let mut terms: Vec<f64> = terms.iter().map(|term| term / back[0]).collect();
            terms.resize(order, 0.0);
            terms
        };
        Self {
            forward: scaled(forward),
            back: scaled(back),
            state: Vec::new(),
        }
    }

    fn run(&mut self, block: &mut Block) {
        let order = self.forward.len();
        self.state.resize(block.channels, vec![0.0; order]);
        for frame in block.data.chunks_exact_mut(block.channels) {
            for (sample, state) in frame.iter_mut().zip(&mut self.state) {
                let input = f64::from(*sample);
                let output = self.forward[0] * input + state[0];
                for index in 1..order {
                    let next = state.get(index).copied().unwrap_or(0.0);
                    let value = self.forward[index] * input - self.back[index] * output + next;
                    state[index - 1] = if value.abs() < 1e-24 { 0.0 } else { value };
                }
                *sample = output as f32;
            }
        }
    }

    // the gain and phase shift at a frequency
    pub(crate) fn response(&self, frequency: f64, rate: u32) -> (f32, f32) {
        let nyquist = f64::from(rate) / 2.0;
        if !(0.0..=nyquist).contains(&frequency) {
            return (f32::NAN, f32::NAN);
        }
        let turn = -PI * frequency / nyquist;
        let sum = |terms: &[f64]| {
            terms
                .iter()
                .enumerate()
                .fold((0.0, 0.0), |(re, im), (n, term)| {
                    let (sin, cos) = (turn * n as f64).sin_cos();
                    (re + term * cos, im + term * sin)
                })
        };
        let (top, bottom) = (sum(&self.forward), sum(&self.back));
        let size = bottom.0 * bottom.0 + bottom.1 * bottom.1;
        let re = (top.0 * bottom.0 + top.1 * bottom.1) / size;
        let im = (top.1 * bottom.0 - top.0 * bottom.1) / size;
        (re.hypot(im) as f32, im.atan2(re) as f32)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Space {
    pub(crate) hrtf: bool,
    pub(crate) distance_model: &'static str,
    pub(crate) ref_distance: f64,
    pub(crate) max_distance: f64,
    pub(crate) rolloff_factor: f64,
    pub(crate) cone_inner_angle: f64,
    pub(crate) cone_outer_angle: f64,
    pub(crate) cone_outer_gain: f64,
}

impl Default for Space {
    fn default() -> Self {
        Self {
            hrtf: false,
            distance_model: "inverse",
            ref_distance: 1.0,
            max_distance: 10_000.0,
            rolloff_factor: 1.0,
            cone_inner_angle: 360.0,
            cone_outer_angle: 360.0,
            cone_outer_gain: 0.0,
        }
    }
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn unit_vector(v: [f64; 3], fallback: [f64; 3]) -> [f64; 3] {
    let len = dot(v, v).sqrt();
    if len > 1e-9 && len.is_finite() {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        fallback
    }
}

impl Space {
    fn distance_gain(&self, distance: f64) -> f64 {
        let nearest = self.ref_distance;
        match self.distance_model {
            "linear" => {
                let roll = self.rolloff_factor.clamp(0.0, 1.0);
                let range = self.max_distance - nearest;
                if range <= 0.0 {
                    return 1.0;
                }
                let distance = distance.clamp(nearest, self.max_distance);
                (1.0 - roll * (distance - nearest) / range).clamp(0.0, 1.0)
            }
            "exponential" if nearest <= 0.0 => 1.0,
            "exponential" => (distance.max(nearest) / nearest)
                .powf(-self.rolloff_factor)
                .clamp(0.0, 1.0),
            _ if nearest <= 0.0 => 0.0,
            _ => {
                let span = nearest + self.rolloff_factor * (distance.max(nearest) - nearest);
                if span > 0.0 {
                    (nearest / span).min(1.0)
                } else {
                    1.0
                }
            }
        }
    }

    fn cone_gain(&self, to_listener: [f64; 3], facing: [f64; 3]) -> f64 {
        let (away, size) = (
            dot(to_listener, to_listener).sqrt(),
            dot(facing, facing).sqrt(),
        );
        let (inner, outer) = (self.cone_inner_angle, self.cone_outer_angle);
        if away < 1e-9 || size < 1e-9 || (inner >= 360.0 && outer >= 360.0) {
            return 1.0;
        }
        let cos = (dot(to_listener, facing) / (away * size)).clamp(-1.0, 1.0);
        let angle = 2.0 * cos.acos().to_degrees();
        let beyond = self.cone_outer_gain.clamp(0.0, 1.0);
        if angle <= inner {
            1.0
        } else if angle >= outer {
            beyond
        } else {
            1.0 + (beyond - 1.0) * (angle - inner) / (outer - inner)
        }
    }

    // the listener is its position, its forward direction and its up direction
    pub(crate) fn pan_and_gain(
        &self,
        position: [f64; 3],
        facing: [f64; 3],
        listener: [f64; 9],
    ) -> (f64, f64) {
        let [px, py, pz, fx, fy, fz, ux, uy, uz] = listener;
        let forward = unit_vector([fx, fy, fz], [0.0, 0.0, -1.0]);
        let up = unit_vector([ux, uy, uz], [0.0, 1.0, 0.0]);
        let right = unit_vector(cross(forward, up), [1.0, 0.0, 0.0]);
        let up = cross(right, forward);
        let away = [position[0] - px, position[1] - py, position[2] - pz];
        let distance = dot(away, away).sqrt();
        let gain =
            self.distance_gain(distance) * self.cone_gain([-away[0], -away[1], -away[2]], facing);
        let rise = dot(away, up);
        let level = [
            away[0] - up[0] * rise,
            away[1] - up[1] * rise,
            away[2] - up[2] * rise,
        ];
        let reach = dot(level, level).sqrt();
        let pan = if reach < 1e-9 {
            0.0
        } else {
            (dot(level, right) / reach).clamp(-1.0, 1.0).asin() / FRAC_PI_2
        };
        let shadow = if self.hrtf && pan.abs() > 0.05 {
            1.0 - 0.04 * pan.abs()
        } else {
            1.0
        };
        (pan, (gain * shadow).clamp(0.0, 1.0))
    }
}

pub(crate) trait Processor: Send {
    // false when it has no more to say unless it is given input
    fn process(
        &mut self,
        inputs: &[Block],
        outputs: &mut [Block],
        params: &[Values],
        quantum: Quantum,
    ) -> bool;
}

pub(crate) type Heard = Arc<Mutex<Tape>>;

// the last stretch of stereo a stream destination heard, read by any number of recorders
#[derive(Default)]
pub(crate) struct Tape {
    samples: VecDeque<f32>,
    end: u64,
}

impl Tape {
    pub(crate) fn end(&self) -> u64 {
        self.end
    }

    pub(crate) fn write(&mut self, samples: &[f32], most: usize) {
        self.samples.extend(samples);
        self.end += samples.len() as u64;
        let extra = self.samples.len().saturating_sub(most);
        self.samples.drain(..extra);
    }

    // fills out with what was heard from a position and returns where to read next
    pub(crate) fn read(&self, from: u64, out: &mut [f32]) -> u64 {
        let start = self.end - self.samples.len() as u64;
        let from = from.max(start);
        let heard = self.samples.range((from - start) as usize..);
        let count = heard.len().min(out.len());
        for (slot, sample) in out.iter_mut().zip(heard) {
            *slot = *sample;
        }
        from + count as u64
    }
}

pub(crate) enum Dsp {
    // passes its input on, as a destination does
    Pass,
    Gain,
    Biquad(BiquadFilter),
    Iir(Iir),
    Compressor(DynamicsCompressorNode),
    Delay(DelayLine),
    StereoPanner(StereoPannerNode),
    Spatial {
        space: Space,
        listener: Vec<Param>,
        panner: StereoPannerNode,
    },
    Analyser(AnalyserTap),
    Convolver {
        node: ConvolverNode,
        frames: usize,
        stereo: bool,
    },
    Shaper {
        node: WaveShaperNode,
        curved: bool,
    },
    Splitter,
    Merger,
    Constant(Schedule),
    Oscillator(Oscillator),
    Player(Player),
    Media(Option<AudioRender>),
    // keeps what it hears, in stereo, for whoever reads the stream
    Capture(Heard),
    Script(Box<ScriptTap>),
    Worklet {
        processor: Box<dyn Processor>,
        // the channels of each output, or none to follow a single input
        shape: Option<Vec<usize>>,
        active: bool,
    },
}

// one buffer of sound for a ScriptProcessorNode's page to answer
pub(crate) struct ScriptBlock {
    pub(crate) context: u32,
    pub(crate) node: u32,
    // the frame its last quantum started at
    pub(crate) frame: u64,
    pub(crate) input: Vec<Vec<f32>>,
}

// gathers buffers of input for the page and plays its answers two buffers later
pub(crate) struct ScriptTap {
    pub(crate) context: u32,
    pub(crate) node: u32,
    pub(crate) size: usize,
    pub(crate) outputs: usize,
    pub(crate) asks: Sender<ScriptBlock>,
    pub(crate) answers: Receiver<Vec<Arc<[f32]>>>,
    // how many answers an offline render still has to wait for
    pub(crate) awaited: Option<Arc<AtomicU32>>,
    pub(crate) waker: Option<Waker>,
    pub(crate) input: Vec<Vec<f32>>,
    pub(crate) playing: Vec<Arc<[f32]>>,
    pub(crate) at: usize,
    // buffers asked for and not played yet
    pub(crate) pending: usize,
}

impl ScriptTap {
    // a page that falls this far behind misses buffers, so its delay stays bounded
    const MOST_PENDING: usize = 8;

    fn run(&mut self, input: &Block, out: &mut Block, quantum: Quantum) {
        out.reset(self.outputs);
        for (channel, samples) in self.playing.iter().enumerate() {
            out.silent = false;
            let slots = out.data[channel..].iter_mut().step_by(self.outputs);
            for (slot, sample) in slots.zip(&samples[self.at..]) {
                *slot = *sample;
            }
        }
        for (channel, heard) in self.input.iter_mut().enumerate() {
            heard.extend(input.data[channel..].iter().step_by(input.channels));
        }
        self.at += QUANTUM;
        if self.at < self.size {
            return;
        }
        self.at = 0;
        self.playing = self.answers.try_recv().unwrap_or_default();
        self.pending -= usize::from(!self.playing.is_empty());
        let input = self.input.iter_mut().map(std::mem::take).collect();
        if self.pending == Self::MOST_PENDING {
            return;
        }
        let ask = ScriptBlock {
            context: self.context,
            node: self.node,
            frame: quantum.frame,
            input,
        };
        if self.asks.send(ask).is_err() {
            return;
        }
        self.pending += 1;
        if let Some(awaited) = &self.awaited {
            awaited.fetch_add(1, Ordering::Release);
        }
        if let Some(waker) = &self.waker {
            waker();
        }
    }
}

pub(crate) struct Unit {
    pub(crate) dsp: Dsp,
    pub(crate) mixing: Mixing,
    pub(crate) params: Vec<Param>,
    pub(crate) inputs: usize,
    pub(crate) outputs: usize,
    // how many frames of silence it has been given
    quiet: u64,
}

pub(crate) type SharedUnit = Arc<Mutex<Unit>>;

impl Unit {
    pub(crate) fn new(dsp: Dsp, params: Vec<Param>) -> Self {
        let inputs = match dsp {
            Dsp::Constant(_) | Dsp::Oscillator(_) | Dsp::Player(_) | Dsp::Media(_) => 0,
            _ => 1,
        };
        let outputs = usize::from(!matches!(dsp, Dsp::Capture(_)));
        Self {
            dsp,
            mixing: Mixing::default(),
            params,
            inputs,
            outputs,
            quiet: 0,
        }
    }

    pub(crate) fn schedule(&mut self) -> Option<&mut Schedule> {
        match &mut self.dsp {
            Dsp::Constant(schedule) => Some(schedule),
            Dsp::Oscillator(oscillator) => Some(&mut oscillator.schedule),
            Dsp::Player(player) => Some(&mut player.schedule),
            _ => None,
        }
    }

    // renders even when nothing it feeds is heard
    fn is_root(&mut self, held: bool) -> bool {
        match &self.dsp {
            Dsp::Capture(_) | Dsp::Analyser(_) | Dsp::Worklet { .. } => held,
            _ => self.schedule().is_some_and(|schedule| schedule.is_live()),
        }
    }

    // how long it can sound after its input stops
    fn tail(&self, rate: u32) -> u64 {
        match &self.dsp {
            Dsp::Biquad(_) | Dsp::Iir(_) => u64::from(rate / 2),
            Dsp::Delay(line) => line.frames as u64,
            Dsp::Convolver { frames, .. } => (*frames + 4 * QUANTUM) as u64,
            Dsp::Shaper { .. } => QUANTUM as u64,
            _ => 0,
        }
    }

    fn is_over(&mut self, rate: u32) -> bool {
        if let Dsp::Worklet { active, .. } = self.dsp {
            return !active && self.quiet > 0;
        }
        match self.schedule() {
            Some(schedule) => !schedule.is_live(),
            None => self.quiet > self.tail(rate),
        }
    }

    fn run(
        &mut self,
        phase: Phase,
        inputs: &[Block],
        params: &[Values],
        out: &mut Vec<Block>,
        quantum: Quantum,
    ) {
        if phase != Phase::Write {
            out.resize_with(self.outputs, Block::default);
        }
        let speakers = self.mixing.speakers;
        if phase != Phase::Read {
            if inputs.iter().all(|input| input.silent) {
                self.quiet = self.quiet.saturating_add(QUANTUM as u64);
            } else {
                self.quiet = 0;
            }
        }
        let rested = self.quiet > self.tail(quantum.rate);
        let input = inputs.first();
        let channels = input.map_or(1, |input| input.channels.max(1));
        if phase == Phase::Silent {
            for block in out {
                block.reset(channels);
            }
            return;
        }
        match &mut self.dsp {
            Dsp::Pass => out[0].copy(&inputs[0]),
            Dsp::Gain => {
                out[0].copy(&inputs[0]);
                if !out[0].silent {
                    let frames = out[0].data.chunks_exact_mut(channels);
                    for (frame, gain) in frames.zip(&params[0].data) {
                        for sample in frame {
                            *sample *= gain;
                        }
                    }
                }
            }
            Dsp::Biquad(filter) => {
                out[0].copy(&inputs[0]);
                if rested {
                    return;
                }
                out[0].silent = false;
                let kind = filter.params().filter_type;
                let at = |index: usize| BiquadParams {
                    filter_type: kind,
                    frequency: params[0].data[index],
                    detune_cents: params[1].data[index],
                    q: params[2].data[index],
                    gain_db: params[3].data[index],
                };
                filter.set_params(at(0));
                if params.iter().all(|param| param.constant) {
                    filter.process_interleaved(&mut out[0].data, channels, quantum.rate);
                } else {
                    for (index, frame) in out[0].data.chunks_exact_mut(channels).enumerate() {
                        filter.set_params(at(index));
                        filter.process_interleaved(frame, channels, quantum.rate);
                    }
                }
            }
            Dsp::Iir(filter) => {
                out[0].copy(&inputs[0]);
                if !rested {
                    out[0].silent = false;
                    filter.run(&mut out[0]);
                }
            }
            Dsp::Compressor(node) => {
                out[0].reset(2);
                out[0].add(&inputs[0], true);
                out[0].silent = false;
                node.set_params(DynamicsCompressorParams {
                    threshold_db: params[0].data[0],
                    knee_db: params[1].data[0],
                    ratio: params[2].data[0],
                    attack_secs: params[3].data[0],
                    release_secs: params[4].data[0],
                });
                node.process_interleaved(&mut out[0].data, 2, quantum.rate);
            }
            Dsp::Delay(line) => {
                if phase != Phase::Read {
                    line.store(&inputs[0], speakers, rested);
                }
                if phase == Phase::Write {
                    return;
                }
                if rested {
                    out[0].reset(line.channels);
                } else {
                    let ahead = phase == Phase::Read;
                    line.load(&params[0], &mut out[0], quantum.rate, ahead);
                }
            }
            Dsp::StereoPanner(panner) => {
                out[0].reset(2);
                if !inputs[0].silent {
                    out[0].silent = false;
                    spread(panner, &inputs[0], &mut out[0], &params[0].data);
                }
            }
            Dsp::Spatial {
                space,
                listener,
                panner,
            } => {
                out[0].reset(2);
                let mut ears = [0.0; 9];
                for (slot, param) in ears.iter_mut().zip(listener) {
                    *slot = f64::from(param.read(quantum));
                }
                if inputs[0].silent {
                    return;
                }
                out[0].silent = false;
                let at = |index: usize| f64::from(params[index].data[0]);
                let (pan, gain) =
                    space.pan_and_gain([at(0), at(1), at(2)], [at(3), at(4), at(5)], ears);
                spread(panner, &inputs[0], &mut out[0], &[pan as f32; QUANTUM]);
                for sample in &mut out[0].data {
                    *sample *= gain as f32;
                }
            }
            Dsp::Analyser(tap) => {
                out[0].copy(&inputs[0]);
                tap.push_interleaved(&inputs[0].data, channels);
            }
            Dsp::Convolver {
                node,
                frames,
                stereo,
            } => {
                let wide = if *stereo { 2 } else { channels };
                out[0].reset(wide);
                if *frames > 0 && !rested {
                    out[0].add(&inputs[0], true);
                    out[0].silent = false;
                    node.process_interleaved(&mut out[0].data, wide);
                }
            }
            Dsp::Shaper { node, curved } => {
                out[0].copy(&inputs[0]);
                if *curved {
                    out[0].silent = false;
                    node.process_interleaved(&mut out[0].data, channels);
                }
            }
            Dsp::Splitter => {
                for (channel, block) in out.iter_mut().enumerate() {
                    block.reset(1);
                    if channel < channels && !inputs[0].silent {
                        block.silent = false;
                        let samples = inputs[0].data[channel..].iter().step_by(channels);
                        for (slot, sample) in block.data.iter_mut().zip(samples) {
                            *slot = *sample;
                        }
                    }
                }
            }
            Dsp::Merger => {
                out[0].reset(inputs.len());
                for (channel, input) in inputs.iter().enumerate().filter(|(_, i)| !i.silent) {
                    out[0].silent = false;
                    let slots = out[0].data[channel..].iter_mut().step_by(inputs.len());
                    for (slot, sample) in slots.zip(&input.data) {
                        *slot = *sample;
                    }
                }
            }
            Dsp::Constant(schedule) => {
                let (first, end, _) = schedule.span(quantum);
                out[0].reset(1);
                out[0].silent = first >= end;
                out[0].data[first..end].copy_from_slice(&params[0].data[first..end]);
            }
            Dsp::Oscillator(oscillator) => {
                out[0].reset(1);
                oscillator.run(params, &mut out[0], quantum);
            }
            Dsp::Player(player) => {
                out[0].reset(player.channels.len().max(1));
                player.run(params, &mut out[0], quantum);
            }
            Dsp::Media(render) => {
                out[0].reset(2);
                if let Some(render) = render {
                    render.render(&mut out[0].data, 2);
                    out[0].silent = false;
                }
            }
            Dsp::Capture(heard) => {
                let mut stereo = Block::default();
                stereo.reset(2);
                stereo.add(&inputs[0], true);
                lock(heard).write(&stereo.data, quantum.rate as usize * 2 * 10);
            }
            Dsp::Script(tap) => tap.run(&inputs[0], &mut out[0], quantum),
            Dsp::Worklet {
                processor,
                shape,
                active,
            } => {
                for (index, block) in out.iter_mut().enumerate() {
                    let wide = match shape {
                        Some(shape) => shape[index],
                        None if inputs.len() == 1 && self.outputs == 1 => channels,
                        None => 1,
                    };
                    block.reset(wide);
                }
                if *active || inputs.iter().any(|input| input.channels > 0) {
                    *active = processor.process(inputs, out, params, quantum);
                    for block in out {
                        block.silent = false;
                    }
                }
            }
        }
    }
}

fn spread(panner: &mut StereoPannerNode, input: &Block, out: &mut Block, pans: &[f32; QUANTUM]) {
    let input_frames = input.data.chunks_exact(input.channels);
    for ((frame, slot), pan) in input_frames.zip(out.data.as_chunks_mut::<2>().0).zip(pans) {
        panner.set_pan(*pan);
        if let [mono] = frame {
            panner.process_mono_to_stereo(&[*mono], slot);
        } else {
            slot.copy_from_slice(&frame[..2]);
            panner.process_interleaved(slot, 2);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sink {
    Input(usize),
    Param(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Edge {
    pub(crate) output: usize,
    pub(crate) to: u32,
    pub(crate) sink: Sink,
}

struct Entry {
    unit: SharedUnit,
    edges: Vec<Edge>,
    // script no longer has it, so it goes once it has nothing left to sound
    abandoned: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Whole,
    // a delay inside a cycle gives its output before it takes its input
    Read,
    Write,
    // in a cycle that no delay breaks
    Silent,
}

struct Step {
    id: u32,
    unit: SharedUnit,
    phase: Phase,
    abandoned: bool,
    // where its output goes in the list of blocks
    slot: usize,
    inputs: Vec<Vec<(usize, usize)>>,
    params: Vec<(Param, Vec<(usize, usize)>)>,
    mixed: Vec<Block>,
    values: Vec<Values>,
}

pub(crate) struct Graph {
    entries: HashMap<u32, Entry>,
    destination: u32,
    pub(crate) rate: u32,
    frame: u64,
    dirty: bool,
    steps: Vec<Step>,
    blocks: Vec<Vec<Block>>,
    // rendered but not yet asked for, as interleaved device frames
    spare: Vec<f32>,
    spare_channels: usize,
}

impl Graph {
    pub(crate) fn new(destination: u32, rate: u32) -> Self {
        Self {
            entries: HashMap::new(),
            destination,
            rate,
            frame: 0,
            dirty: true,
            steps: Vec::new(),
            blocks: Vec::new(),
            spare: Vec::new(),
            spare_channels: 0,
        }
    }

    pub(crate) fn frame(&self) -> u64 {
        self.frame
    }

    pub(crate) fn insert(&mut self, id: u32, unit: SharedUnit) {
        self.entries.insert(
            id,
            Entry {
                unit,
                edges: Vec::new(),
                abandoned: false,
            },
        );
    }

    pub(crate) fn connect(&mut self, from: u32, edge: Edge) {
        if let Some(entry) = self.entries.get_mut(&from)
            && !entry.edges.contains(&edge)
        {
            entry.edges.push(edge);
            self.dirty = true;
        }
    }

    pub(crate) fn disconnect(&mut self, from: u32, mut cut: impl FnMut(&Edge) -> bool) {
        if let Some(entry) = self.entries.get_mut(&from) {
            entry.edges.retain(|edge| !cut(edge));
            self.dirty = true;
        }
    }

    pub(crate) fn abandon(&mut self, id: u32) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.abandoned = true;
            self.dirty = true;
        }
    }

    // a source started, or a node changed its inputs or outputs
    pub(crate) fn touch(&mut self) {
        self.dirty = true;
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.dirty = true;
    }

    fn plan(&mut self) {
        self.dirty = false;
        let mut incoming: HashMap<u32, Vec<(u32, usize, Sink)>> = HashMap::new();
        for (&from, entry) in &self.entries {
            for edge in &entry.edges {
                let feeds = incoming.entry(edge.to).or_default();
                feeds.push((from, edge.output, edge.sink));
            }
        }
        let mut found: Vec<u32> = self
            .entries
            .iter()
            .filter(|(id, entry)| {
                **id == self.destination || lock(&entry.unit).is_root(!entry.abandoned)
            })
            .map(|(id, _)| *id)
            .collect();
        found.sort_unstable();
        let mut index: HashMap<u32, usize> = found.iter().copied().zip(0..).collect();
        let mut next = 0;
        while let Some(id) = found.get(next) {
            next += 1;
            for (from, ..) in incoming.get(id).into_iter().flatten() {
                index.entry(*from).or_insert_with(|| {
                    found.push(*from);
                    found.len() - 1
                });
            }
        }
        self.entries
            .retain(|id, entry| !entry.abandoned || index.contains_key(id));
        let needs: Vec<Vec<usize>> = found
            .iter()
            .map(|id| {
                let feeds = incoming.get(id).into_iter().flatten();
                feeds.map(|(from, ..)| index[from]).collect()
            })
            .collect();
        let delays: Vec<bool> = found
            .iter()
            .map(|id| matches!(lock(&self.entries[id].unit).dsp, Dsp::Delay(_)))
            .collect();
        let order = arrange(&needs, &delays);
        let mut slots = vec![0; found.len()];
        for (slot, (node, _)) in order
            .iter()
            .filter(|(_, phase)| *phase != Phase::Write)
            .enumerate()
        {
            slots[*node] = slot;
        }
        self.blocks = vec![Vec::new(); found.len()];
        self.steps = order
            .into_iter()
            .map(|(node, phase)| {
                let id = found[node];
                let entry = &self.entries[&id];
                let unit = lock(&entry.unit);
                let mut inputs = vec![Vec::new(); unit.inputs];
                let mut params: Vec<_> = unit
                    .params
                    .iter()
                    .map(|param| (param.clone(), Vec::new()))
                    .collect();
                let mut feeds = incoming.get(&id).cloned().unwrap_or_default();
                feeds.sort_unstable_by_key(|(from, output, _)| (*from, *output));
                for (from, output, sink) in feeds {
                    let source = (slots[index[&from]], output);
                    match sink {
                        Sink::Input(input) => inputs[input].push(source),
                        Sink::Param(param) => params[param].1.push(source),
                    }
                }
                Step {
                    id,
                    unit: entry.unit.clone(),
                    phase,
                    abandoned: entry.abandoned,
                    slot: slots[node],
                    mixed: vec![Block::default(); inputs.len()],
                    values: vec![Values::default(); params.len()],
                    inputs,
                    params,
                }
            })
            .collect();
    }

    // one quantum; sources that finish are added to `ended`
    fn quantum(&mut self, ended: &mut Vec<u32>) {
        if self.dirty {
            self.plan();
        }
        let quantum = Quantum {
            frame: self.frame,
            rate: self.rate,
        };
        self.frame += QUANTUM as u64;
        for step in &mut self.steps {
            let mut unit = lock(&step.unit);
            let bare = matches!(unit.dsp, Dsp::Worklet { .. });
            if step.phase != Phase::Read {
                for (mixed, sources) in step.mixed.iter_mut().zip(&step.inputs) {
                    gather(mixed, sources, &self.blocks, unit.mixing, bare);
                }
            }
            if step.phase != Phase::Write {
                for (values, (param, sources)) in step.values.iter_mut().zip(&step.params) {
                    let mut sum = None;
                    for &(slot, output) in sources {
                        // a cycle's blocks are empty until its first quantum is over
                        if let Some(block) = self.blocks[slot].get(output)
                            && !block.silent
                        {
                            let sum = sum.get_or_insert_with(|| {
                                let mut sum = Block::default();
                                sum.reset(1);
                                sum
                            });
                            sum.add(block, true);
                        }
                    }
                    let modulation = sum
                        .as_ref()
                        .and_then(|sum: &Block| <&[f32; QUANTUM]>::try_from(&sum.data[..]).ok());
                    param.fill(quantum, modulation, values);
                }
            }
            let live = unit.schedule().is_some_and(|schedule| schedule.is_live());
            let mut out = std::mem::take(&mut self.blocks[step.slot]);
            unit.run(step.phase, &step.mixed, &step.values, &mut out, quantum);
            self.blocks[step.slot] = out;
            if live && unit.schedule().is_some_and(|schedule| schedule.done) {
                ended.push(step.id);
            }
            if step.abandoned && unit.is_over(self.rate) {
                self.entries.remove(&step.id);
                self.dirty = true;
            }
        }
    }

    // the destination's block of the last quantum
    fn output(&self) -> Option<&Block> {
        let step = self.steps.iter().find(|step| step.id == self.destination)?;
        self.blocks[step.slot].first()
    }

    pub(crate) fn render(&mut self, out: &mut [f32], channels: usize, ended: &mut Vec<u32>) {
        if self.spare_channels != channels {
            self.spare.clear();
            self.spare_channels = channels;
        }
        let ready = self.spare.len().min(out.len());
        let (head, rest) = out.split_at_mut(ready);
        head.copy_from_slice(&self.spare[..ready]);
        self.spare.drain(..ready);
        let mut device = Block::default();
        for part in rest.chunks_mut(QUANTUM * channels) {
            self.quantum(ended);
            device.reset(channels);
            if let Some(block) = self.output() {
                device.add(block, true);
            }
            part.copy_from_slice(&device.data[..part.len()]);
            self.spare.extend_from_slice(&device.data[part.len()..]);
        }
    }
}

fn gather(
    mixed: &mut Block,
    sources: &[(usize, usize)],
    blocks: &[Vec<Block>],
    mixing: Mixing,
    bare: bool,
) {
    let found = || {
        sources
            .iter()
            .filter_map(|&(slot, output)| blocks[slot].get(output))
    };
    let widest = found().map(|block| block.channels).max().unwrap_or(1);
    let channels = match mixing.mode {
        CountMode::Max => widest,
        CountMode::ClampedMax => widest.min(mixing.count),
        CountMode::Explicit => mixing.count,
    };
    if let [(slot, output)] = sources
        && let Some(block) = blocks[*slot].get(*output)
        && block.channels == channels
    {
        mixed.copy(block);
        return;
    }
    mixed.reset(if bare && sources.is_empty() {
        0
    } else {
        channels
    });
    for block in found() {
        mixed.add(block, mixing.speakers);
    }
}

// the order to render in, from what each node needs rendered first
fn arrange(needs: &[Vec<usize>], delays: &[bool]) -> Vec<(usize, Phase)> {
    let mut order = Vec::with_capacity(needs.len());
    for group in cycles(needs) {
        if let [node] = group[..]
            && !needs[node].contains(&node)
        {
            order.push((node, Phase::Whole));
            continue;
        }
        let breaks: Vec<usize> = group.iter().copied().filter(|node| delays[*node]).collect();
        order.extend(breaks.iter().map(|node| (*node, Phase::Read)));
        let within: HashMap<usize, usize> = group.iter().copied().zip(0..).collect();
        let cut: Vec<Vec<usize>> = group
            .iter()
            .map(|node| {
                if delays[*node] {
                    return Vec::new();
                }
                let inner = needs[*node].iter().filter(|from| !delays[**from]);
                inner.filter_map(|from| within.get(from).copied()).collect()
            })
            .collect();
        for part in cycles(&cut) {
            let looped = part.len() > 1 || cut[part[0]].contains(&part[0]);
            let phase = if looped { Phase::Silent } else { Phase::Whole };
            let nodes = part.iter().map(|inner| group[*inner]);
            order.extend(
                nodes
                    .filter(|node| !delays[*node])
                    .map(|node| (node, phase)),
            );
        }
        order.extend(breaks.iter().map(|node| (*node, Phase::Write)));
    }
    order
}

// tarjan's strongly connected components, each after everything it needs
fn cycles(needs: &[Vec<usize>]) -> Vec<Vec<usize>> {
    const UNSEEN: usize = usize::MAX;
    let count = needs.len();
    let (mut seen, mut low) = (vec![UNSEEN; count], vec![0; count]);
    let mut open = vec![false; count];
    let (mut stack, mut groups, mut clock) = (Vec::new(), Vec::new(), 0);
    for root in 0..count {
        if seen[root] != UNSEEN {
            continue;
        }
        let mut walk = vec![(root, 0)];
        while let Some((node, next)) = walk.last_mut() {
            let node = *node;
            if *next == 0 {
                (seen[node], low[node]) = (clock, clock);
                clock += 1;
                stack.push(node);
                open[node] = true;
            }
            if let Some(&need) = needs[node].get(*next) {
                *next += 1;
                if seen[need] == UNSEEN {
                    walk.push((need, 0));
                } else if open[need] {
                    low[node] = low[node].min(seen[need]);
                }
                continue;
            }
            walk.pop();
            if let Some((parent, _)) = walk.last() {
                low[*parent] = low[*parent].min(low[node]);
            }
            if low[node] == seen[node] {
                let start = stack
                    .iter()
                    .rposition(|held| *held == node)
                    .expect("a component's root is on the stack");
                let group = stack.split_off(start);
                for member in &group {
                    open[*member] = false;
                }
                groups.push(group);
            }
        }
    }
    groups
}

pub(crate) fn biquad(rate: u32) -> BiquadFilter {
    let params = BiquadParams {
        filter_type: BiquadFilterType::Lowpass,
        ..BiquadParams::default()
    };
    BiquadFilter::new(params, rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn free(value: f32) -> Param {
        Param::new(value, f32::MIN, f32::MAX)
    }

    fn shared(dsp: Dsp, params: Vec<Param>) -> SharedUnit {
        Arc::new(Mutex::new(Unit::new(dsp, params)))
    }

    fn constant(value: f32) -> SharedUnit {
        let schedule = Schedule {
            start: Some(0.0),
            ..Schedule::default()
        };
        shared(Dsp::Constant(schedule), vec![free(value)])
    }

    fn wire(output: usize, to: u32, input: usize) -> Edge {
        Edge {
            output,
            to,
            sink: Sink::Input(input),
        }
    }

    // node 0 is the destination
    fn graph(units: Vec<(u32, SharedUnit)>, edges: &[(u32, Edge)]) -> Graph {
        let mut graph = Graph::new(0, RATE);
        graph.insert(0, shared(Dsp::Pass, Vec::new()));
        for (id, unit) in units {
            graph.insert(id, unit);
        }
        for (from, edge) in edges {
            graph.connect(*from, *edge);
        }
        graph
    }

    fn mono(graph: &mut Graph, frames: usize) -> Vec<f32> {
        let mut out = vec![0.0; frames];
        graph.render(&mut out, 1, &mut Vec::new());
        out
    }

    fn close(value: f32, expected: f32) {
        assert!((value - expected).abs() < 1e-4, "{value} is not {expected}");
    }

    #[test]
    fn a_tape_serves_readers_at_their_own_positions() {
        let mut tape = Tape::default();
        tape.write(&[1.0, 2.0, 3.0, 4.0], 6);
        let late = tape.end();
        let mut out = [0.0; 2];
        let next = tape.read(0, &mut out);
        assert_eq!((next, out), (2, [1.0, 2.0]));
        tape.write(&[5.0, 6.0, 7.0, 8.0], 6);
        assert_eq!((tape.read(late, &mut out), out), (6, [5.0, 6.0]));
        assert_eq!((tape.read(0, &mut out), out), (4, [3.0, 4.0]));
        let mut out = [0.0; 4];
        assert_eq!((tape.read(6, &mut out), out), (8, [7.0, 8.0, 0.0, 0.0]));
        assert_eq!(tape.read(8, &mut out), 8);
    }

    #[test]
    fn ramps_run_from_the_event_before_them() {
        let param = free(1.0);
        param.schedule(1.0, Automation::Set(2.0), 0.0);
        param.schedule(2.0, Automation::Linear(4.0), 0.0);
        param.schedule(4.0, Automation::Exponential(1.0), 0.0);
        let line = lock(&param.0);
        close(line.at(0.5), 1.0);
        close(line.at(1.5), 3.0);
        close(line.at(3.0), 2.0);
        close(line.at(9.0), 1.0);
    }

    #[test]
    fn a_ramp_with_nothing_before_it_runs_from_now() {
        let param = free(1.0);
        param.schedule(3.0, Automation::Linear(3.0), 1.0);
        close(lock(&param.0).at(2.0), 2.0);
        // an exponential ramp cannot leave zero
        let zero = free(0.0);
        zero.schedule(2.0, Automation::Exponential(5.0), 0.0);
        close(lock(&zero.0).at(1.0), 0.0);
        close(lock(&zero.0).at(2.0), 5.0);
    }

    #[test]
    fn targets_decay_and_ramps_leave_them_smoothly() {
        let param = free(1.0);
        let fall = Automation::Target {
            goal: 0.0,
            constant: 1.0,
        };
        param.schedule(0.0, fall, 0.0);
        close(lock(&param.0).at(1.0), (-1.0f32).exp());
        param.schedule(2.0, Automation::Linear(0.0), 1.0);
        close(lock(&param.0).at(1.5), (-1.0f32).exp() / 2.0);
    }

    #[test]
    fn curves_refuse_overlaps_and_hold_their_last_value() {
        let param = free(0.0);
        let curve = |values: &[f32]| Automation::Curve {
            values: values.into(),
            duration: 2.0,
        };
        assert!(param.schedule(1.0, curve(&[0.0, 1.0, 5.0]), 0.0));
        assert!(!param.schedule(2.0, Automation::Set(1.0), 0.0));
        assert!(!param.schedule(2.5, curve(&[1.0, 2.0]), 0.0));
        assert!(param.schedule(3.0, Automation::Set(9.0), 0.0));
        let line = lock(&param.0);
        close(line.at(1.5), 0.5);
        close(line.at(2.5), 3.0);
        close(line.at(3.0), 9.0);
    }

    #[test]
    fn holding_stops_a_ramp_where_it_is() {
        let param = free(0.0);
        param.schedule(0.0, Automation::Set(0.0), 0.0);
        param.schedule(2.0, Automation::Linear(2.0), 0.0);
        param.hold(1.0, 0.0);
        close(lock(&param.0).at(0.5), 0.5);
        close(lock(&param.0).at(5.0), 1.0);
        param.cancel(0.0, 0.5);
        close(lock(&param.0).at(5.0), 0.5);
    }

    #[test]
    fn fan_out_and_fan_in_sum_each_path_once() {
        // 1 feeds 2 and 3, which both feed 4
        let mut graph = graph(
            vec![
                (1, constant(1.0)),
                (2, shared(Dsp::Gain, vec![free(2.0)])),
                (3, shared(Dsp::Gain, vec![free(3.0)])),
                (4, shared(Dsp::Gain, vec![free(10.0)])),
            ],
            &[
                (1, wire(0, 2, 0)),
                (1, wire(0, 3, 0)),
                (2, wire(0, 4, 0)),
                (3, wire(0, 4, 0)),
                (4, wire(0, 0, 0)),
            ],
        );
        assert_eq!(mono(&mut graph, 200), vec![50.0; 200]);
    }

    #[test]
    fn a_node_can_drive_a_parameter() {
        let mut graph = graph(
            vec![
                (1, constant(1.0)),
                (2, constant(0.25)),
                (3, shared(Dsp::Gain, vec![free(0.5)])),
            ],
            &[
                (1, wire(0, 3, 0)),
                (
                    2,
                    Edge {
                        output: 0,
                        to: 3,
                        sink: Sink::Param(0),
                    },
                ),
                (3, wire(0, 0, 0)),
            ],
        );
        assert_eq!(mono(&mut graph, 128), vec![0.75; 128]);
    }

    #[test]
    fn delays_shift_by_frames_and_echo_in_a_cycle() {
        let pulse = shared(
            Dsp::Player(Player {
                schedule: Schedule {
                    start: Some(0.0),
                    ..Schedule::default()
                },
                channels: vec![Arc::from([1.0f32])],
                buffer_rate: f64::from(RATE),
                ..Player::default()
            }),
            vec![free(1.0).k_rate(), free(0.0).k_rate()],
        );
        let delay = shared(
            Dsp::Delay(DelayLine::new(1.0, RATE)),
            vec![Param::new(200.0 / RATE as f32, 0.0, 1.0)],
        );
        let mut graph = graph(
            vec![
                (1, pulse),
                (2, delay),
                (3, shared(Dsp::Gain, vec![free(0.5)])),
            ],
            &[
                (1, wire(0, 2, 0)),
                (2, wire(0, 3, 0)),
                (3, wire(0, 2, 0)),
                (2, wire(0, 0, 0)),
            ],
        );
        let out = mono(&mut graph, 1024);
        let heard: Vec<_> = (0..1024).filter(|at| out[*at] != 0.0).collect();
        assert_eq!(heard, [200, 400, 600, 800, 1000]);
        close(out[400], 0.5);
        close(out[1000], 0.0625);
    }

    #[test]
    fn a_cycle_without_a_delay_is_silent() {
        let mut graph = graph(
            vec![
                (1, constant(1.0)),
                (2, shared(Dsp::Gain, vec![free(1.0)])),
                (3, shared(Dsp::Gain, vec![free(1.0)])),
                (4, constant(0.5)),
            ],
            &[
                (1, wire(0, 2, 0)),
                (2, wire(0, 3, 0)),
                (3, wire(0, 2, 0)),
                (3, wire(0, 0, 0)),
                (4, wire(0, 0, 0)),
            ],
        );
        assert_eq!(mono(&mut graph, 128), vec![0.5; 128]);
    }

    #[test]
    fn splitting_and_merging_swaps_channels() {
        let mut merger = Unit::new(Dsp::Merger, Vec::new());
        merger.inputs = 2;
        merger.mixing.count = 1;
        merger.mixing.mode = CountMode::Explicit;
        let mut splitter = Unit::new(Dsp::Splitter, Vec::new());
        splitter.outputs = 2;
        let stereo = shared(
            Dsp::Player(Player {
                schedule: Schedule {
                    start: Some(0.0),
                    ..Schedule::default()
                },
                channels: vec![Arc::from([1.0f32; 128]), Arc::from([2.0f32; 128])],
                buffer_rate: f64::from(RATE),
                ..Player::default()
            }),
            vec![free(1.0).k_rate(), free(0.0).k_rate()],
        );
        let mut graph = graph(
            vec![
                (1, stereo),
                (2, Arc::new(Mutex::new(splitter))),
                (3, Arc::new(Mutex::new(merger))),
            ],
            &[
                (1, wire(0, 2, 0)),
                (2, wire(0, 3, 1)),
                (2, wire(1, 3, 0)),
                (3, wire(0, 0, 0)),
            ],
        );
        let mut out = vec![0.0; 4];
        let mut ended = Vec::new();
        graph.render(&mut out, 2, &mut ended);
        assert_eq!(out, [2.0, 1.0, 2.0, 1.0]);
        assert_eq!(ended, [1], "the buffer was a quantum long");
        assert_eq!(graph.frame(), 128);
    }

    #[test]
    fn oscillators_start_and_stop_on_time() {
        let mut oscillator = Oscillator::new(Wave::named("sine", RATE));
        oscillator.schedule.start = Some(10.0 / f64::from(RATE));
        oscillator.schedule.stop = Some(100.0 / f64::from(RATE));
        let params = vec![free(1000.0), free(0.0)];
        let mut graph = graph(
            vec![(1, shared(Dsp::Oscillator(oscillator), params))],
            &[(1, wire(0, 0, 0))],
        );
        let out = mono(&mut graph, 128);
        for (index, sample) in out.iter().enumerate() {
            let expected = if (10..100).contains(&index) {
                (std::f32::consts::TAU * (index as f32 - 10.0) / 48.0).sin()
            } else {
                0.0
            };
            close(*sample, expected);
        }
    }

    #[test]
    fn collected_nodes_leave_once_their_tail_is_over() {
        let delay = shared(
            Dsp::Delay(DelayLine::new(0.01, RATE)),
            vec![Param::new(0.01, 0.0, 0.01)],
        );
        let source = constant(1.0);
        let mut graph = graph(
            vec![(1, source.clone()), (2, delay)],
            &[(1, wire(0, 2, 0)), (2, wire(0, 0, 0))],
        );
        mono(&mut graph, 1280);
        lock(&source).schedule().expect("a source").stop = Some(0.0);
        mono(&mut graph, 128);
        graph.abandon(1);
        graph.abandon(2);
        assert_eq!(
            mono(&mut graph, 128),
            vec![1.0; 128],
            "the tail still sounds"
        );
        mono(&mut graph, 1280);
        assert_eq!(graph.entries.len(), 1);
    }
}
