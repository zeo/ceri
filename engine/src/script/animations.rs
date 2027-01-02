// the web animations api: Element.animate, the Animation and KeyframeEffect objects, and the
// timing model behind them, whose keyframes are sampled with the page's style like a css
// animation's and drawn above it

use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::realm::{Builder, Native};
use super::*;
use crate::css::Timing;
use crate::keyframes::{
    Composite, Direction, Effect, EffectClock, EffectTiming, Stop, Track, Underlying, track,
};
use crate::motion::Moving;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnimMember {
    CurrentTime,
    SetCurrentTime,
    StartTime,
    SetStartTime,
    PlayState,
    Pending,
    Id,
    SetId,
    Effect,
    SetEffect,
    Timeline,
    Finished,
    Ready,
    PlaybackRate,
    SetPlaybackRate,
    UpdatePlaybackRate,
    ReplaceState,
    OverallProgress,
    Play,
    Pause,
    Cancel,
    Finish,
    Reverse,
    Persist,
    CommitStyles,
    // of the animations css makes
    TransitionProperty,
    AnimationName,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EffectMember {
    Target,
    PseudoElement,
    Composite,
    GetKeyframes,
    SetKeyframes,
    GetTiming,
    GetComputedTiming,
    UpdateTiming,
    // the page's timeline reads the clock every animation runs by
    TimelineTime,
}

// what an animation has been told to do and its next update carries out
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    Play,
    Pause,
}

pub(super) struct AnimInterfaces {
    prototype: ObjectHandle,
    transition_prototype: ObjectHandle,
    css_prototype: ObjectHandle,
    effect_prototype: ObjectHandle,
    pub(super) timeline: ObjectHandle,
}

struct AnimState {
    effect: Option<(u32, ObjectHandle)>,
    start: Option<f64>,
    hold: Option<f64>,
    rate: f64,
    // a rate that takes over once the pending play or pause is carried out
    next_rate: Option<f64>,
    pending: Option<Pending>,
    // the current time when the finished state was last looked at
    previous: Option<f64>,
    // bumped whenever the clock is moved, so an update set before does nothing
    generation: u64,
    finished: PromiseHandle,
    ready: PromiseHandle,
    id: String,
    order: u64,
    replace: &'static str,
    // the property of a css transition or the keyframes of a css animation
    name: Option<String>,
    // the transition or css animation in play it stands for
    styled: Option<Styled>,
}

#[derive(Clone, Copy)]
struct Styled {
    id: u64,
    transition: bool,
    // the clock both last agreed on
    clock: EffectClock,
    // script changed the effect, which is drawn from here since
    released: bool,
}

// one keyframe as script gave it
#[derive(Clone)]
struct Frame {
    offset: Option<f64>,
    computed: f64,
    easing: Timing,
    easing_text: String,
    composite: Option<Composite>,
    // each property's name in script, its name in css and its value
    values: Vec<(String, String, String)>,
}

impl Frame {
    fn at(offset: f64) -> Self {
        Self {
            offset: None,
            computed: offset,
            easing: Timing::Linear,
            easing_text: "linear".to_string(),
            composite: None,
            values: Vec::new(),
        }
    }
}

#[derive(Clone)]
struct EffectState {
    target: Option<NodeId>,
    pseudo: Option<String>,
    frames: Vec<Frame>,
    tracks: Rc<Vec<Track>>,
    timing: EffectTiming,
    auto_duration: bool,
    auto_fill: bool,
    easing: Timing,
    easing_text: String,
    composite: Composite,
    // the animation that plays it
    animation: Option<u32>,
}

impl EffectState {
    fn sampled(&self, clock: EffectClock) -> Effect {
        Effect {
            tracks: self.tracks.clone(),
            timing: self.timing,
            easing: self.easing.clone(),
            keyframe_easing: Timing::Linear,
            composite: self.composite,
            clock,
        }
    }
}

#[derive(Default)]
pub(super) struct Animations {
    states: HashMap<u32, AnimState>,
    effects: HashMap<u32, EffectState>,
    next_order: u64,
}

impl Animations {
    pub(super) fn is_empty(&self) -> bool {
        self.states.is_empty()
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        for state in self.states.values() {
            tracer.trace_promise(&state.finished);
            tracer.trace_promise(&state.ready);
            if let Some((_, effect)) = &state.effect {
                tracer.mark_object(effect.clone());
            }
        }
    }

    pub(super) fn retain(&mut self, live: impl Fn(u32) -> bool) {
        self.states.retain(|id, _| live(*id));
        self.effects.retain(|id, _| live(*id));
    }

    // the animations of the nodes that are asked about
    pub(super) fn playing_on(&self, nodes: impl Fn(NodeId) -> bool) -> Vec<u32> {
        self.effects
            .values()
            .filter(|effect| effect.target.is_some_and(&nodes))
            .filter_map(|effect| effect.animation)
            .collect()
    }

    fn effect(&self, state: &AnimState) -> Option<&EffectState> {
        self.effects.get(&state.effect.as_ref()?.0)
    }

    fn end(&self, state: &AnimState) -> f64 {
        self.effect(state)
            .map_or(0.0, |effect| effect.timing.end_time())
    }

    fn play_state(&self, state: &AnimState, now: f64) -> &'static str {
        let current = state.current(now);
        if current.is_none() && state.pending.is_none() {
            return "idle";
        }
        if state.pending == Some(Pending::Pause)
            || (state.start.is_none() && state.pending.is_none())
        {
            return "paused";
        }
        let rate = state.next_rate.unwrap_or(state.rate);
        match current {
            Some(time) if rate > 0.0 && time >= self.end(state) => "finished",
            Some(time) if rate < 0.0 && time <= 0.0 => "finished",
            _ => "running",
        }
    }

    // whether it draws now or will without being told to
    fn is_relevant(&self, state: &AnimState, now: f64) -> bool {
        match self.play_state(state, now) {
            "idle" => false,
            "finished" if state.pending.is_none() => state.current(now).is_some_and(|time| {
                self.effect(state)
                    .is_some_and(|effect| effect.timing.moment(time, state.rate).is_some())
            }),
            _ => true,
        }
    }
}

impl AnimState {
    fn running(&self, now: f64) -> Option<f64> {
        self.start.map(|start| (now - start) * self.rate)
    }

    fn current(&self, now: f64) -> Option<f64> {
        self.hold.or_else(|| self.running(now))
    }

    fn effect_clock(&self) -> EffectClock {
        EffectClock {
            start: self.start.unwrap_or(0.0),
            rate: self.rate,
            held: self.hold,
        }
    }

    fn take_next_rate(&mut self) {
        if let Some(rate) = self.next_rate.take() {
            self.rate = rate;
        }
    }
}

struct Members<'a> {
    build: &'a Builder,
    target: ObjectHandle,
}

