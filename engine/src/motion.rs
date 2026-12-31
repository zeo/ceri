// what moves on a page: the transitions and css animations its styles start, worked out each
// time styles are settled, for a frame or for a script that reads a style or a box. the events
// they call for wait for the next frame

use crate::css::{
    AnimatableProperty, Animation, CascadeIdentity, Marks, RunClocks, SelectorReach, Shared,
    StyleContext, StyleState, Stylesheet, Timing, Transition, TransitionState,
};
use crate::dom::{Document, NodeId};
use crate::hashing::{HashMap, HashSet};
use crate::keyframes::{Composite, EffectClock, EffectTiming, Phase};
use crate::navigation::SheetIdentity;
use std::collections::BTreeMap;
use std::rc::Rc;

type Moved = (NodeId, AnimatableProperty);

// what a look read: the document identity, its rules versions, the sum of its selector and inline
// style versions, the sheet, the state without the clock and the marks, and those
type Read = (u64, (u64, u64), u64, SheetIdentity, StyleState, Marks);

#[derive(Default)]
pub(crate) struct Motion {
    transitions: Shared<BTreeMap<Moved, TransitionState>>,
    // the number of each transition and where the last look found it
    phases: BTreeMap<Moved, (u64, Phase)>,
    // each element's css animations in the order it lists them, so they play from when they
    // were applied
    animations: BTreeMap<NodeId, Vec<AnimationRun>>,
    clocks: Shared<BTreeMap<NodeId, RunClocks>>,
    // how many transitions and animations have begun, which numbers them
    begun: u64,
    // script moved, stopped or changed one since the last frame
    steered: bool,
    // what the last look read
    read: Option<Read>,
    // the document's change and structure stamps at the last look
    since: u64,
    // what each :has() answered for an element when a write last reached it
    has_answers: crate::css::HasAnswers,
    structure: u64,
    // each element that can move as the last look read it, with the custom properties it read,
    // so one that neither changed is not read again
    nodes: HashMap<NodeId, MotionNode>,
    custom: Shared<HashMap<NodeId, crate::css::CustomMap>>,
    events: Vec<MotionEvent>,
}

struct MotionNode {
    cascade: CascadeIdentity,
    // it had a box, so a change moves it rather than shows it for the first time
    shown: bool,
    // the colour it took from an ancestor, which its own cascade does not follow
    inherited_color: Option<String>,
}

struct AnimationRun {
    id: u64,
    animation: Animation,
    clock: EffectClock,
    // script played or paused it, so its style no longer does
    pinned: bool,
    // script set its timing
    retimed: bool,
    // script changed its effect and draws it
    released: bool,
    // script cancelled it
    idle: bool,
    // where the last look found it, none before the first
    phase: Option<Phase>,
    iteration: f64,
}

// a transition or css animation in play, as script sees it
pub(crate) struct Moving {
    pub(crate) id: u64,
    pub(crate) node: NodeId,
    // the property that transitions or the name of the keyframes
    pub(crate) name: String,
    pub(crate) clock: EffectClock,
    pub(crate) timing: EffectTiming,
    // of the whole transition, or between an animation's keyframes
    pub(crate) easing: Timing,
    pub(crate) composite: Composite,
    // the values a transition goes between
    pub(crate) between: Option<(String, String)>,
    pub(crate) retimed: bool,
    pub(crate) idle: bool,
}

pub(crate) struct MotionEvent {
    pub(crate) node: NodeId,
    pub(crate) kind: &'static str,
    pub(crate) name: String,
    pub(crate) elapsed: f64,
}

impl MotionEvent {
    // elapsed in milliseconds, which script reads as seconds
    fn new(node: NodeId, kind: &'static str, name: &str, elapsed: f64) -> Self {
        Self {
            node,
            kind,
            name: name.to_string(),
            elapsed: elapsed / 1000.0,
        }
    }
}

impl AnimationRun {
    fn new(id: u64, animation: Animation, now: f64) -> Self {
        let mut clock = EffectClock::from(now);
        if animation.paused {
            clock.pause(now);
        }
        Self {
            id,
            animation,
            clock,
            pinned: false,
            retimed: false,
            released: false,
            idle: false,
            phase: None,
            iteration: 0.0,
        }
    }

    // the same entry of the element's list as it is declared now
    fn update(&mut self, animation: Animation, now: f64) {
        match (self.animation.paused, animation.paused) {
            (false, true) if !self.pinned => self.clock.pause(now),
            (true, false) if !self.pinned => self.clock.resume(now),
            _ => {}
        }
        let timing = self.animation.timing;
        self.animation = animation;
        if self.retimed {
            self.animation.timing = timing;
        }
    }

