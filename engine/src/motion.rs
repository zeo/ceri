// what moves on a page: the transitions and css animations its styles start, worked out each
// time styles are settled, for a frame or for a script that reads a style or a box. the events
// they call for wait for the next frame

use crate::css::{
    AnimatableProperty, Animation, CascadeIdentity, MAX_TRANSITIONS, SelectorReach, Shared,
    StyleContext, StyleState, Stylesheet, Transition, TransitionState,
};
use crate::dom::{Document, NodeId};
use crate::hashing::{HashMap, HashSet};
use crate::keyframes::{EffectClock, Phase};
use crate::navigation::SheetIdentity;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

type Moved = (NodeId, AnimatableProperty);

#[derive(Default)]
pub(crate) struct Motion {
    transitions: Shared<BTreeMap<Moved, TransitionState>>,
    // where the last look found each transition
    phases: BTreeMap<Moved, Phase>,
    // each element's css animations in the order it lists them, so they play from when they
    // were applied
    animations: BTreeMap<NodeId, Vec<AnimationRun>>,
    clocks: Shared<BTreeMap<NodeId, Vec<(String, EffectClock)>>>,
    // the value each property that can move was last declared with
    declared: BTreeMap<Moved, String>,
    // what the last look read: the document identity, its rules version, the sum of its
    // selector and inline style versions, the sheet and the state without the clock
    read: Option<(u64, u64, u64, SheetIdentity, StyleState)>,
    // the document change stamp of the last look
    since: u64,
    // each element that can move as the last look read it, with the custom properties it read,
    // so one that neither changed is not read again
    nodes: HashMap<NodeId, MotionNode>,
    custom: Shared<HashMap<NodeId, crate::css::CustomMap>>,
    events: Vec<MotionEvent>,
}

struct MotionNode {
    cascade: CascadeIdentity,
    keys: Vec<Moved>,
    // it had a box, so a change moves it rather than shows it for the first time
    shown: bool,
    // one of its values came from an ancestor, which its own cascade does not follow
    inherits: bool,
}

struct AnimationRun {
    animation: Animation,
    clock: EffectClock,
    // where the last look found it, none before the first
    phase: Option<Phase>,
    iteration: f64,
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
    fn new(animation: Animation, now: f64) -> Self {
        let mut clock = EffectClock::from(now);
        if animation.paused {
            clock.pause(now);
        }
        Self {
            animation,
            clock,
            phase: None,
            iteration: 0.0,
        }
    }

    // the same entry of the element's list as it is declared now
    fn update(&mut self, animation: Animation, now: f64) {
        match (self.animation.paused, animation.paused) {
            (false, true) => self.clock.pause(now),
            (true, false) => self.clock.resume(now),
            _ => {}
        }
        self.animation = animation;
    }

    fn in_effect(&self, clock: u64) -> bool {
        let local = self.clock.local(clock as f64);
        self.animation
            .timing
            .moment(local, self.clock.rate)
            .is_some()
    }

    // the starts, iterations and ends it has passed by the clock time
    fn advance(&mut self, node: NodeId, clock: u64, events: &mut Vec<MotionEvent>) {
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
        if self.phase != Some(Phase::After) {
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
            None => AnimationRun::new(animation, clock as f64),
        });
    }
    runs.reverse();
    for run in &earlier {
        run.cancel(node, clock, events);
    }
    for run in runs {
        run.advance(node, clock, events);
    }
}

impl Motion {
    pub(crate) fn transitions(&self) -> &Shared<BTreeMap<Moved, TransitionState>> {
        &self.transitions
    }

    pub(crate) fn clocks(&self) -> &Shared<BTreeMap<NodeId, Vec<(String, EffectClock)>>> {
        &self.clocks
    }