impl Members<'_> {
    fn accessor(&self, name: &str, get: Native, set: Option<Native>) {
        let get = self.build.function(get, &format!("get {name}"), 0);
        let set = set.map(|set| self.build.function(set, &format!("set {name}"), 1));
        self.target.borrow_mut().define(
            name.to_string(),
            Property {
                slot: Slot::accessor(Some(Value::Object(get)), set.map(Value::Object)),
                enumerable: true,
                writable: false,
                configurable: true,
            },
        );
    }

    fn value(&self, name: &str, value: Value) {
        self.target.borrow_mut().define(
            name.to_string(),
            Property {
                enumerable: true,
                ..Property::data(value)
            },
        );
    }

    fn method(&self, name: &str, native: Native, length: u32) {
        let function = self.build.function(native, name, length);
        self.value(name, Value::Object(function));
    }
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    event_target: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> AnimInterfaces {
    let mut interface = |name: &'static str, parent: &ObjectHandle, native: Native, length: u32| {
        let target = new_object(JsObject::with_prototype(
            Some(parent.clone()),
            ObjectClass::Ordinary,
        ));
        build.value(
            &target,
            symbol_key!(toStringTag),
            Value::String(name.into()),
        );
        let constructor = build.constructor(native, name, length, &target);
        globals.push((name, Value::Object(constructor)));
        Members { build, target }
    };

    let animation = interface("Animation", event_target, Native::AnimConstructor, 0);
    for (name, get, set) in [
        ("id", AnimMember::Id, Some(AnimMember::SetId)),
        ("effect", AnimMember::Effect, Some(AnimMember::SetEffect)),
        ("timeline", AnimMember::Timeline, None),
        (
            "startTime",
            AnimMember::StartTime,
            Some(AnimMember::SetStartTime),
        ),
        (
            "currentTime",
            AnimMember::CurrentTime,
            Some(AnimMember::SetCurrentTime),
        ),
        (
            "playbackRate",
            AnimMember::PlaybackRate,
            Some(AnimMember::SetPlaybackRate),
        ),
        ("playState", AnimMember::PlayState, None),
        ("replaceState", AnimMember::ReplaceState, None),
        ("overallProgress", AnimMember::OverallProgress, None),
        ("pending", AnimMember::Pending, None),
        ("ready", AnimMember::Ready, None),
        ("finished", AnimMember::Finished, None),
    ] {
        animation.accessor(name, Native::Anim(get), set.map(Native::Anim));
    }
    for (name, member, length) in [
        ("cancel", AnimMember::Cancel, 0),
        ("finish", AnimMember::Finish, 0),
        ("play", AnimMember::Play, 0),
        ("pause", AnimMember::Pause, 0),
        ("updatePlaybackRate", AnimMember::UpdatePlaybackRate, 1),
        ("reverse", AnimMember::Reverse, 0),
        ("persist", AnimMember::Persist, 0),
        ("commitStyles", AnimMember::CommitStyles, 0),
    ] {
        animation.method(name, Native::Anim(member), length);
    }

    let [transition, styled] = [
        (
            "CSSTransition",
            "transitionProperty",
            AnimMember::TransitionProperty,
        ),
        ("CSSAnimation", "animationName", AnimMember::AnimationName),
    ]
    .map(|(name, property, member)| {
        let members = interface(name, &animation.target, Native::IllegalConstructor, 0);
        members.accessor(property, Native::Anim(member), None);
        members.target
    });

    let effect = interface(
        "AnimationEffect",
        object_prototype,
        Native::IllegalConstructor,
        0,
    );
    for (name, member) in [
        ("getTiming", EffectMember::GetTiming),
        ("getComputedTiming", EffectMember::GetComputedTiming),
        ("updateTiming", EffectMember::UpdateTiming),
    ] {
        effect.method(name, Native::AnimEffect(member), 0);
    }
    let keyframes = interface(
        "KeyframeEffect",
        &effect.target,
        Native::EffectConstructor,
        2,
    );
    for (name, member) in [
        ("target", EffectMember::Target),
        ("pseudoElement", EffectMember::PseudoElement),
        ("composite", EffectMember::Composite),
    ] {
        keyframes.accessor(name, Native::AnimEffect(member), None);
    }
    for (name, member, length) in [
        ("getKeyframes", EffectMember::GetKeyframes, 0),
        ("setKeyframes", EffectMember::SetKeyframes, 1),
    ] {
        keyframes.method(name, Native::AnimEffect(member), length);
    }

    let timeline = interface(
        "AnimationTimeline",
        object_prototype,
        Native::IllegalConstructor,
        0,
    );
    timeline.accessor(
        "currentTime",
        Native::AnimEffect(EffectMember::TimelineTime),
        None,
    );
    let document = interface(
        "DocumentTimeline",
        &timeline.target,
        Native::IllegalConstructor,
        0,
    );
    AnimInterfaces {
        transition_prototype: transition,
        css_prototype: styled,
        prototype: animation.target,
        effect_prototype: keyframes.target,
        timeline: new_object(JsObject::with_prototype(
            Some(document.target),
            ObjectClass::Ordinary,
        )),
    }
}

// a keyframe member's name as css spells it
fn css_name(name: &str) -> Option<String> {
    match name {
        "offset" | "easing" | "composite" | "computedOffset" => None,
        "cssFloat" => Some("float".to_string()),
        "cssOffset" => Some("offset".to_string()),
        custom if custom.starts_with("--") => Some(custom.to_string()),
        camel => {
            let mut css = String::with_capacity(camel.len() + 4);
            for character in camel.chars() {
                if character.is_ascii_uppercase() {
                    css.push('-');
                    css.push(character.to_ascii_lowercase());
                } else {
                    css.push(character);
                }
            }
            Some(css)
        }
    }
}

// offsets a keyframe list leaves out sit evenly between the ones it gives, from 0 to 1
fn spread(offsets: &mut [Option<f64>]) -> Vec<f64> {
    let count = offsets.len();
    if count == 0 {
        return Vec::new();
    }
    offsets[count - 1].get_or_insert(1.0);
    offsets[0].get_or_insert(0.0);
    let mut index = 0;
    while index < count {
        if offsets[index].is_some() {
            index += 1;
            continue;
        }
        let start = index - 1;
        let end = (index..count)
            .find(|at| offsets[*at].is_some())
            .unwrap_or(count - 1);
        let (from, to) = (offsets[start].unwrap_or(0.0), offsets[end].unwrap_or(1.0));
        for (at, slot) in offsets.iter_mut().enumerate().take(end).skip(index) {
            let share = (at - start) as f64 / (end - start) as f64;
            *slot = Some(from + (to - from) * share);
        }
        index = end;
    }
    offsets.iter().map(|offset| offset.unwrap_or(0.0)).collect()
}

fn place(frames: &mut [Frame]) {
    let mut offsets: Vec<_> = frames.iter().map(|frame| frame.offset).collect();
    for (frame, offset) in frames.iter_mut().zip(spread(&mut offsets)) {
        frame.computed = offset;
    }
}

fn tracks_of(frames: &[Frame]) -> Rc<Vec<Track>> {
    let mut tracks = Vec::new();
    for frame in frames {
        for (_, property, value) in &frame.values {
            track(&mut tracks, property).stops.push(Stop {
                offset: frame.computed,
                easing: Some(frame.easing.clone()),
                composite: frame.composite,
                value: value.clone(),
                whole: None,
            });
        }
    }
    Rc::new(tracks)
}

const INFINITE_END: &str = "Cannot play reversed Animation with infinite target effect end.";

impl ScriptRuntime {
    fn timeline_time(&self) -> f64 {
        self.clock as f64
    }

    pub(super) fn document_timeline(&self) -> Value {
        Value::Object(self.intrinsics.animations.timeline.clone())
    }

    // what style sampling needs of the animations in play, by element and in creation order
    pub(super) fn animation_snapshot(&self) -> BTreeMap<NodeId, Vec<Effect>> {
        let now = self.timeline_time();
        let mut live: Vec<(u64, NodeId, Effect)> = self
            .animations
            .states
            .values()
            .filter(|state| {
                state.replace != "removed" && state.styled.is_none_or(|styled| styled.released)
            })
            .filter_map(|state| {
                let current = state.current(now)?;
                let effect = self.animations.effect(state)?;
                let node = effect.target.filter(|_| effect.pseudo.is_none())?;
                // one that is over or held outside its run leaves the element alone
                if state.hold.is_some() && effect.timing.moment(current, state.rate).is_none() {
                    return None;
                }
                Some((state.order, node, effect.sampled(state.effect_clock())))
            })
            .collect();
        live.sort_by_key(|(order, _, _)| *order);
        let mut snapshot: BTreeMap<NodeId, Vec<Effect>> = BTreeMap::new();
        for (_, node, effect) in live {
            snapshot.entry(node).or_default().push(effect);
        }
        snapshot
    }

    fn read_easing(&mut self, value: Value, call: &str) -> Result<(Timing, String), ScriptError> {
        let text = self.coerce_string(value)?.trim().to_string();
        match crate::css::parse_timing(&text) {
            Some(easing) => Ok((easing, text)),
            None => Err(self.type_error(format!(
                "Failed to {call}: '{text}' is not a valid value for easing"
            ))),
        }
    }

    fn read_composite(
        &mut self,
        value: Value,
        call: &str,
    ) -> Result<Option<Composite>, ScriptError> {
        let text = self.coerce_string(value)?;
        if text == "auto" {
            return Ok(None);
        }
        match Composite::parse(&text) {
            Some(composite) => Ok(Some(composite)),
            None => Err(self.type_error(format!(
                "Failed to {call}: The provided value '{text}' is not a valid enum value of type CompositeOperation."
            ))),
        }
    }

    fn read_offset(&mut self, value: Value, call: &str) -> Result<Option<f64>, ScriptError> {
        if matches!(value, Value::Undefined | Value::Null) {
            return Ok(None);
        }
        let offset = self.coerce_number(value)?;
        if !(0.0..=1.0).contains(&offset) {
            return Err(self.type_error(format!(
                "Failed to {call}: Offsets must be null or in the range [0,1]."
            )));
        }
        Ok(Some(offset))
    }

