// which elements the checks of the kept cascades gave other declarations. layout, motion and the
// custom properties each keep what they worked out from them and ask here what to drop, so what a
// change reaches is worked out once and is no more than what came out otherwise

use super::*;

// how much of what is worked out for an element differs with its declarations
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Extent {
    // how its own box is painted
    Paint,
    // and how large that is, where it stands and where its contents go
    Size,
    // and what is in it
    Contents,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Restyled {
    pub(crate) node: NodeId,
    pub(crate) extent: Extent,
    // a custom property is among what differs
    pub(crate) custom: bool,
    // so is the colour that others take from it, or whether they are shown at all
    pub(crate) passes_on: bool,
}

// what the checks since some other one found
#[derive(Clone, Debug, Default)]
pub(crate) struct Restyles {
    // anything can differ
    pub(crate) everything: bool,
    pub(crate) elements: Vec<Restyled>,
    // these and all below them, as they were put where they are or are not compared
    pub(crate) whole: Vec<NodeId>,
    // these can match other rules, and nothing was kept of what they were styled with
    pub(crate) unknown: Vec<NodeId>,
    // keyframes came or went
    pub(crate) keyframes: bool,
    // what elements were styled with before, where that was dropped
    pub(crate) before: HashMap<NodeId, Rc<Cascade>>,
}

impl Restyles {
    pub(super) fn everything() -> Self {
        Self {
            everything: true,
            ..Self::default()
        }
    }

    // whether the boxes of the elements that are shown are where they were, and whether any is
    // painted otherwise
    pub(crate) fn repaint_only(&self, shown: impl Fn(NodeId) -> bool) -> Option<bool> {
        let mut elements = self.elements.iter().filter(|found| shown(found.node));
        let moved = self.everything
            || self.whole.iter().any(|&node| shown(node))
            || (elements.clone()).any(|found| found.extent != Extent::Paint);
        (!moved).then(|| elements.next().is_some())
    }

    fn is_empty(&self) -> bool {
        !self.everything
            && !self.keyframes
            && self.elements.is_empty()
            && self.whole.is_empty()
            && self.unknown.is_empty()
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct RestyleLog {
    // the number of each check that found something, the last ones
    checks: std::collections::VecDeque<(u64, Rc<Restyles>)>,
    // what came before the first of them is not known
    from: u64,
    last: u64,
}

impl RestyleLog {
    pub(super) fn note(&mut self, found: Restyles) {
        const MOST: usize = 512;
        if found.is_empty() {
            return;
        }
        self.last = next_identity();
        if found.everything {
            self.checks.clear();
        } else if self.checks.len() == MOST
            && let Some((gone, _)) = self.checks.pop_front()
        {
            self.from = gone;
        }
        self.checks.push_back((self.last, Rc::new(found)));
    }

    fn since(&self, seen: u64) -> Restyles {
        let mut all = Restyles {
            everything: seen < self.from,
            ..Restyles::default()
        };
        let mut places: HashMap<NodeId, usize> = HashMap::default();
        for (_, found) in self.checks.iter().filter(|(check, _)| *check > seen) {
            all.everything |= found.everything;
            all.keyframes |= found.keyframes;
            all.whole.extend(&found.whole);
            all.unknown.extend(&found.unknown);
            for (&node, before) in &found.before {
                all.before.entry(node).or_insert_with(|| before.clone());
            }
            for &restyled in &found.elements {
                let at = *places.entry(restyled.node).or_insert_with(|| {
                    all.elements.push(restyled);
                    all.elements.len() - 1
                });
                let known = &mut all.elements[at];
                known.extent = known.extent.max(restyled.extent);
                known.custom |= restyled.custom;
                known.passes_on |= restyled.passes_on;
            }
        }
        all
    }
}

// what a check took from the kept cascades, to be compared with what replaces it
#[derive(Default)]
pub(super) struct Dropped {
    pub(super) found: Restyles,
    pub(super) cascades: Vec<((NodeId, u32), KeptCascade)>,
    // the elements among those with nothing kept for ::before or ::after, each with that one,
    // which are asked for only where a rule may give them content
    pub(super) plain: Vec<(NodeId, PseudoElement)>,
}

impl Dropped {
    pub(super) fn everything(&mut self, cascades: &mut Cascades) {
        self.found.everything = true;
        let shadows = std::mem::take(&mut cascades.shadows);
        let kept = cascades.entries.drain().chain(shadows.entries);
        for ((node, pseudo), (_, cascade)) in self.cascades.drain(..).chain(kept) {
            if pseudo == pseudo_cache_key(None) {
                self.found.before.insert(node, cascade);
            }
        }
        cascades.sized_by_containers.clear();
        cascades.seen_pseudos.clear();
        cascades.has_answers.clear();
    }
}

// what the declarations of an element that differ change, if any do
fn restyled(node: NodeId, old: &Cascade, new: &Cascade) -> Option<Restyled> {
    // the user agent's own rules leave a control its native look, and an important one stands
    // against an animation
    let tier = |rank: Specificity| {
        let user_agent = rank < Specificity(1 << LAYER_SHIFT, 0, 0);
        (rank.is_important(), user_agent)
    };
    let gone = old.keys().filter(|property| !new.contains_key(*property));
    let differs = |(property, (rank, _, value)): &(&String, &(Specificity, usize, String))| {
        old.get(*property)
            .is_none_or(|(old_rank, _, old)| old != value || tier(*old_rank) != tier(*rank))
    };
    let came = new.iter().filter(differs).map(|(property, _)| property);
    let mut found: Option<Restyled> = None;
    for property in gone.chain(came) {
        let extent = match property.as_str() {
            "box-shadow" => Extent::Paint,
            name if name.starts_with("background") || name.starts_with("outline") => Extent::Paint,
            "width" | "height" | "min-width" | "min-height" | "max-width" | "max-height" => {
                Extent::Size
            }
            // where the contents go, each of which is laid out for the place it gets
            "gap" | "row-gap" | "column-gap" => Extent::Size,
            name if ["margin", "padding", "grid-"]
                .iter()
                .any(|part| name.starts_with(part)) =>
            {
                Extent::Size
            }
            _ => Extent::Contents,
        };
        let found = found.get_or_insert(Restyled {
            node,
            extent,
            custom: false,
            passes_on: false,
        });
        found.extent = found.extent.max(extent);
        found.custom |= property.starts_with("--");
        found.passes_on |= matches!(property.as_str(), "color" | "display" | "all");
    }
    // a longhand and a shorthand can say what they said and overrule each other the other way
    if found.is_none_or(|found| found.extent < Extent::Contents) && reordered(old, new) {
        return Some(Restyled {
            node,
            extent: Extent::Contents,
            custom: found.is_some_and(|found| found.custom),
            passes_on: true,
        });
    }
    found
}

fn reordered(old: &Cascade, new: &Cascade) -> bool {
    fn ranked<'a>(cascade: &'a Cascade, other: &Cascade) -> Vec<&'a str> {
        let both = cascade
            .iter()
            .filter(|(property, _)| other.contains_key(*property));
        let mut ranked: Vec<_> = both
            .map(|(property, (rank, order, _))| (*rank, *order, property.as_str()))
            .collect();
        ranked.sort_unstable();
        ranked.into_iter().map(|(.., property)| property).collect()
    }
    ranked(old, new) != ranked(new, old)
}

impl Stylesheet {
    // looks once in a style pass at what the document and the state changed for the cascades kept,
    // and says the number of the last check that found something
    pub(crate) fn check_styles(&self, document: &Document, state: &StyleState) -> u64 {
        let pass = STYLE_PASS.with(std::cell::Cell::get);
        if self.cascades.borrow().pass != pass {
            let mut cascades = self.cascades.take();
            let mut dropped = Dropped::default();
            self.check_cascades(&mut cascades, &mut dropped, document, state, pass);
            let seen_pseudos = cascades.seen_pseudos.clone();
            self.cascades.replace(cascades);
            let found = self.compare(dropped, &seen_pseudos, document, state);
            self.cascades.borrow_mut().log.note(found);
        }
        self.cascades.borrow().log.last
    }

    pub(crate) fn last_check(&self) -> u64 {
        self.cascades.borrow().log.last
    }

    // what the checks after the one of that number found
    pub(crate) fn restyled_since(&self, seen: u64) -> Restyles {
        self.cascades.borrow().log.since(seen)
    }

    fn compare(
        &self,
        dropped: Dropped,
        seen_pseudos: &[PseudoElement],
        document: &Document,
        state: &StyleState,
    ) -> Restyles {
        let Dropped {
            mut found,
            cascades,
            plain,
        } = dropped;
        let whole: crate::hashing::HashSet<NodeId> = found.whole.iter().copied().collect();
        let told = |node: NodeId| {
            !whole.is_empty()
                && (whole.contains(&node)
                    || document
                        .composed_ancestors(node)
                        .any(|above| whole.contains(&above)))
        };
        for ((node, pseudo_key), (_, old)) in cascades {
            crate::host::between::pause();
            if pseudo_key == pseudo_cache_key(None) {
                found.before.insert(node, old.clone());
            }
            if !document.is_connected(node) || told(node) {
                continue;
            }
            let pseudo = match pseudo_key == pseudo_cache_key(None) {
                true => None,
                false => {
                    let known = |pseudo: &&PseudoElement| pseudo.packed_key() == pseudo_key;
                    let Some(&pseudo) = seen_pseudos.iter().find(known) else {
                        continue;
                    };
                    Some(pseudo)
                }
            };
            let new = self.keep_cascade(document, node, pseudo, state);
            if Rc::ptr_eq(&old, &new) {
                continue;
            }
            if let Some(mut differs) = restyled(node, &old, &new) {
                if pseudo.is_some() {
                    // a box made for it is among the contents
                    differs.extent = Extent::Contents;
                }
                found.elements.push(differs);
            }
        }
        if found.keyframes {
            // the same declarations now play others
            let cascades = self.cascades.borrow();
            let kept = cascades.entries.iter().chain(&cascades.shadows.entries);
            let plays = |cascade: &Cascade| {
                cascade.contains_key("animation") || cascade.contains_key("animation-name")
            };
            let playing = kept.filter(|(_, (_, cascade))| plays(cascade));
            found
                .elements
                .extend(playing.map(|(&(node, _), _)| Restyled {
                    node,
                    extent: Extent::Contents,
                    custom: false,
                    passes_on: false,
                }));
        }
        for (node, pseudo) in plain {
            crate::host::between::pause();
            if document.is_connected(node)
                && !told(node)
                && self.may_generate(document, node, pseudo, state)
            {
                found.elements.push(Restyled {
                    node,
                    extent: Extent::Contents,
                    custom: false,
                    passes_on: false,
                });
            }
        }
        found
    }
}