    pub(crate) fn take_events(&mut self) -> Vec<MotionEvent> {
        std::mem::take(&mut self.events)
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
            *self = Self::default();
            return moving;
        }
        let clock = state.clock;
        state.clock = 0;
        let read = (
            document.identity(),
            document.rules_version(),
            // both only grow, so their sum moves when either does
            document.selector_version() + document.inline_style_version(),
            SheetIdentity::of(stylesheet),
            state.clone(),
        );
        state.clock = clock;
        // the declared values can only differ when something they read did
        if self.read.as_ref() == Some(&read) {
            for (node, runs) in &mut self.animations {
                for run in runs {
                    run.advance(*node, clock, &mut self.events);
                }
            }
            return self.advance_transitions(clock);
        }
        let earlier = self.read.replace(read);
        let since = std::mem::replace(&mut self.since, document.change_stamp());
        let incremental = since != 0
            && stylesheet.follows_versions()
            && !document.has_shadow_roots()
            && earlier.as_ref().zip(self.read.as_ref()).is_some_and(
                |((document, rules, _, sheet, state), now)| {
                    *document == now.0 && *rules == now.1 && *sheet == now.3 && *state == now.4
                },
            );
        let dirty = incremental
            .then(|| dirty_nodes(document, stylesheet, since))
            .flatten();

        // the cascades are read through the ones kept from layout to layout
        let _styles = crate::css::memoize_styles();
        let candidates = match &dirty {
            Some((_, elements)) => elements
                .iter()
                .copied()
                .filter(|&node| {
                    document.element(node).is_some_and(|element| {
                        stylesheet.may_animate_element(document, node, element, &state)
                    })
                })
                .collect(),
            None => collect_candidates(stylesheet, &state, document),
        };
        // an element that could not move until now was last styled by the cascade kept for it,
        // which the first one worked out below replaces
        let last_sheet = earlier.as_ref().map_or(stylesheet, |read| read.3.sheet());
        let kept: HashMap<NodeId, Rc<crate::css::Cascade>> = candidates
            .iter()
            .filter(|node| !self.nodes.contains_key(*node))
            .filter_map(|&node| Some((node, last_sheet.kept_cascade(node)?)))
            .collect();
        // custom properties cost a pass over the document, so only a page with elements that
        // can move pays for it
        if !candidates.is_empty() || (dirty.is_some() && !self.nodes.is_empty()) {
            stylesheet.populate_custom_properties(document, &mut state);
        }
        let custom_unchanged = self.custom == state.custom_properties;
        let (candidates, dirty) = match dirty {
            Some((dirty, _)) if custom_unchanged => (candidates, Some(dirty)),
            Some(_) => (collect_candidates(stylesheet, &state, document), None),
            None => (candidates, None),
        };

        let mut pass = Pass {
            document,
            stylesheet,
            state: &state,
            clock,
            seen: BTreeSet::new(),
            seen_animations: BTreeSet::new(),
            shown: HashMap::default(),
            colors: HashMap::default(),
            transitions: HashMap::default(),
            animations: HashMap::default(),
            changed: false,
        };
        let mut earlier = std::mem::take(&mut self.nodes);
        if let Some(dirty) = &dirty {
            let (written, untouched): (Vec<_>, Vec<_>) = earlier
                .drain()
                .filter(|(node, _)| document.is_connected(*node))
                .partition(|(node, _)| dirty.contains(node));
            for (node, last) in untouched {
                self.keep(&mut pass, node, last);
            }
            earlier.extend(written);
        }
        for node in candidates {
            let last = earlier.remove(&node);
            self.settle_element(&mut pass, node, last, kept.get(&node), custom_unchanged);
        }
        let Pass {
            seen,
            seen_animations,
            mut changed,
            ..
        } = pass;
        if cfg!(feature = "recheck") && dirty.is_some() {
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
        self.custom = state.custom_properties.clone();

        let dropped: Vec<Moved> = self
            .transitions
            .keys()
            .copied()
            .filter(|key| !seen.contains(key))
            .collect();
        for key in dropped {
            self.cancel_transition(key, clock);
            changed = true;
        }
        changed |= self.advance_transitions(clock);
        self.declared.retain(|key, _| seen.contains(key));
        for (node, runs) in &self.animations {
            if !seen_animations.contains(node) {
                for run in runs {
                    run.cancel(*node, clock, &mut self.events);
                }
            }
        }
        self.animations
            .retain(|node, _| seen_animations.contains(node));
        self.share_clocks() || changed
    }