    // the clock styles draw it by
    fn drawn(&self) -> Option<EffectClock> {
        (!self.idle && !self.released).then_some(self.clock)
    }

    fn in_effect(&self, clock: u64) -> bool {
        let local = self.clock.local(clock as f64);
        let timing = &self.animation.timing;
        !self.idle && timing.moment(local, self.clock.rate).is_some()
    }

    // the starts, iterations and ends it has passed by the clock time
    fn advance(&mut self, node: NodeId, clock: u64, events: &mut Vec<MotionEvent>) {
        if self.idle {
            return;
        }
        let timing = &self.animation.timing;
        let local = self.clock.local(clock as f64);
        let phase = timing.phase(local, self.clock.rate);
        let active = timing.active_duration();
        let iteration = if phase == Phase::Active && timing.duration > 0.0 {
            ((local - timing.delay) / timing.duration).floor()
        } else {
            self.iteration
        };
        let first = (-timing.delay).clamp(0.0, active);
        let mut event = |kind, elapsed| {
            events.push(MotionEvent::new(node, kind, &self.animation.name, elapsed));
        };
        match (self.phase.unwrap_or(Phase::Before), phase) {
            (Phase::Before, Phase::Active) => event("animationstart", first),
            (Phase::Before, Phase::After) => {
                event("animationstart", first);
                event("animationend", active);
            }
            (Phase::Active, Phase::Active) if iteration != self.iteration => {
                event("animationiteration", iteration * timing.duration);
            }
            (Phase::Active, Phase::After) => event("animationend", active),
            (Phase::Active, Phase::Before) => event("animationend", 0.0),
            (Phase::After, Phase::Active) => event("animationstart", active),
            (Phase::After, Phase::Before) => {
                event("animationstart", active);
                event("animationend", 0.0);
            }
            _ => {}
        }
        self.phase = Some(phase);
        self.iteration = iteration;
    }

    fn cancel(&self, node: NodeId, clock: u64, events: &mut Vec<MotionEvent>) {
        if matches!(self.phase, Some(Phase::Before | Phase::Active)) {
            let elapsed = self.clock.local(clock as f64) - self.animation.timing.delay;
            events.push(MotionEvent::new(
                node,
                "animationcancel",
                &self.animation.name,
                elapsed.max(0.0),
            ));
        }
    }
}

// an element's animations as it lists them now: one keeps running under its name, matched
// from the end of the list as css has it, and the rest are cancelled or begun
fn update_runs(
    runs: &mut Vec<AnimationRun>,
    animations: Vec<Animation>,
    node: NodeId,
    clock: u64,
    begun: &mut u64,
    events: &mut Vec<MotionEvent>,
) {
    let mut earlier = std::mem::take(runs);
    for animation in animations.into_iter().rev() {
        let kept = earlier
            .iter()
            .rposition(|run| run.animation.name == animation.name)
            .map(|at| earlier.remove(at));
        runs.push(match kept {
            Some(mut run) => {
                run.update(animation, clock as f64);
                run
            }
            None => {
                *begun += 1;
                AnimationRun::new(*begun, animation, clock as f64)
            }
        });
    }
    runs.reverse();
    for run in &earlier {
        run.cancel(node, clock, events);
    }
}

impl Motion {
    pub(crate) fn transitions(&self) -> &Shared<BTreeMap<Moved, TransitionState>> {
        &self.transitions
    }

    pub(crate) fn clocks(&self) -> &Shared<BTreeMap<NodeId, RunClocks>> {
        &self.clocks
    }

    pub(crate) fn take_steered(&mut self) -> bool {
        std::mem::take(&mut self.steered)
    }

    pub(crate) fn take_events(&mut self) -> Vec<MotionEvent> {
        std::mem::take(&mut self.events)
    }

    // everything in play, an element's transitions and then its animations as it lists them
    pub(crate) fn moving(&self) -> impl Iterator<Item = Moving> {
        let transitions = self.transitions.iter().map(|(key, active)| Moving {
            id: self.phases.get(key).map_or(0, |(id, _)| *id),
            node: key.0,
            name: key.1.name().to_string(),
            clock: active.clock,
            timing: EffectTiming {
                fill_backwards: true,
                ..active.timing
            },
            easing: active.easing.clone(),
            composite: Composite::Replace,
            between: Some((active.from.clone(), active.to.clone())),
            retimed: false,
            idle: false,
        });
        let runs = (self.animations.iter()).flat_map(|(node, runs)| {
            runs.iter().map(|run| Moving {
                id: run.id,
                node: *node,
                name: run.animation.name.clone(),
                clock: run.clock,
                timing: run.animation.timing,
                easing: run.animation.easing.clone(),
                composite: run.animation.composite,
                between: None,
                retimed: run.retimed,
                idle: run.idle,
            })
        });
        transitions.chain(runs)
    }