    fn read_keyframes(&mut self, source: &Value, call: &str) -> Result<Vec<Frame>, ScriptError> {
        let mut frames = match source.resolve() {
            Value::Undefined | Value::Null => Vec::new(),
            Value::Array(items) => {
                let items = items.borrow().to_vec();
                let mut frames = Vec::with_capacity(items.len());
                for item in items {
                    frames.push(self.read_keyframe(&item, call)?);
                }
                place(&mut frames);
                frames
            }
            object @ Value::Object(_) => self.read_property_lists(&object, call)?,
            _ => {
                return Err(self.type_error(format!(
                    "Failed to {call}: parameter 1 is not of type 'object'."
                )));
            }
        };
        let given: Vec<f64> = frames.iter().filter_map(|frame| frame.offset).collect();
        if given.windows(2).any(|pair| pair[0] > pair[1]) {
            return Err(self.type_error(format!(
                "Failed to {call}: Offsets must be monotonically non-decreasing."
            )));
        }
        for frame in &mut frames {
            // what stands for no value sets none
            frame
                .values
                .retain(|(_, _, value)| !matches!(value.as_str(), "" | "undefined" | "null"));
        }
        Ok(frames)
    }

    fn read_keyframe(&mut self, item: &Value, call: &str) -> Result<Frame, ScriptError> {
        let mut frame = Frame::at(0.0);
        match item.resolve() {
            Value::Undefined | Value::Null => return Ok(frame),
            Value::Object(_) => {}
            _ => {
                return Err(self.type_error(format!(
                    "Failed to {call}: The provided value is not of type 'object'."
                )));
            }
        }
        let offset = self.get_property(item, "offset")?;
        frame.offset = self.read_offset(offset, call)?;
        match self.get_property(item, "easing")? {
            Value::Undefined => {}
            easing => (frame.easing, frame.easing_text) = self.read_easing(easing, call)?,
        }
        match self.get_property(item, "composite")? {
            Value::Undefined => {}
            composite => frame.composite = self.read_composite(composite, call)?,
        }
        for key in self.own_enumerable_keys(item)? {
            if let Some(name) = css_name(&key) {
                let value = self.get_property(item, &key)?;
                let value = self.coerce_string(value)?;
                frame.values.push((key.to_string(), name, value));
            }
        }
        Ok(frame)
    }

    // keyframes given as a list of values for each property, every list spread evenly on its own
    fn read_property_lists(
        &mut self,
        object: &Value,
        call: &str,
    ) -> Result<Vec<Frame>, ScriptError> {
        let list = |value: Value| match value.resolve() {
            Value::Undefined => Vec::new(),
            Value::Array(values) => values.borrow().to_vec(),
            single => vec![single],
        };
        let mut frames: Vec<Frame> = Vec::new();
        for key in self.own_enumerable_keys(object)? {
            let Some(name) = css_name(&key) else {
                continue;
            };
            let values = list(self.get_property(object, &key)?);
            for (offset, value) in spread(&mut vec![None; values.len()])
                .into_iter()
                .zip(values)
            {
                let value = self.coerce_string(value)?;
                let at = frames
                    .iter()
                    .position(|frame| (frame.computed - offset).abs() < 1e-9)
                    .unwrap_or_else(|| {
                        frames.push(Frame::at(offset));
                        frames.len() - 1
                    });
                frames[at]
                    .values
                    .push((key.to_string(), name.clone(), value));
            }
        }
        frames.sort_by(|left, right| left.computed.total_cmp(&right.computed));
        let offsets = list(self.get_property(object, "offset")?);
        if !offsets.is_empty() {
            for (frame, offset) in frames.iter_mut().zip(offsets) {
                frame.offset = self.read_offset(offset, call)?;
            }
            place(&mut frames);
        }
        let mut easings = Vec::new();
        for easing in list(self.get_property(object, "easing")?) {
            easings.push(self.read_easing(easing, call)?);
        }
        let mut composites = Vec::new();
        for composite in list(self.get_property(object, "composite")?) {
            composites.push(self.read_composite(composite, call)?);
        }
        for (index, frame) in frames.iter_mut().enumerate() {
            if !easings.is_empty() {
                (frame.easing, frame.easing_text) = easings[index % easings.len()].clone();
            }
            if !composites.is_empty() {
                frame.composite = composites[index % composites.len()];
            }
        }
        Ok(frames)
    }

    // reads the timing members an options object has onto an effect's timing
    fn read_timing(
        &mut self,
        options: &Value,
        effect: &mut EffectState,
        call: &str,
    ) -> Result<(), ScriptError> {
        let options = options.resolve();
        if matches!(options, Value::Undefined | Value::Null) {
            return Ok(());
        }
        let whole = matches!(options, Value::Number(_));
        let duration = if whole {
            options.clone()
        } else {
            self.get_property(&options, "duration")?
        };
        match duration {
            Value::Undefined => {}
            Value::String(text) if &*text == "auto" => {
                effect.auto_duration = true;
                effect.timing.duration = 0.0;
            }
            value => {
                let duration = self.coerce_number(value)?;
                if duration.is_nan() || duration < 0.0 {
                    return Err(self.type_error(format!(
                        "Failed to {call}: duration must be non-negative or auto"
                    )));
                }
                effect.auto_duration = false;
                effect.timing.duration = duration;
            }
        }
        if whole {
            return Ok(());
        }
        let finite = "The provided double value is non-finite.";
        let timing = &mut effect.timing;
        for (name, target, least, most, complaint) in [
            ("delay", &mut timing.delay, f64::MIN, f64::MAX, finite),
            (
                "endDelay",
                &mut timing.end_delay,
                f64::MIN,
                f64::MAX,
                finite,
            ),
            (
                "iterations",
                &mut timing.iterations,
                0.0,
                f64::INFINITY,
                "iterationCount must be non-negative",
            ),
            (
                "iterationStart",
                &mut timing.iteration_start,
                0.0,
                f64::MAX,
                "iterationStart must be non-negative",
            ),
        ] {
            let value = self.get_property(&options, name)?;
            if matches!(value, Value::Undefined) {
                continue;
            }
            let value = self.coerce_number(value)?;
            if !(least..=most).contains(&value) {
                return Err(self.type_error(format!("Failed to {call}: {complaint}")));
            }
            *target = value;
        }
        for (name, kind) in [("direction", "PlaybackDirection"), ("fill", "FillMode")] {
            let value = self.get_property(&options, name)?;
            if matches!(value, Value::Undefined) {
                continue;
            }
            let text = self.coerce_string(value)?;
            let known = if name == "direction" {
                Direction::parse(&text).map(|direction| effect.timing.direction = direction)
            } else {
                crate::css::parse_fill(if text == "auto" { "none" } else { &text }).map(
                    |(backwards, forwards)| {
                        effect.timing.fill_backwards = backwards;
                        effect.timing.fill_forwards = forwards;
                        effect.auto_fill = text == "auto";
                    },
                )
            };
            if known.is_none() {
                return Err(self.type_error(format!(
                    "Failed to {call}: Failed to read the '{name}' property from 'EffectTiming': The provided value '{text}' is not a valid enum value of type {kind}."
                )));
            }
        }
        match self.get_property(&options, "easing")? {
            Value::Undefined => {}
            easing => (effect.easing, effect.easing_text) = self.read_easing(easing, call)?,
        }
        Ok(())
    }