    // an element nothing has reached since the last look goes on as it was
    fn keep(&mut self, pass: &mut Pass<'_>, node: NodeId, last: MotionNode) {
        pass.seen.extend(last.keys.iter().copied());
        pass.shown.insert(node, last.shown);
        if let Some(runs) = self.animations.get_mut(&node) {
            pass.seen_animations.insert(node);
            for run in runs {
                run.advance(node, pass.clock, &mut self.events);
            }
        }
        self.nodes.insert(node, last);
    }

    fn settle_element(
        &mut self,
        pass: &mut Pass<'_>,
        node: NodeId,
        last: Option<MotionNode>,
        kept: Option<&Rc<crate::css::Cascade>>,
        custom_unchanged: bool,
    ) {
        let &mut Pass {
            document,
            stylesheet,
            state,
            clock,
            ..
        } = pass;
        let cascade = stylesheet.cascade_identity(context(document, node, state));
        let custom = crate::css::inherited_custom_properties(state, document, node);
        let parsed = (
            cascade.ptr(),
            custom.map_or(0, |custom| std::ptr::from_ref(custom) as usize),
        );
        let transitions = pass
            .transitions
            .entry(parsed)
            .or_insert_with(|| cascade.transitions(custom))
            .clone();
        let before = kept.map(|kept| cascade.with_cascade(kept.clone()));
        let was_shown = match &last {
            Some(last) => last.shown,
            None => before.as_ref().is_some_and(|before| {
                before
                    .value("display", custom)
                    .is_none_or(|display| !display.eq_ignore_ascii_case("none"))
            }),
        };
        let shown = pass.shows(node, &cascade, &self.transitions)
            || (was_shown
                && transitions.iter().flatten().any(|transition| {
                    transition.lasts()
                        && transition
                            .property
                            .expand()
                            .any(|property| property == AnimatableProperty::Display)
                }));
        pass.shown.insert(node, shown);
        // the same kept cascade under the same custom properties declares the same values
        if let Some(last) = last
            && custom_unchanged
            && !last.inherits
            && last.cascade == cascade
            && last.shown == shown
        {
            return self.keep(pass, node, last);
        }
        let mut settled = MotionNode {
            cascade,
            keys: Vec::new(),
            shown,
            inherits: false,
        };
        let cascade = &settled.cascade;
        let mut animations = pass
            .animations
            .entry(parsed)
            .or_insert_with(|| {
                let mut animations = cascade.animations(custom);
                animations.retain(|animation| stylesheet.has_keyframes(&animation.name));
                animations
            })
            .clone();
        // an element without a box has nothing in motion, and plays from the start once it
        // has one again
        if !animations.is_empty() {
            pass.seen_animations.insert(node);
            if !shown {
                animations.clear();
            }
            update_runs(
                self.animations.entry(node).or_default(),
                animations,
                node,
                clock,
                &mut self.events,
            );
        }
        if shown {
            // one shown for the first time moves only from its @starting-style
            let before = if was_shown {
                before
            } else {
                stylesheet.starting_identity(document, node, state, cascade)
            };
            for transition in transitions.iter().flatten() {
                for property in transition.property.expand() {
                    let own = cascade.value(property.name(), custom);
                    let Some(value) = own.map(std::borrow::Cow::into_owned).or_else(|| {
                        settled.inherits |= property == AnimatableProperty::Color;
                        (property == AnimatableProperty::Color)
                            .then(|| pass.inherited_color(node))
                            .flatten()
                    }) else {
                        continue;
                    };
                    let key = (node, property);
                    // of several entries for a property the last one listed comes first here
                    if !pass.seen.insert(key) {
                        continue;
                    }
                    settled.keys.push(key);
                    let declared = self.declared.insert(key, value.clone());
                    let Some(from) = declared.filter(|_| was_shown).or_else(|| {
                        let before = before.as_ref()?;
                        Some(before.value(property.name(), custom)?.into_owned())
                    }) else {
                        continue;
                    };
                    if from != value {
                        self.change(pass, key, transition, from, value);
                    }
                }
            }
        }
        self.nodes.insert(node, settled);
    }

    // a declared value has changed, which replaces a transition of it from where that stands
    fn change(
        &mut self,
        pass: &mut Pass<'_>,
        key: Moved,
        transition: &Transition,
        from: String,
        to: String,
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
        self.phases.insert(key, phase);
        self.transitions.make_mut().insert(key, begun);
        pass.changed = true;
    }