    fn run(&mut self, id: u64) -> Option<(NodeId, &mut AnimationRun)> {
        self.animations
            .iter_mut()
            .flat_map(|(node, runs)| runs.iter_mut().map(|run| (*node, run)))
            .find(|(_, run)| run.id == id)
    }

    fn transition(&self, id: u64) -> Option<Moved> {
        let mut phases = self.phases.iter();
        phases.find(|(_, (own, _))| *own == id).map(|(key, _)| *key)
    }

    // script moved the clock, and with pinned it plays or pauses from now on
    pub(crate) fn steer(&mut self, id: u64, clock: EffectClock, pinned: bool) {
        self.steered = true;
        if let Some(key) = self.transition(id) {
            if self.transitions[&key].clock != clock
                && let Some(active) = self.transitions.make_mut().get_mut(&key)
            {
                active.clock = clock;
            }
        } else if let Some((_, run)) = self.run(id) {
            run.clock = clock;
            run.pinned |= pinned;
            run.idle = false;
        }
        self.share_clocks();
    }

    // script cancelled it
    pub(crate) fn stop(&mut self, id: u64, clock: u64) {
        self.steered = true;
        if let Some(key) = self.transition(id) {
            self.cancel_transition(key, clock);
            return;
        }
        let mut events = Vec::new();
        if let Some((node, run)) = self.run(id) {
            run.cancel(node, clock, &mut events);
            run.idle = true;
            run.phase = None;
            run.iteration = 0.0;
        }
        self.events.append(&mut events);
        self.share_clocks();
    }

    // script changed the timing of its effect
    pub(crate) fn retime(&mut self, id: u64, timing: EffectTiming, easing: &Timing) {
        if let Some(key) = self.transition(id) {
            if let Some(active) = self.transitions.make_mut().get_mut(&key) {
                active.timing = timing;
                active.easing = easing.clone();
            }
        } else if let Some((_, run)) = self.run(id) {
            run.animation.timing = timing;
            run.retimed = true;
        }
        self.release(id);
    }

    // script draws an animation from now on
    pub(crate) fn release(&mut self, id: u64) {
        self.steered = true;
        if let Some((_, run)) = self.run(id) {
            run.released = true;
        }
        self.share_clocks();
    }

    // the next look reads every element again
    pub(crate) fn forget_read(&mut self) {
        self.read = None;
    }