    // a KeyframeEffect from the keyframes and options its constructor and Element.animate take
    fn new_effect(
        &mut self,
        target: Option<NodeId>,
        arguments: &[Value],
        call: &str,
    ) -> Result<(u32, ObjectHandle), ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let frames = self.read_keyframes(&argument(0), call)?;
        let options = argument(1).resolve();
        let mut effect = EffectState {
            target,
            pseudo: None,
            tracks: tracks_of(&frames),
            frames,
            timing: EffectTiming::default(),
            auto_duration: true,
            auto_fill: true,
            easing: Timing::Linear,
            easing_text: "linear".to_string(),
            composite: Composite::Replace,
            animation: None,
        };
        self.read_timing(&options, &mut effect, call)?;
        if matches!(options, Value::Object(_)) {
            match self.get_property(&options, "pseudoElement")? {
                Value::Undefined | Value::Null => {}
                pseudo => effect.pseudo = Some(self.coerce_string(pseudo)?),
            }
            match self.get_property(&options, "composite")? {
                Value::Undefined => {}
                composite => {
                    effect.composite = self.read_composite(composite, call)?.unwrap_or_default();
                }
            }
        }
        Ok(self.register_effect(effect))
    }

    fn register_effect(&mut self, effect: EffectState) -> (u32, ObjectHandle) {
        let prototype = self.intrinsics.animations.effect_prototype.clone();
        let object = self.new_event_target(prototype);
        let id = self.next_event_target;
        self.animations.effects.insert(id, effect);
        (id, object)
    }

    fn new_animation(&mut self, effect: Option<(u32, ObjectHandle)>) -> (u32, ObjectHandle) {
        self.new_animation_of(self.intrinsics.animations.prototype.clone(), effect)
    }

    fn new_animation_of(
        &mut self,
        prototype: ObjectHandle,
        effect: Option<(u32, ObjectHandle)>,
    ) -> (u32, ObjectHandle) {
        let object = self.new_event_target(prototype);
        let id = self.next_event_target;
        let ready = Self::pending_promise();
        self.settle_promise(
            &ready,
            PromiseOutcome::Fulfilled(Value::Object(object.clone())),
        );
        self.animations.next_order += 1;
        let order = self.animations.next_order;
        self.animations.states.insert(
            id,
            AnimState {
                effect: None,
                start: None,
                hold: None,
                rate: 1.0,
                next_rate: None,
                pending: None,
                previous: None,
                generation: 0,
                finished: Self::pending_promise(),
                ready,
                id: String::new(),
                order,
                replace: "active",
                name: None,
                styled: None,
            },
        );
        self.attach_effect(id, effect);
        (id, object)
    }

    // an effect belongs to one animation at a time
    fn attach_effect(&mut self, animation: u32, effect: Option<(u32, ObjectHandle)>) {
        let Animations {
            states, effects, ..
        } = &mut *self.animations;
        let earlier = states
            .get_mut(&animation)
            .and_then(|state| state.effect.take());
        if let Some(effect) = earlier.and_then(|(id, _)| effects.get_mut(&id)) {
            effect.animation = None;
        }
        let owner = effect
            .as_ref()
            .and_then(|(id, _)| effects.get_mut(id))
            .and_then(|effect| effect.animation.replace(animation));
        if let Some(state) = owner.and_then(|owner| states.get_mut(&owner)) {
            state.effect = None;
        }
        if let Some(state) = states.get_mut(&animation) {
            state.effect = effect;
        }
    }

    fn effect_of(&self, value: &Value) -> Option<(u32, ObjectHandle)> {
        let Value::Object(object) = value.resolve() else {
            return None;
        };
        let ObjectClass::EventTarget(id) = object.borrow().class else {
            return None;
        };
        self.animations
            .effects
            .contains_key(&id)
            .then_some((id, object))
    }

    pub(super) fn construct_effect(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let call = "construct 'KeyframeEffect'";
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        if let Some((source, _)) = self.effect_of(&first) {
            let copy = EffectState {
                animation: None,
                ..self.animations.effects[&source].clone()
            };
            return Ok(Value::Object(self.register_effect(copy).1));
        }
        let target = match first.resolve() {
            Value::Element(element) => Some(element.id),
            Value::Null => None,
            _ => {
                return Err(self.type_error(format!(
                    "Failed to {call}: parameter 1 is not of type 'Element'."
                )));
            }
        };
        let (_, object) = self.new_effect(target, &arguments[1..], call)?;
        Ok(Value::Object(object))
    }

    pub(super) fn construct_animation(
        &mut self,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let first = arguments.first().cloned().unwrap_or(Value::Null);
        let effect = self.effect_of(&first);
        if effect.is_none() && !matches!(first, Value::Undefined | Value::Null) {
            return Err(self.type_error(
                "Failed to construct 'Animation': parameter 1 is not of type 'AnimationEffect'.",
            ));
        }
        Ok(Value::Object(self.new_animation(effect).1))
    }

    pub(super) fn animate_element(
        &mut self,
        node: NodeId,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let effect = self.new_effect(Some(node), arguments, "execute 'animate' on 'Element'")?;
        let id = match arguments.get(1).map(Value::resolve) {
            Some(options @ Value::Object(_)) => match self.get_property(&options, "id")? {
                Value::Undefined => String::new(),
                id => self.coerce_string(id)?,
            },
            _ => String::new(),
        };
        let (handle, object) = self.new_animation(Some(effect));
        self.animation_mut(handle).id = id;
        self.play_animation(handle, true)?;
        Ok(Value::Object(object))
    }

    fn motion(&self) -> Option<std::cell::RefMut<'_, LayoutInputs>> {
        let inputs = self.layout_inputs.as_ref();
        Some(inputs.filter(|_| !self.in_frame_view)?.borrow_mut())
    }

    // brings the objects script holds for transitions and css animations up to what styles
    // have made of those since
    pub(crate) fn follow_motion(&mut self) {
        let _heap = heap::enter(self.heap_id);
        let mut followed: Vec<(u64, u32, Styled)> = (self.animations.states.iter())
            .filter_map(|(handle, state)| state.styled.map(|styled| (state.order, *handle, styled)))
            .collect();
        if followed.is_empty() {
            return;
        }
        followed.sort_unstable_by_key(|(order, ..)| *order);
        let moving: HashMap<u64, Moving> = self.motion().map_or_else(HashMap::default, |inputs| {
            inputs.motion.moving().map(|one| (one.id, one)).collect()
        });
        for (_, handle, styled) in followed {
            match moving.get(&styled.id) {
                Some(moving) => self.follow(handle, styled, moving),
                None => self.leave_motion(handle, styled),
            }
        }
    }

    // follows the one a caller is about to look at
    fn follow_styled(&mut self, handle: u32) {
        let state = self.animations.states.get(&handle);
        if state.is_some_and(|state| state.styled.is_some()) {
            self.refresh_stylesheet();
            self.settle_motion_for_read();
            self.follow_motion();
        }
    }

    fn follow(&mut self, handle: u32, styled: Styled, moving: &Moving) {
        if moving.idle {
            return;
        }
        // its style paused or resumed it
        if moving.clock != styled.clock {
            let state = self.animation_mut(handle);
            state.styled = Some(Styled {
                clock: moving.clock,
                ..styled
            });
            let now = self.timeline_time();
            if moving.clock.held.is_some() {
                self.animation_mut(handle).hold = moving.clock.held;
                self.expect(handle, Pending::Pause);
            } else {
                self.take_clock(handle, moving.clock.local(now));
                self.expect(handle, Pending::Play);
            }
            self.update_finished(handle, false, false);
        }
        let Animations {
            states, effects, ..
        } = &mut *self.animations;
        let effect = states[&handle].effect.as_ref();
        if !moving.retimed
            && let Some(effect) = effect.and_then(|(id, _)| effects.get_mut(id))
            && effect.timing != moving.timing
        {
            effect.timing = moving.timing;
            self.update_finished(handle, false, false);
            self.steer_motion(handle, false);
        }
    }

    fn take_clock(&mut self, handle: u32, held: f64) {
        let state = self.animation_mut(handle);
        state.hold = Some(held);
        state.start = None;
    }

    // its style no longer has it: a transition that ran to its end keeps its time
    fn leave_motion(&mut self, handle: u32, styled: Styled) {
        let now = self.timeline_time();
        let state = self.play_state_of(handle, now);
        self.animation_mut(handle).styled = None;
        if state != "idle" && !(styled.transition && state == "finished") {
            self.cancel_animation(handle);
            self.schedule_animation_event(handle, "cancel", None);
        }
    }

    fn play_state_of(&self, handle: u32, now: f64) -> &'static str {
        self.animations
            .play_state(&self.animations.states[&handle], now)
    }

    // has styles draw a transition or css animation by the clock script left it
    fn steer_motion(&mut self, handle: u32, pinned: bool) {
        let state = &self.animations.states[&handle];
        let Some(styled) = state.styled else {
            return;
        };
        let clock = state.effect_clock();
        let current = state.current(self.timeline_time());
        if let Some(mut inputs) = self.motion() {
            match current {
                Some(_) => inputs.motion.steer(styled.id, clock, pinned),
                None => inputs.motion.stop(styled.id, self.clock),
            }
            inputs.show_motion();
        }
        self.animation_mut(handle).styled = Some(Styled { clock, ..styled });
    }

    // script draws a css animation whose effect it changed, with the timing it gave
    fn release_motion(&mut self, handle: u32, retimed: bool) {
        let state = &self.animations.states[&handle];
        let Some(styled) = state.styled else {
            return;
        };
        let effect = self.animations.effect(state);
        if let Some(mut inputs) = self.motion() {
            match effect.filter(|_| retimed) {
                Some(effect) => inputs
                    .motion
                    .retime(styled.id, effect.timing, &effect.easing),
                None => inputs.motion.release(styled.id),
            }
            inputs.show_motion();
        }
        // a transition's new timing is its own
        let released = styled.released || !(styled.transition && retimed);
        self.animation_mut(handle).styled = Some(Styled { released, ..styled });
    }

    // an object for a transition or css animation script has not seen yet
    fn stand_for(&mut self, moving: Moving) -> u32 {
        let transition = moving.between.is_some();
        let (frames, easing) = match moving.between {
            Some((from, to)) => {
                let mut end = |value: String, time: f64| {
                    let mut values = self.values_drawn(moving.node, |extras| {
                        let drawn = extras.transitions.make_mut();
                        for (_, one) in drawn.iter_mut().filter(|((node, property), _)| {
                            *node == moving.node && property.name() == moving.name
                        }) {
                            one.easing = Timing::Linear;
                            one.clock = EffectClock::held(time);
                        }
                    });
                    values.remove(&moving.name).unwrap_or(value)
                };
                let start = moving.timing.delay;
                let from = end(from, start);
                let to = end(to, start + moving.timing.duration);
                let name = if moving.name.starts_with("--") {
                    moving.name.clone()
                } else {
                    super::geometry::camel_case(&moving.name)
                };
                let frame = |(offset, value)| Frame {
                    offset: Some(offset),
                    values: vec![(name.clone(), moving.name.clone(), value)],
                    ..Frame::at(offset)
                };
                (vec![frame((0.0, from)), frame((1.0, to))], moving.easing)
            }
            None => (
                self.styled_frames(moving.node, &moving.name, &moving.easing),
                Timing::Linear,
            ),
        };
        let effect = self.register_effect(EffectState {
            target: Some(moving.node),
            pseudo: None,
            tracks: tracks_of(&frames),
            frames,
            timing: moving.timing,
            auto_duration: false,
            auto_fill: false,
            easing_text: crate::css::timing_name(&easing),
            easing,
            composite: moving.composite,
            animation: None,
        });
        let interfaces = &self.intrinsics.animations;
        let prototype = if transition {
            interfaces.transition_prototype.clone()
        } else {
            interfaces.css_prototype.clone()
        };
        // held here until it is known to be in play
        let (handle, _object) = self.new_animation_of(prototype, Some(effect));
        let now = self.timeline_time();
        let clock = moving.clock;
        let state = self.animation_mut(handle);
        state.name = Some(moving.name);
        state.styled = Some(Styled {
            id: moving.id,
            transition,
            clock,
            released: false,
        });
        state.rate = clock.rate;
        state.hold = clock.held;
        state.start = clock.held.is_none().then_some(clock.start);
        // one that began just now has yet to be shown
        if state.start == Some(now) {
            self.take_clock(handle, 0.0);
            self.expect(handle, Pending::Play);
        }
        self.update_finished(handle, false, false);
        handle
    }

    // the keyframes of a css animation, with the element's own values where a property has
    // none at an end
    fn styled_frames(&mut self, node: NodeId, name: &str, easing: &Timing) -> Vec<Frame> {
        let tracks = self
            .motion()
            .and_then(|inputs| inputs.stylesheet.keyframes_tracks(name))
            .unwrap_or_default();
        let missing = |offset: f64| {
            let lacks = move |track: &&Track| track.stops.iter().all(|stop| stop.offset != offset);
            tracks.iter().filter(lacks).map(|track| &track.property)
        };
        let own = if missing(0.0).chain(missing(1.0)).next().is_some() {
            self.values_drawn(node, |_| {})
        } else {
            BTreeMap::new()
        };
        let mut frames: Vec<Frame> = Vec::new();
        let mut place = |offset: f64, easing: &Timing, composite, property: &str, value: &str| {
            let at = frames.partition_point(|frame| frame.computed < offset);
            if frames.get(at).is_none_or(|frame| frame.computed != offset) {
                let frame = Frame {
                    offset: Some(offset),
                    easing: easing.clone(),
                    easing_text: crate::css::timing_name(easing),
                    composite,
                    ..Frame::at(offset)
                };
                frames.insert(at, frame);
            }
            let script = if property.starts_with("--") {
                property.to_string()
            } else {
                super::geometry::camel_case(property)
            };
            let value = (script, property.to_string(), value.to_string());
            frames[at].values.push(value);
        };
        for track in tracks.iter() {
            let longhands = crate::properties::find(&track.property)
                .filter(|property| property.is_shorthand())
                .map(|property| property.longhands());
            // a shorthand is told by what it sets
            let split = longhands.is_some_and(|mut longhands| {
                longhands.any(|longhand| tracks.iter().any(|track| track.property == longhand))
            });
            for stop in track.stops.iter().filter(|_| !split) {
                let known: Vec<_> = crate::css::custom_names_in(&stop.value)
                    .filter_map(|name| Some((name, self.computed_custom_property(node, name)?)))
                    .collect();
                let value = stop.given(&track.property, &|_, value| {
                    crate::css::with_variables(value, &known)
                });
                let easing = stop.easing.as_ref().unwrap_or(easing);
                let value = value.unwrap_or_default();
                place(stop.offset, easing, stop.composite, &track.property, &value);
            }
        }
        for offset in [0.0, 1.0] {
            for property in missing(offset) {
                if let Some(value) = own.get(property) {
                    let composite = Some(Composite::Replace);
                    place(offset, easing, composite, property, value);
                }
            }
        }
        frames
    }

    // an element's computed values without its css animations, and with its transitions as
    // told
    fn values_drawn(
        &mut self,
        node: NodeId,
        redraw: impl FnOnce(&mut crate::css::StyleState),
    ) -> BTreeMap<String, String> {
        if let Some(mut inputs) = self.motion() {
            let extras = &mut inputs.extras;
            extras.animation_clocks.make_mut().insert(node, Vec::new());
            redraw(extras);
        }
        let values = self.computed_values(node, None, true);
        if let Some(mut inputs) = self.motion() {
            inputs.show_motion();
        }
        values
    }

    // the animations on an element, on it and everything under it, or on the whole page:
    // transitions, then css animations, both in tree order, then the rest, oldest first
    pub(super) fn animations_of(
        &mut self,
        node: Option<NodeId>,
        options: Option<&Value>,
    ) -> Result<Value, ScriptError> {
        let subtree = match options.map(Value::resolve) {
            Some(options @ Value::Object(_)) => self.get_property(&options, "subtree")?.truthy(),
            _ => false,
        };
        self.refresh_stylesheet();
        self.settle_motion_for_read();
        self.follow_motion();
        let moving: Vec<Moving> = self
            .motion()
            .map_or_else(Vec::new, |inputs| inputs.motion.moving().collect());
        let places: HashMap<NodeId, usize> = if moving.is_empty() {
            HashMap::default()
        } else {
            let document = self.document.borrow();
            let elements = document.connected_elements().enumerate();
            elements.map(|(place, (id, _))| (id, place)).collect()
        };
        let within = |document: &Document, target: NodeId| match node {
            None => document.is_connected(target),
            Some(node) if subtree => {
                std::iter::successors(Some(target), |at| document.parent(*at)).any(|at| at == node)
            }
            Some(node) => target == node,
        };
        let known: HashMap<u64, u32> = (self.animations.states.iter())
            .filter_map(|(handle, state)| Some((state.styled?.id, *handle)))
            .collect();
        let mut ranks: HashMap<u32, _> = HashMap::default();
        for (index, moving) in moving.into_iter().enumerate() {
            if moving.idle || !within(&self.document.borrow(), moving.node) {
                continue;
            }
            let place = places.get(&moving.node).copied().unwrap_or(usize::MAX);
            let rank = match &moving.between {
                Some(_) => (0, place, moving.name.clone(), index),
                None => (1, place, String::new(), index),
            };
            let handle = match known.get(&moving.id) {
                Some(handle) => *handle,
                None => self.stand_for(moving),
            };
            ranks.insert(handle, rank);
        }
        let now = self.timeline_time();
        let mut found: Vec<_> = {
            let document = self.document.borrow();
            let listed = |effect: &EffectState| {
                effect
                    .target
                    .is_some_and(|target| within(&document, target))
                    && (node.is_none() || subtree || effect.pseudo.is_none())
            };
            self.animations
                .states
                .iter()
                .filter(|(_, state)| {
                    state.replace != "removed"
                        && self.animations.effect(state).is_some_and(listed)
                        && self.animations.is_relevant(state, now)
                })
                .map(|(id, state)| {
                    let rank = ranks.remove(id).unwrap_or((2, 0, String::new(), 0));
                    (rank, state.order, *id)
                })
                .collect()
        };
        found.sort_unstable();
        let objects = found
            .into_iter()
            .filter_map(|(.., id)| self.animation_object(id))
            .map(Value::Object)
            .collect();
        Ok(Self::new_array(objects))
    }

    fn animation_object(&self, handle: u32) -> Option<ObjectHandle> {
        self.event_targets
            .get(&handle)
            .and_then(super::object::ObjectWeak::upgrade)
    }

    // the state of an animation a caller has already found
    fn animation_mut(&mut self, handle: u32) -> &mut AnimState {
        self.animations
            .states
            .get_mut(&handle)
            .expect("an animation that was found")
    }

    fn settle_ready(&mut self, handle: u32) {
        let object = self
            .animation_object(handle)
            .map_or(Value::Undefined, Value::Object);
        let ready = self.animation_mut(handle).ready.clone();
        self.settle_promise(&ready, PromiseOutcome::Fulfilled(object));
    }

    // a play or pause called for while another is pending keeps the promise of the first
    fn expect(&mut self, handle: u32, pending: Pending) {
        let state = self.animation_mut(handle);
        if state.pending.replace(pending).is_none() {
            state.ready = Self::pending_promise();
        }
    }

    fn play_animation(&mut self, handle: u32, rewind: bool) -> Result<(), ScriptError> {
        let now = self.timeline_time();
        let state = &self.animations.states[&handle];
        let end = self.animations.end(state);
        let current = state.current(now);
        let rate = state.next_rate.unwrap_or(state.rate);
        let outside = if rate >= 0.0 {
            current.is_none_or(|time| time < 0.0 || time >= end)
        } else {
            current.is_none_or(|time| time <= 0.0 || time > end)
        };
        let seek = if rewind && outside && rate < 0.0 {
            if end.is_infinite() {
                return Err(self.throw_value(dom_exception("InvalidStateError", INFINITE_END)));
            }
            Some(end)
        } else if (rewind && outside) || current.is_none() {
            Some(0.0)
        } else {
            None
        };
        let state = self.animation_mut(handle);
        state.hold = seek.or(state.hold);
        if state.hold.is_some() {
            state.start = None;
        } else if state.next_rate.is_none() && state.pending != Some(Pending::Pause) {
            return Ok(());
        }
        self.expect(handle, Pending::Play);
        self.update_finished(handle, false, false);
        Ok(())
    }

    fn pause_animation(&mut self, handle: u32) -> Result<(), ScriptError> {
        let now = self.timeline_time();
        let state = &self.animations.states[&handle];
        if self.animations.play_state(state, now) == "paused" {
            return Ok(());
        }
        if state.current(now).is_none() {
            let seek = if state.rate >= 0.0 {
                0.0
            } else {
                self.animations.end(state)
            };
            if seek.is_infinite() {
                return Err(self.throw_value(dom_exception("InvalidStateError", INFINITE_END)));
            }
            self.animation_mut(handle).hold = Some(seek);
        }
        self.expect(handle, Pending::Pause);
        self.update_finished(handle, false, false);
        Ok(())
    }

    // carries out a pending play or pause at the time the page has reached
    fn carry_out(&mut self, handle: u32) {
        let now = self.timeline_time();
        let state = self.animation_mut(handle);
        let current = state.current(now);
        match state.pending.take() {
            None => return,
            Some(Pending::Pause) => {
                state.take_next_rate();
                state.hold = current;
                state.start = None;
            }
            Some(Pending::Play) => {
                state.take_next_rate();
                if state.rate == 0.0 {
                    state.hold = current;
                    state.start = Some(now);
                } else if let Some(current) = current {
                    state.start = Some(now - current / state.rate);
                    state.hold = None;
                }
            }
        }
        self.settle_ready(handle);
    }

    fn forget_pending(&mut self, handle: u32) {
        if self.animation_mut(handle).pending.take().is_some() {
            self.settle_ready(handle);
        }
    }

    // after any of its times has moved: holds a finished animation at its limit, settles its
    // promise, and sets a task for when it next has something to do
    fn update_finished(&mut self, handle: u32, seeked: bool, at_once: bool) {
        let now = self.timeline_time();
        let end = self.animations.end(&self.animations.states[&handle]);
        let state = self.animation_mut(handle);
        let reached = if seeked {
            state.current(now)
        } else {
            state.running(now)
        };
        if let Some(time) = reached
            && state.start.is_some()
            && state.pending.is_none()
        {
            let limit = if state.rate > 0.0 && time >= end {
                Some(state.previous.map_or(end, |previous| previous.max(end)))
            } else if state.rate < 0.0 && time <= 0.0 {
                Some(state.previous.map_or(0.0, |previous| previous.min(0.0)))
            } else {
                None
            };
            if let Some(limit) = limit {
                state.hold = Some(if seeked { time } else { limit });
            } else if state.rate != 0.0 {
                if seeked && let Some(hold) = state.hold {
                    state.start = Some(now - hold / state.rate);
                }
                state.hold = None;
            }
        }
        state.previous = state.current(now);
        let settled = !matches!(state.finished.borrow().outcome, PromiseOutcome::Pending);
        let state = &self.animations.states[&handle];
        let finished = self.animations.play_state(state, now) == "finished";
        // one in play stays alive for its listeners and for what it draws
        if self.animations.is_relevant(state, now)
            && let Some(object) = self.animation_object(handle)
        {
            self.held_targets.insert(handle, object);
        }
        if finished && !settled {
            if at_once {
                self.finish_animation(handle);
            } else {
                self.queue_internal_microtask(Value::builtin(Builtin::native(Native::AnimFinish(
                    handle,
                ))));
            }
        } else if !finished && settled {
            self.animation_mut(handle).finished = Self::pending_promise();
        }
        self.schedule_update(handle, end);
    }

    fn schedule_update(&mut self, handle: u32, end: f64) {
        let clock = self.clock;
        let state = self.animation_mut(handle);
        state.generation += 1;
        let due = match (state.pending, state.start, state.hold) {
            (Some(_), _, _) => clock,
            (None, Some(start), None) if state.rate != 0.0 => {
                let limit = if state.rate > 0.0 { end } else { 0.0 };
                if limit.is_infinite() {
                    return;
                }
                ((start + limit / state.rate).ceil().max(0.0) as u64).max(clock)
            }
            _ => return,
        };
        let generation = state.generation;
        self.schedule_native(due, Native::AnimUpdate(handle, generation));
    }

    fn schedule_native(&mut self, due: u64, native: Native) {
        let id = self.next_task_id;
        self.next_task_id = self.next_task_id.saturating_add(1);
        self.tasks.push(ScheduledTask {
            id,
            asked: 0,
            chain: 0,
            due,
            callback: Value::builtin(Builtin::native(native)),
            arguments: Vec::new(),
            kind: TaskKind::Timeout,
            handle: None,
        });
    }

    fn schedule_animation_event(&mut self, handle: u32, kind: &'static str, time: Option<f64>) {
        self.schedule_native(
            self.clock,
            Native::AnimEvent(handle, kind, time.map(f64::to_bits)),
        );
    }

    pub(super) fn update_animation(&mut self, handle: u32, generation: u64) {
        if self
            .animations
            .states
            .get(&handle)
            .is_some_and(|state| state.generation == generation)
        {
            self.carry_out(handle);
            self.update_finished(handle, false, false);
            self.steer_motion(handle, false);
        }
    }

    pub(super) fn finish_animation(&mut self, handle: u32) {
        let now = self.timeline_time();
        let Some(state) = self.animations.states.get(&handle) else {
            return;
        };
        let finished = state.finished.clone();
        if self.animations.play_state(state, now) != "finished"
            || !matches!(finished.borrow().outcome, PromiseOutcome::Pending)
        {
            return;
        }
        let current = state.current(now);
        let object = self
            .animation_object(handle)
            .map_or(Value::Undefined, Value::Object);
        self.settle_promise(&finished, PromiseOutcome::Fulfilled(object));
        self.schedule_animation_event(handle, "finish", current);
    }

    pub(super) fn fire_animation_event(
        &mut self,
        handle: u32,
        kind: &'static str,
        time: Option<u64>,
    ) -> Result<(), ScriptError> {
        let event = self.new_event(
            "AnimationPlaybackEvent",
            kind.to_string(),
            false,
            false,
            false,
            true,
        );
        let now = self.timeline_time();
        event.set_field(
            "currentTime",
            time.map_or(Value::Null, |bits| Value::Number(f64::from_bits(bits))),
        );
        event.set_field("timelineTime", Value::Number(now));
        let dispatched = self.dispatch(&event, events::ListenerTarget::Object(handle));
        if kind == "finish" {
            self.remove_replaced(handle);
        }
        let over = self.animations.states.get(&handle).is_none_or(|state| {
            state.replace == "removed" || !self.animations.is_relevant(state, now)
        });
        if over {
            self.held_targets.remove(&handle);
        }
        dispatched?;
        self.drain_microtasks()
    }

    // a finished animation goes once later finished ones set everything it still holds, so a
    // page that keeps animating one element does not gather them
    fn remove_replaced(&mut self, latest: u32) {
        let now = self.timeline_time();
        let animations = &self.animations;
        let target = |state: &AnimState| {
            let effect = animations.effect(state)?;
            Some((effect.target?, effect.pseudo.clone()))
        };
        let Some(element) = animations.states.get(&latest).and_then(target) else {
            return;
        };
        let mut finished: Vec<(u64, u32)> = animations
            .states
            .iter()
            .filter(|(_, state)| {
                state.replace == "active"
                    && animations.play_state(state, now) == "finished"
                    && animations.is_relevant(state, now)
                    && target(state).as_ref() == Some(&element)
            })
            .map(|(id, state)| (state.order, *id))
            .collect();
        finished.sort_unstable();
        let mut covered: Vec<&str> = Vec::new();
        let mut replaced = Vec::new();
        for (index, (_, id)) in finished.into_iter().rev().enumerate() {
            let Some(effect) = animations.effect(&animations.states[&id]) else {
                continue;
            };
            let sets = || effect.tracks.iter().map(|track| track.property.as_str());
            if index > 0 && sets().all(|property| covered.contains(&property)) {
                replaced.push(id);
            }
            covered.extend(sets());
        }
        for id in replaced {
            let state = self.animation_mut(id);
            state.replace = "removed";
            let current = state.current(now);
            self.schedule_animation_event(id, "remove", current);
        }
    }

    // moves the clock to a local time without looking at whether that finishes it
    fn seek_animation(&mut self, handle: u32, time: f64) {
        let now = self.timeline_time();
        let state = self.animation_mut(handle);
        if state.hold.is_some() || state.start.is_none() || state.rate == 0.0 {
            state.hold = Some(time);
        } else {
            state.start = Some(now - time / state.rate);
        }
        state.previous = None;
    }

    pub(super) fn call_animation(
        &mut self,
        member: AnimMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let handle = match &this {
            Value::Object(object) => match object.borrow().class {
                ObjectClass::EventTarget(id) if self.animations.states.contains_key(&id) => {
                    Some(id)
                }
                _ => None,
            },
            _ => None,
        };
        let Some(handle) = handle else {
            return Err(self.type_error("Illegal invocation"));
        };
        self.follow_styled(handle);
        let first = arguments.into_iter().next().unwrap_or(Value::Undefined);
        let now = self.timeline_time();
        let time = |time: Option<f64>| time.map_or(Value::Null, Value::Number);
        let state = &self.animations.states[&handle];
        let end = self.animations.end(state);
        let current = state.current(now);
        let play_state = self.animations.play_state(state, now);
        match member {
            AnimMember::CurrentTime => return Ok(time(current)),
            AnimMember::StartTime => return Ok(time(state.start)),
            AnimMember::PlayState => return Ok(Value::String(play_state.into())),
            AnimMember::Pending => return Ok(Value::Bool(state.pending.is_some())),
            AnimMember::Id => return Ok(Value::String(state.id.clone().into())),
            AnimMember::PlaybackRate => return Ok(Value::Number(state.rate)),
            AnimMember::ReplaceState => return Ok(Value::String(state.replace.into())),
            AnimMember::OverallProgress => {
                return Ok(time(current.filter(|_| state.effect.is_some()).map(
                    |time| {
                        if end > 0.0 {
                            (time / end).clamp(0.0, 1.0)
                        } else {
                            f64::from(u8::from(time >= 0.0))
                        }
                    },
                )));
            }
            AnimMember::Finished => return Ok(Value::Promise(state.finished.clone())),
            AnimMember::Ready => return Ok(Value::Promise(state.ready.clone())),
            AnimMember::Timeline => return Ok(self.document_timeline()),
            AnimMember::Effect => {
                return Ok(state
                    .effect
                    .as_ref()
                    .map_or(Value::Null, |(_, effect)| Value::Object(effect.clone())));
            }
            AnimMember::TransitionProperty | AnimMember::AnimationName => {
                return match &state.name {
                    Some(name) => Ok(Value::String(name.clone().into())),
                    None => Err(self.type_error("Illegal invocation")),
                };
            }
            AnimMember::SetId => {
                self.animation_mut(handle).id = self.coerce_string(first)?;
            }
            AnimMember::SetEffect => {
                let effect = self.effect_of(&first);
                if effect.is_none() && !matches!(first, Value::Undefined | Value::Null) {
                    return Err(self.type_error(
                        "Failed to set the 'effect' property on 'Animation': Failed to convert value to 'AnimationEffect'.",
                    ));
                }
                self.attach_effect(handle, effect);
                self.release_motion(handle, false);
                self.update_finished(handle, false, false);
            }
            AnimMember::SetCurrentTime => {
                if matches!(first, Value::Undefined | Value::Null) {
                    if current.is_none() {
                        return Ok(Value::Undefined);
                    }
                    return Err(self.type_error(
                        "Failed to set the 'currentTime' property on 'Animation': currentTime may not be changed from resolved to unresolved",
                    ));
                }
                let time = self.coerce_number(first)?;
                if !time.is_finite() {
                    return Err(self.type_error(
                        "Failed to set the 'currentTime' property on 'Animation': The provided double value is non-finite.",
                    ));
                }
                self.seek_animation(handle, time);
                let state = self.animation_mut(handle);
                if state.pending == Some(Pending::Pause) {
                    state.hold = Some(time);
                    state.start = None;
                    state.take_next_rate();
                    self.forget_pending(handle);
                }
                self.update_finished(handle, true, false);
            }
            AnimMember::SetStartTime => {
                let start = match first {
                    Value::Undefined | Value::Null => None,
                    value => Some(self.coerce_number(value)?),
                };
                if start.is_some_and(|start| !start.is_finite()) {
                    return Err(self.type_error(
                        "Failed to set the 'startTime' property on 'Animation': The provided double value is non-finite.",
                    ));
                }
                let state = self.animation_mut(handle);
                state.take_next_rate();
                state.start = start;
                if start.is_none() {
                    state.hold = current;
                } else if state.rate != 0.0 {
                    state.hold = None;
                }
                self.forget_pending(handle);
                self.update_finished(handle, true, false);
            }
            AnimMember::SetPlaybackRate => {
                let rate = self.coerce_number(first)?;
                let state = self.animation_mut(handle);
                state.next_rate = None;
                state.rate = rate;
                if let Some(current) = current {
                    self.seek_animation(handle, current);
                    self.update_finished(handle, true, false);
                }
            }
            AnimMember::UpdatePlaybackRate => {
                let rate = self.coerce_number(first)?;
                let state = self.animation_mut(handle);
                state.next_rate = Some(rate);
                if state.pending.is_some() {
                    return Ok(Value::Undefined);
                }
                match play_state {
                    "idle" | "paused" => state.take_next_rate(),
                    "finished" => {
                        state.take_next_rate();
                        state.start = current.map(|current| {
                            if rate == 0.0 {
                                now
                            } else {
                                now - current / rate
                            }
                        });
                        self.update_finished(handle, false, false);
                    }
                    _ => self.play_animation(handle, false)?,
                }
            }
            AnimMember::Play => self.play_animation(handle, true)?,
            AnimMember::Pause => self.pause_animation(handle)?,
            AnimMember::Reverse => {
                let earlier = state.next_rate;
                let reversed = -earlier.unwrap_or(state.rate);
                if reversed < 0.0 && end.is_infinite() {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        &format!("Failed to execute 'reverse' on 'Animation': {INFINITE_END}"),
                    )));
                }
                self.animation_mut(handle).next_rate = Some(reversed);
                self.play_animation(handle, true)?;
            }
            AnimMember::Finish => {
                let rate = state.next_rate.unwrap_or(state.rate);
                let complaint = if rate == 0.0 {
                    Some("a playbackRate of 0")
                } else if rate > 0.0 && end.is_infinite() {
                    Some("an infinite target effect end")
                } else {
                    None
                };
                if let Some(complaint) = complaint {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        &format!(
                            "Failed to execute 'finish' on 'Animation': Cannot finish Animation with {complaint}."
                        ),
                    )));
                }
                let limit = if rate > 0.0 { end } else { 0.0 };
                self.animation_mut(handle).take_next_rate();
                self.seek_animation(handle, limit);
                let state = self.animation_mut(handle);
                state.start.get_or_insert(now - limit / rate);
                self.forget_pending(handle);
                self.update_finished(handle, true, true);
            }
            AnimMember::Cancel => {
                if play_state != "idle" {
                    self.cancel_animation(handle);
                    self.schedule_animation_event(handle, "cancel", None);
                }
            }
            AnimMember::Persist => self.animation_mut(handle).replace = "persisted",
            // the values it sets now become the element's own inline style
            AnimMember::CommitStyles => {
                let sampled = self.animations.effect(state).and_then(|effect| {
                    let mut sampled = effect.sampled(EffectClock {
                        rate: state.rate,
                        ..EffectClock::held(current?)
                    });
                    sampled.timing.fill_backwards = true;
                    sampled.timing.fill_forwards = true;
                    Some((effect.target?, sampled))
                });
                if let Some((node, effect)) = sampled {
                    let underlying = Underlying {
                        value: &|_| None,
                        syntax: &|_| None,
                        substitute: &|_, value| Some(value.to_string()),
                    };
                    for custom in [true, false] {
                        for (property, value) in effect.values(self.clock, custom, &underlying) {
                            self.set_inline_style(node, property, &value, false);
                        }
                    }
                }
            }
        }
        let pinned = matches!(
            member,
            AnimMember::Play
                | AnimMember::Pause
                | AnimMember::Reverse
                | AnimMember::Finish
                | AnimMember::SetStartTime
        );
        self.steer_motion(handle, pinned);
        Ok(Value::Undefined)
    }

    fn cancel_animation(&mut self, handle: u32) {
        let state = self.animation_mut(handle);
        let mut promises = vec![std::mem::replace(
            &mut state.finished,
            Self::pending_promise(),
        )];
        let was_pending = state.pending.take().is_some();
        if was_pending {
            promises.push(std::mem::replace(&mut state.ready, Self::pending_promise()));
        }
        state.take_next_rate();
        state.start = None;
        state.hold = None;
        state.previous = None;
        state.generation += 1;
        if was_pending {
            self.settle_ready(handle);
        }
        for promise in promises {
            if matches!(promise.borrow().outcome, PromiseOutcome::Pending) {
                // nobody need listen for the rejection a cancel brings
                promise.borrow_mut().handled = true;
                let reason = dom_exception("AbortError", "The user aborted a request.");
                self.settle_promise(&promise, PromiseOutcome::Rejected(reason));
            }
        }
    }

    pub(super) fn call_effect(
        &mut self,
        member: EffectMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        if member == EffectMember::TimelineTime {
            return Ok(Value::Number(self.timeline_time()));
        }
        let Some((handle, _)) = self.effect_of(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let first = arguments.into_iter().next().unwrap_or(Value::Undefined);
        if let Some(animation) = self.animations.effects[&handle].animation {
            self.follow_styled(animation);
        }
        let effect = &self.animations.effects[&handle];
        let text = |text: &str| Value::String(text.into());
        Ok(match member {
            EffectMember::TimelineTime => Value::Undefined,
            EffectMember::Target => effect
                .target
                .filter(|target| self.document.borrow().contains(*target))
                .map_or(Value::Null, |target| self.node_value(target)),
            EffectMember::PseudoElement => effect.pseudo.as_deref().map_or(Value::Null, text),
            EffectMember::Composite => text(effect.composite.name()),
            EffectMember::GetKeyframes => {
                let frames = effect
                    .frames
                    .iter()
                    .map(|frame| {
                        let composite = frame.composite.map_or("auto", Composite::name);
                        let mut entries = vec![
                            (
                                "offset".to_string(),
                                frame.offset.map_or(Value::Null, Value::Number),
                            ),
                            ("easing".to_string(), text(&frame.easing_text)),
                            ("composite".to_string(), text(composite)),
                        ];
                        entries.extend(frame.values.iter().map(|(name, property, value)| {
                            let value = crate::css::specified_text(property, value);
                            (name.clone(), text(&value))
                        }));
                        entries.push(("computedOffset".to_string(), Value::Number(frame.computed)));
                        plain_object(entries)
                    })
                    .collect();
                Self::new_array(frames)
            }
            EffectMember::SetKeyframes => {
                let call = "execute 'setKeyframes' on 'KeyframeEffect'";
                let frames = self.read_keyframes(&first, call)?;
                if let Some(effect) = self.animations.effects.get_mut(&handle) {
                    effect.tracks = tracks_of(&frames);
                    effect.frames = frames;
                    if let Some(animation) = effect.animation {
                        self.release_motion(animation, false);
                    }
                }
                Value::Undefined
            }
            EffectMember::GetTiming => plain_object(Self::timing_entries(effect, false)),
            EffectMember::GetComputedTiming => {
                let state = effect
                    .animation
                    .and_then(|animation| self.animations.states.get(&animation));
                let local = state.and_then(|state| state.current(self.timeline_time()));
                let rate = state.map_or(1.0, |state| state.rate);
                let moment = local.and_then(|local| effect.timing.moment(local, rate));
                let number = |value: Option<f64>| value.map_or(Value::Null, Value::Number);
                let mut entries = Self::timing_entries(effect, true);
                entries.extend(
                    [
                        (
                            "activeDuration",
                            Value::Number(effect.timing.active_duration()),
                        ),
                        (
                            "currentIteration",
                            number(moment.map(|moment| moment.iteration)),
                        ),
                        ("endTime", Value::Number(effect.timing.end_time())),
                        ("localTime", number(local)),
                        (
                            "progress",
                            number(moment.map(|moment| effect.easing.ease(moment.progress))),
                        ),
                    ]
                    .map(|(name, value)| (name.to_string(), value)),
                );
                plain_object(entries)
            }
            EffectMember::UpdateTiming => {
                // a refused update leaves the timing as it was
                let mut updated = effect.clone();
                self.read_timing(
                    &first,
                    &mut updated,
                    "execute 'updateTiming' on 'AnimationEffect'",
                )?;
                let animation = updated.animation;
                self.animations.effects.insert(handle, updated);
                if let Some(animation) = animation {
                    self.release_motion(animation, true);
                    self.update_finished(animation, false, false);
                    self.steer_motion(animation, false);
                }
                Value::Undefined
            }
        })
    }

    fn timing_entries(effect: &EffectState, computed: bool) -> Vec<(String, Value)> {
        let timing = &effect.timing;
        let text = |text: &str| Value::String(text.into());
        let duration = if effect.auto_duration && !computed {
            text("auto")
        } else {
            Value::Number(timing.duration)
        };
        let fill = match (timing.fill_backwards, timing.fill_forwards) {
            (true, true) => "both",
            (true, false) => "backwards",
            (false, true) => "forwards",
            (false, false) if effect.auto_fill && !computed => "auto",
            (false, false) => "none",
        };
        [
            ("delay", Value::Number(timing.delay)),
            ("direction", text(timing.direction.name())),
            ("duration", duration),
            ("easing", text(&effect.easing_text)),
            ("endDelay", Value::Number(timing.end_delay)),
            ("fill", text(fill)),
            ("iterationStart", Value::Number(timing.iteration_start)),
            ("iterations", Value::Number(timing.iterations)),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyframe_offsets_fill_in_evenly_between_the_given_ones() {
        assert_eq!(spread(&mut [None, None, None]), [0.0, 0.5, 1.0]);
        assert_eq!(spread(&mut [None, Some(0.8), None]), [0.0, 0.8, 1.0]);
        assert_eq!(
            spread(&mut [None, None, Some(0.5), None, None]),
            [0.0, 0.25, 0.5, 0.75, 1.0]
        );
        assert_eq!(spread(&mut [None]), [1.0]);
        assert_eq!(
            css_name("backgroundColor").as_deref(),
            Some("background-color")
        );
        assert_eq!(css_name("cssFloat").as_deref(), Some("float"));
        assert_eq!(css_name("offset"), None);
    }
}