    fn cancel_transition(&mut self, key: Moved, clock: u64) {
        let Some(active) = self.transitions.make_mut().remove(&key) else {
            return;
        };
        if self.transitions.is_empty() {
            self.transitions = Shared::default();
        }
        if self.phases.remove(&key) != Some(Phase::After) {
            let elapsed = active.clock.local(clock as f64) - active.timing.delay;
            self.events.push(MotionEvent::new(
                key.0,
                "transitioncancel",
                key.1.name(),
                elapsed.clamp(0.0, active.timing.duration),
            ));
        }
    }

    // the starts and ends the clock has passed; a finished transition goes, so the page stops
    // asking for frames
    fn advance_transitions(&mut self, clock: u64) -> bool {
        if self.transitions.is_empty() {
            return false;
        }
        let mut over = Vec::new();
        let mut running: Vec<_> = self.transitions.iter().collect();
        running.sort_by_key(|((node, property), _)| (*node, property.name()));
        for (key, active) in running {
            let phase = active.phase(clock);
            let last = self.phases.insert(*key, phase).unwrap_or(Phase::Before);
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
            }
        }
        if over.is_empty() {
            return false;
        }
        for key in &over {
            self.phases.remove(key);
        }
        self.transitions
            .make_mut()
            .retain(|key, _| !over.contains(key));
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
                        .map(|(name, clock)| (name, clock))
                        .eq(runs.iter().map(|run| (&run.animation.name, &run.clock)))
                })
            });
        if !same {
            self.clocks = Shared::from_value(
                self.animations
                    .iter()
                    .map(|(node, runs)| {
                        let clocks = runs
                            .iter()
                            .map(|run| (run.animation.name.clone(), run.clock))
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

// one look over the elements that can move
struct Pass<'a> {
    document: &'a Document,
    stylesheet: &'a Stylesheet,
    state: &'a StyleState,
    clock: u64,
    seen: BTreeSet<Moved>,
    seen_animations: BTreeSet<NodeId>,
    // whether an element generates a box
    shown: HashMap<NodeId, bool>,
    // the colour an element has, from itself or the nearest ancestor that declares one
    colors: HashMap<NodeId, Option<String>>,
    transitions: Parsed<[Option<Transition>; MAX_TRANSITIONS]>,
    animations: Parsed<Vec<Animation>>,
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
        let displayed = !hidden
            && cascade
                .value("display", custom)
                .is_none_or(|display| !display.eq_ignore_ascii_case("none"));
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

// connected elements whose motion rules or cascade could have changed since `since`, or none
// when selector reach requires a full document walk
fn dirty_nodes(
    document: &Document,
    stylesheet: &Stylesheet,
    since: u64,
) -> Option<(HashSet<NodeId>, Vec<NodeId>)> {
    let written = document.written_since(since);
    if written.is_empty() {
        return Some((HashSet::default(), Vec::new()));
    }
    let mut roots = Vec::with_capacity(written.len());
    let mut reach = stylesheet.selector_reach();
    let has_written_element = written.iter().any(|&node| document.element(node).is_some());
    if reach == SelectorReach::Anywhere && has_written_element {
        let has_roots = stylesheet.has_reach(
            document,
            written
                .iter()
                .copied()
                .filter(|&node| document.element(node).is_some()),
        )?;
        roots.extend(has_roots);
        reach = SelectorReach::Siblings;
    }
    if reach == SelectorReach::Siblings {
        let changes = document.selector_changes_since(since)?;
        for (node, _) in changes.filter(|(_, changed)| stylesheet.reaches_siblings(changed)) {
            let Some(parent) = document.parent(node) else {
                continue;
            };
            if !document.is_connected(parent) {
                continue;
            }
            for &sibling in document.children(parent) {
                if sibling != node {
                    roots.push(sibling);
                }
            }
        }
    }
    roots.extend(written);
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
            for &child in document.children(node).iter().rev() {
                if dirty.insert(child) {
                    stack.push(child);
                }
            }
        }
    }
    Some((dirty, elements))
}