    // notices what the styles as they now stand start, replace and cancel, and what the clock
    // has passed, and says whether what moves is different from before
    pub(crate) fn settle(
        &mut self,
        document: &Document,
        stylesheet: &Rc<Stylesheet>,
        mut state: StyleState,
    ) -> bool {
        if state.reduced_motion {
            let moving = !self.transitions.is_empty() || !self.animations.is_empty();
            *self = Self {
                begun: self.begun,
                ..Self::default()
            };
            return moving;
        }
        let clock = state.clock;
        state.clock = 0;
        let read = (
            document.identity(),
            (document.rules_version(), document.beside_sheets_version()),
            // both only grow, so their sum moves when either does
            document.selector_version() + document.inline_style_version(),
            SheetIdentity::of(stylesheet),
            Marks::default().put(StyleState {
                text_selections: Default::default(),
                ..state.clone()
            }),
            stylesheet.known_marks(document, &state),
        );
        state.clock = clock;
        // the declared values can only differ when something they read did
        if self.read.as_ref() == Some(&read) {
            return self.advance(clock);
        }
        let earlier = self.read.replace(read);
        let since = std::mem::replace(&mut self.since, document.change_stamp());
        // what a change reaches is told by the sheet the motion was worked out under
        let succession = (earlier.as_ref())
            .filter(|read| read.3.sheet().identity() != stylesheet.identity())
            .and_then(|read| stylesheet.succeeded(read.3.sheet().identity()));
        let restyled = (succession.as_ref())
            .filter(|sheets| !sheets.changes_keyframes())
            .and_then(|sheets| sheets.restyled(document, &state));
        let frames_changed = succession.is_some() && restyled.is_none();
        let incremental = since != 0
            && earlier.as_ref().zip(self.read.as_ref()).is_some_and(
                |((document, rules, _, sheet, state, _), now)| {
                    let sheets = match restyled.is_some() {
                        true => rules.1 == now.1.1,
                        false => *rules == now.1 && *sheet == now.3,
                    };
                    *document == now.0 && sheets && *state == now.4
                },
            );
        let dirty = incremental
            .then(|| {
                if self.nodes.is_empty()
                    && !stylesheet.has_motion_rules()
                    && !document.has_shadow_roots()
                    && state.script_animations.is_empty()
                    && self.structure == document.structural_stamp()
                {
                    // only a direct style write can introduce motion in this tree
                    self.has_answers.clear();
                    return Some(document.written_since(since).nodes);
                }
                let marks = (earlier.as_ref().map(|read| &read.5))
                    .zip(self.read.as_ref().map(|read| &read.5));
                let last = succession.as_ref().map(|sheets| sheets.before());
                dirty_elements(
                    document,
                    last.unwrap_or(stylesheet),
                    &state,
                    since,
                    marks,
                    &mut self.has_answers,
                    restyled.unwrap_or_default(),
                )
            })
            .flatten();
        if dirty.is_none() || succession.is_some() {
            // these go by the places of one sheet's selectors
            self.has_answers.clear();
        }

        // the cascades are read through the ones kept from layout to layout
        let _styles = crate::css::memoize_styles();
        let may_move = |node: &NodeId| {
            document.element(*node).is_some_and(|element| {
                stylesheet.may_animate_element(document, *node, element, &state)
                    || stylesheet.may_animate_in_shadow(document, *node, element, &state)
            })
        };
        let (mut candidates, still) = match &dirty {
            Some(dirty) => dirty.iter().copied().partition(may_move),
            None => (collect_candidates(stylesheet, &state, document), Vec::new()),
        };
        // an element that could not move until now was last styled by the cascade kept for it,
        // which the first one worked out below replaces
        let same_document = (earlier.as_ref()).is_some_and(|read| read.0 == document.identity());
        let last_sheet = earlier.as_ref().map_or(stylesheet, |read| read.3.sheet());
        let kept: HashMap<NodeId, Rc<crate::css::Cascade>> = candidates
            .iter()
            .filter(|node| same_document && !self.nodes.contains_key(*node))
            .filter_map(|&node| Some((node, last_sheet.kept_cascade(node)?)))
            .collect();
        // custom properties cost a pass over the document, so only a page with elements that
        // can move pays for it
        if !candidates.is_empty() || (dirty.is_some() && !self.nodes.is_empty()) {
            stylesheet.seed_has_answers(&mut self.has_answers, document, &state);
            stylesheet.populate_custom_properties(document, &mut state);
        }
        let last_custom = std::mem::replace(&mut self.custom, state.custom_properties.clone());
        let custom_unchanged = last_custom == state.custom_properties;
        // a rule that asks for a custom property's value can come to move any element
        let incremental =
            dirty.is_some() && (custom_unchanged || !stylesheet.has_style_container_queries());
        if dirty.is_some() && !incremental {
            candidates = collect_candidates(stylesheet, &state, document);
        } else if incremental && !custom_unchanged {
            let inheriting = under_changed(document, &last_custom, &state.custom_properties);
            let looked_at: HashSet<NodeId> = candidates.iter().chain(&still).copied().collect();
            candidates.extend(
                inheriting
                    .into_iter()
                    .filter(|node| self.nodes.contains_key(node) && !looked_at.contains(node)),
            );
        }

        let mut pass = Pass {
            document,
            stylesheet,
            state: &state,
            last_state: &StyleState {
                custom_properties: last_custom,
                ..StyleState::default()
            },
            custom_unchanged,
            frames_changed,
            clock,
            shown: HashMap::default(),
            colors: HashMap::default(),
            transitions: HashMap::default(),
            animations: HashMap::default(),
            comparison: Comparison::default(),
            changed: false,
        };
        let structure = std::mem::replace(&mut self.structure, document.structural_stamp());
        let mut gone: Vec<NodeId> = if incremental {
            still
                .into_iter()
                .filter(|node| self.nodes.contains_key(node))
                .collect()
        } else {
            let found: HashSet<NodeId> = candidates.iter().copied().collect();
            let nodes = self.nodes.keys().copied();
            nodes.filter(|node| !found.contains(node)).collect()
        };
        if incremental && structure != self.structure {
            let nodes = self.nodes.keys().copied();
            gone.extend(nodes.filter(|&node| !document.is_connected(node)));
        }
        gone.sort_unstable();
        for node in gone {
            self.nodes.remove(&node);
            self.cancel_transitions(&mut pass, node, &[]);
            self.cancel_animations(node, clock);
        }
        for node in candidates {
            self.settle_element(&mut pass, node, kept.get(&node));
        }
        let mut changed = pass.changed;
        if cfg!(feature = "recheck") && incremental {
            let full = collect_candidates(stylesheet, &state, document);
            assert_eq!(
                self.nodes.len(),
                full.len(),
                "incremental motion scan candidate count drifted"
            );
            for node in full {
                assert!(
                    self.nodes.contains_key(&node),
                    "incremental motion scan missed candidate {node:?}"
                );
            }
        }
        changed |= self.advance(clock);
        self.share_clocks() || changed
    }

    fn settle_element(
        &mut self,
        pass: &mut Pass<'_>,
        node: NodeId,
        kept: Option<&Rc<crate::css::Cascade>>,
    ) {
        let &mut Pass {
            document,
            stylesheet,
            state,
            last_state,
            clock,
            ..
        } = pass;
        let cascade = stylesheet.cascade_identity(context(document, node, state));
        let custom = crate::css::inherited_custom_properties(state, document, node);
        let last_custom = crate::css::inherited_custom_properties(last_state, document, node);
        let last = self.nodes.remove(&node).or_else(|| {
            let cascade = cascade.with_cascade(kept?.clone());
            Some(MotionNode {
                shown: !displays_none(&cascade, last_custom),
                cascade,
                inherited_color: None,
            })
        });
        let mut shown = pass.shows(node, &cascade, &self.transitions);
        // the same kept cascade under the same custom properties declares the same values
        let same = last.as_ref().is_some_and(|last| {
            pass.custom_unchanged
                && !pass.frames_changed
                && last.inherited_color.is_none()
                && last.cascade == cascade
                && last.shown == shown
        });
        if same {
            pass.shown.insert(node, shown);
            self.nodes.extend(last.map(|last| (node, last)));
            return;
        }
        let parsed = (
            cascade.ptr(),
            custom.map_or(0, |custom| std::ptr::from_ref(custom) as usize),
        );
        let transitions = pass
            .transitions
            .entry(parsed)
            .or_insert_with(|| cascade.transitions(custom).into_iter().flatten().collect())
            .clone();
        let before = last.as_ref().filter(|last| last.shown);
        // one whose display is to go with a transition keeps its box until that is over
        shown |= before.is_some_and(|before| {
            displays_none(&cascade, custom)
                && !displays_none(&before.cascade, last_custom)
                && transitions.iter().any(|transition| {
                    transition.lasts()
                        && transition
                            .property
                            .expand()
                            .any(|property| property == AnimatableProperty::Display)
                })
        });
        pass.shown.insert(node, shown);
        let mut animations = pass
            .animations
            .entry(parsed)
            .or_insert_with(|| {
                let mut animations = cascade.animations(custom);
                animations.retain(|animation| stylesheet.has_keyframes(&animation.name));
                animations
            })
            .clone();
        if animations.is_empty() {
            self.cancel_animations(node, clock);
        } else {
            // an element without a box has nothing in motion, and plays from the start once
            // it has one again
            if !shown {
                animations.clear();
            }
            update_runs(
                self.animations.entry(node).or_default(),
                animations,
                node,
                clock,
                &mut self.begun,
                &mut self.events,
            );
        }
        // one shown for the first time moves only from its @starting-style
        let starting = before
            .is_none()
            .then(|| stylesheet.starting_identity(document, node, state, &cascade))
            .flatten();
        let from = before.map(|before| &before.cascade).or(starting.as_ref());
        // with nothing to move from, or the same values as before, only what is inherited is read
        let unmoved = from.is_none_or(|from| pass.custom_unchanged && *from == cascade);
        let mut inherited_color = None;
        if shown && !transitions.is_empty() {
            let mut comparison = std::mem::take(&mut pass.comparison);
            comparison.compare(&transitions, from, &cascade, last_custom, custom, unmoved);
            for change in &comparison.changed {
                let mut old = change.old.as_ref();
                let mut new = change.new.as_ref();
                // two elements with the same cascade can inherit different colours
                if change.property == AnimatableProperty::Color {
                    if new.is_none() {
                        inherited_color = pass.inherited_color(node);
                        new = inherited_color.as_ref();
                    }
                    if old.is_none() {
                        old = before.and_then(|last| last.inherited_color.as_ref());
                    }
                }
                if let (Some(old), Some(new)) = (old, new)
                    && old != new
                {
                    self.change(
                        pass,
                        (node, change.property),
                        &transitions[change.index],
                        (old.clone(), new.clone()),
                    );
                }
            }
            self.cancel_transitions(pass, node, &comparison.listed);
            pass.comparison = comparison;
        } else {
            self.cancel_transitions(pass, node, &[]);
        }
        self.nodes.insert(
            node,
            MotionNode {
                cascade,
                shown,
                inherited_color,
            },
        );
    }

    // a declared value has changed, which replaces a transition of it from where that stands
    fn change(
        &mut self,
        pass: &mut Pass<'_>,
        key: Moved,
        transition: &Transition,
        (from, to): (String, String),
    ) {
        let (node, property) = key;
        let &mut Pass {
            document,
            stylesheet,
            state,
            clock,
            ..
        } = pass;
        let running = self
            .transitions
            .get(&key)
            .filter(|running| running.progress(clock).is_some())
            .cloned();
        if self.transitions.contains_key(&key) {
            self.cancel_transition(key, clock);
            pass.changed = true;
        }
        // an animation of the property hides the change, and a change that isn't seen does
        // not move
        let animated = self.animations.get(&node).is_some_and(|runs| {
            runs.iter().any(|run| {
                run.in_effect(clock)
                    && stylesheet.keyframes_set(&run.animation.name, property.name())
            })
        }) || state.script_animations.get(&node).is_some_and(|effects| {
            effects.iter().any(|effect| {
                effect.progress(clock).is_some()
                    && effect
                        .tracks
                        .iter()
                        .any(|track| track.property == property.name())
            })
        });
        if animated {
            return;
        }
        let from = running
            .as_ref()
            .and_then(|running| running.value(stylesheet, document, property, clock))
            .unwrap_or(from);
        let Some(begun) =
            TransitionState::begin(transition, property, (from, to), running.as_ref(), clock)
        else {
            return;
        };
        let first = begun.first_elapsed();
        let name = property.name();
        self.events
            .push(MotionEvent::new(node, "transitionrun", name, first));
        let phase = begun.phase(clock);
        if phase != Phase::Before {
            self.events
                .push(MotionEvent::new(node, "transitionstart", name, first));
        }
        self.begun += 1;
        self.phases.insert(key, (self.begun, phase));
        self.transitions.make_mut().insert(key, begun);
        pass.changed = true;
    }

    // ends an element's transitions of all but the properties listed
    fn cancel_transitions(
        &mut self,
        pass: &mut Pass<'_>,
        node: NodeId,
        listed: &[AnimatableProperty],
    ) {
        let ended: Vec<Moved> = self
            .transitions
            .range((node, AnimatableProperty::FIRST)..=(node, AnimatableProperty::CUSTOM_LAST))
            .map(|(key, _)| *key)
            .filter(|(_, property)| !listed.contains(property))
            .collect();
        for key in ended {
            self.cancel_transition(key, pass.clock);
            pass.changed = true;
        }
    }

    fn cancel_animations(&mut self, node: NodeId, clock: u64) {
        for run in self.animations.remove(&node).iter().flatten() {
            run.cancel(node, clock, &mut self.events);
        }
    }

    fn cancel_transition(&mut self, key: Moved, clock: u64) {
        let Some(active) = self.transitions.make_mut().remove(&key) else {
            return;
        };
        if self.transitions.is_empty() {
            self.transitions = Shared::default();
        }
        if !matches!(self.phases.remove(&key), Some((_, Phase::After))) {
            let elapsed = active.clock.local(clock as f64) - active.timing.delay;
            self.events.push(MotionEvent::new(
                key.0,
                "transitioncancel",
                key.1.name(),
                elapsed.clamp(0.0, active.timing.duration),
            ));
        }
    }

    // the starts, turns and ends the clock has passed; a finished transition goes, so the page
    // stops asking for frames
    fn advance(&mut self, clock: u64) -> bool {
        // where script moves something to and away from between two frames never happened
        if self.steered {
            return false;
        }
        for (node, runs) in &mut self.animations {
            for run in runs {
                run.advance(*node, clock, &mut self.events);
            }
        }
        if self.transitions.is_empty() {
            return false;
        }
        let mut over = Vec::new();
        let mut running: Vec<_> = self.transitions.iter().collect();
        running.sort_by_key(|((node, property), _)| (*node, property.name()));
        for (key, active) in running {
            let phase = active.phase(clock);
            let looked = self.phases.entry(*key).or_insert((0, Phase::Before));
            let last = std::mem::replace(&mut looked.1, phase);
            let mut event = |kind, elapsed| {
                self.events
                    .push(MotionEvent::new(key.0, kind, key.1.name(), elapsed));
            };
            if last == Phase::Before && phase != Phase::Before {
                event("transitionstart", active.first_elapsed());
            }
            if phase == Phase::After {
                event("transitionend", active.timing.duration);
                over.push(*key);
            } else if active.clock.rate < 0.0 && active.clock.local(clock as f64) <= 0.0 {
                event("transitionend", 0.0);
                over.push(*key);
            }
        }
        if over.is_empty() {
            return false;
        }
        let transitions = self.transitions.make_mut();
        for key in over {
            self.phases.remove(&key);
            transitions.remove(&key);
        }
        if self.transitions.is_empty() {
            self.transitions = Shared::default();
        }
        true
    }

    // the clocks layout samples the animations by, shared again only when one is different
    fn share_clocks(&mut self) -> bool {
        let same = self.clocks.len() == self.animations.len()
            && self.animations.iter().all(|(node, runs)| {
                self.clocks.get(node).is_some_and(|clocks| {
                    clocks
                        .iter()
                        .map(|(name, clock)| (name, *clock))
                        .eq(runs.iter().map(|run| (&run.animation.name, run.drawn())))
                })
            });
        if !same {
            self.clocks = Shared::from_value(
                self.animations
                    .iter()
                    .map(|(node, runs)| {
                        let clocks = runs
                            .iter()
                            .map(|run| (run.animation.name.clone(), run.drawn()))
                            .collect();
                        (*node, clocks)
                    })
                    .collect(),
            );
        }
        !same
    }
}

type Parsed<T> = HashMap<(usize, usize), T>;

// keep the last pair of cascades alive while their comparison can be reused
#[derive(Default)]
struct Comparison {
    before: Option<CascadeIdentity>,
    after: Option<CascadeIdentity>,
    custom: [Option<*const crate::css::CustomProps>; 2],
    listed: Vec<AnimatableProperty>,
    changed: Vec<Change>,
}

struct Change {
    index: usize,
    property: AnimatableProperty,
    old: Option<String>,
    new: Option<String>,
}

impl Comparison {
    fn compare(
        &mut self,
        transitions: &[Transition],
        from: Option<&CascadeIdentity>,
        to: &CascadeIdentity,
        previous: Option<&crate::css::CustomProps>,
        current: Option<&crate::css::CustomProps>,
        unmoved: bool,
    ) {
        // the two style states own the property maps throughout this pass
        let custom = [
            previous.map(std::ptr::from_ref),
            current.map(std::ptr::from_ref),
        ];
        if self.before.as_ref() == from && self.after.as_ref() == Some(to) && self.custom == custom
        {
            return;
        }
        crate::profile::count("motion: transition comparisons");
        self.before = from.cloned();
        self.after = Some(to.clone());
        self.custom = custom;
        self.listed.clear();
        self.changed.clear();
        for (index, transition) in transitions.iter().enumerate() {
            for property in transition.property.expand() {
                // the last entry for a property comes first
                if self.listed.contains(&property) {
                    continue;
                }
                self.listed.push(property);
                if unmoved && property != AnimatableProperty::Color {
                    continue;
                }
                let name = property.name();
                let old = from.and_then(|from| from.value(name, previous));
                let new = to.value(name, current);
                if old != new || property == AnimatableProperty::Color && new.is_none() {
                    self.changed.push(Change {
                        index,
                        property,
                        old: old.map(std::borrow::Cow::into_owned),
                        new: new.map(std::borrow::Cow::into_owned),
                    });
                }
            }
        }
    }
}

// one look over the elements that can move
struct Pass<'a> {
    document: &'a Document,
    stylesheet: &'a Stylesheet,
    state: &'a StyleState,
    // with the custom properties of the last look
    last_state: &'a StyleState,
    custom_unchanged: bool,
    // the same declared values may call for other keyframes
    frames_changed: bool,
    clock: u64,
    // whether an element generates a box
    shown: HashMap<NodeId, bool>,
    // the colour an element has, from itself or the nearest ancestor that declares one
    colors: HashMap<NodeId, Option<String>>,
    transitions: Parsed<Rc<[Transition]>>,
    animations: Parsed<Vec<Animation>>,
    comparison: Comparison,
    changed: bool,
}

impl Pass<'_> {
    fn shows(
        &mut self,
        node: NodeId,
        cascade: &CascadeIdentity,
        transitions: &BTreeMap<Moved, TransitionState>,
    ) -> bool {
        let hidden = self
            .document
            .element(node)
            .and_then(|element| element.attr("hidden"))
            .is_some_and(|hidden| !hidden.eq_ignore_ascii_case("until-found"));
        let custom = crate::css::inherited_custom_properties(self.state, self.document, node);
        let displayed = !hidden && !displays_none(cascade, custom);
        // a display that is in transition keeps the box until it is over
        let leaving = || {
            transitions
                .get(&(node, AnimatableProperty::Display))
                .is_some_and(|active| active.progress(self.clock).is_some())
        };
        if !displayed && !leaving() {
            return false;
        }
        let Some(parent) = self.document.ancestors(node).next() else {
            return true;
        };
        if self.document.element(parent).is_none() {
            return true;
        }
        if let Some(&shown) = self.shown.get(&parent) {
            return shown;
        }
        let cascade = self
            .stylesheet
            .cascade_identity(context(self.document, parent, self.state));
        let shown = self.shows(parent, &cascade, transitions);
        self.shown.insert(parent, shown);
        shown
    }

    fn inherited_color(&mut self, node: NodeId) -> Option<String> {
        let parent = self.document.parent_element(node)?;
        if let Some(color) = self.colors.get(&parent) {
            return color.clone();
        }
        let cascade = self
            .stylesheet
            .cascade_identity(context(self.document, parent, self.state));
        let custom = crate::css::inherited_custom_properties(self.state, self.document, parent);
        let color = cascade
            .value("color", custom)
            .map(std::borrow::Cow::into_owned)
            .or_else(|| self.inherited_color(parent));
        self.colors.insert(parent, color.clone());
        color
    }
}

fn displays_none(cascade: &CascadeIdentity, custom: Option<&crate::css::CustomProps>) -> bool {
    cascade
        .value("display", custom)
        .is_some_and(|display| display.eq_ignore_ascii_case("none"))
}

fn context<'a>(document: &'a Document, node: NodeId, state: &'a StyleState) -> StyleContext<'a> {
    StyleContext {
        document,
        node,
        pseudo: None,
        parent_font_size: 16.0,
        parent_color: crate::css::Color::BLACK,
        parent_weight: crate::css::FontWeight::NORMAL,
        parent_text: crate::css::SharedText::default(),
        state,
    }
}

// connected elements whose motion a full look reads, in tree order
fn collect_candidates(
    stylesheet: &Stylesheet,
    state: &StyleState,
    document: &Document,
) -> Vec<NodeId> {
    let mut found: Vec<NodeId> = document
        .connected_elements()
        .filter(|&(node, element)| stylesheet.may_animate_element(document, node, element, state))
        .map(|(node, _)| node)
        .collect();
    if document.has_shadow_roots() {
        let mut trees = vec![document.root()];
        while let Some(tree) = trees.pop() {
            for root in document
                .descendants(tree)
                .filter_map(|node| document.shadow_root(node))
            {
                found.extend(stylesheet.shadow_motion_candidates(document, root, state));
                trees.push(root);
            }
        }
        found.sort_unstable();
        found.dedup();
    }
    found
}

// the elements that inherit custom properties from one whose own differ between two looks
fn under_changed(
    document: &Document,
    last: &HashMap<NodeId, crate::css::CustomMap>,
    now: &HashMap<NodeId, crate::css::CustomMap>,
) -> HashSet<NodeId> {
    let differs = |(node, map): &(&NodeId, &crate::css::CustomMap)| {
        last.get(node)
            .is_none_or(|last| !Rc::ptr_eq(last, map) && last != *map)
    };
    let gone = last.keys().filter(|node| !now.contains_key(node));
    let mut waiting: Vec<NodeId> = now
        .iter()
        .filter(differs)
        .map(|(node, _)| node)
        .chain(gone)
        .copied()
        .collect();
    waiting.retain(|&node| document.is_connected(node));
    let mut found = HashSet::default();
    while let Some(node) = waiting.pop() {
        if found.insert(node) {
            waiting.extend(document.children(node));
            waiting.extend(document.shadow_root(node));
        }
    }
    found
}

// connected elements whose motion rules or cascade could have changed since `since`, or none
// when selector reach requires a full document walk
fn dirty_elements(
    document: &Document,
    stylesheet: &Stylesheet,
    state: &StyleState,
    since: u64,
    marks: Option<(&Marks, &Marks)>,
    has_answers: &mut crate::css::HasAnswers,
    restyled: Vec<NodeId>,
) -> Option<Vec<NodeId>> {
    let written = document.written_since(since);
    let marked = match marks {
        Some((last, now)) if last != now => {
            stylesheet.restyled_by_marks(document, last, now, has_answers, state)?
        }
        _ => Vec::new(),
    };
    if written.is_empty() && marked.is_empty() && restyled.is_empty() {
        return Some(Vec::new());
    }
    let subjects = stylesheet.unversioned_subjects(document, &written.nodes, since);
    let mut roots = stylesheet.restyled_by_selectors(document, &subjects, &written, since)?;
    let elements: Vec<NodeId> = written
        .all()
        .filter(|&node| document.is_element(node))
        .chain(subjects.iter().copied())
        .collect();
    if stylesheet.selector_reach() == SelectorReach::Anywhere {
        roots.extend(stylesheet.has_reach_since(document, &elements, since, has_answers, state)?);
    }
    roots.extend(stylesheet.restyled_by_shadow_sheets(document, &written, since)?);
    roots.extend(subjects);
    roots.extend(marked);
    roots.extend(restyled);
    roots.extend(written.nodes);
    let mut dirty = HashSet::default();
    let mut elements = Vec::new();
    let mut stack = Vec::new();
    for root in roots {
        if !dirty.insert(root) {
            continue;
        }
        stack.push(root);
        while let Some(node) = stack.pop() {
            if document.element(node).is_some() {
                elements.push(node);
            }
            let inside = document.shadow_root(node);
            for child in document.children(node).iter().rev().copied().chain(inside) {
                if dirty.insert(child) {
                    stack.push(child);
                }
            }
        }
    }
    Some(elements)
}
