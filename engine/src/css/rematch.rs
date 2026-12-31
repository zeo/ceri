// which elements a change can give other rules. the rules of an element hang on the element, on
// what stands above and beside it and on what its :has() finds, and not on what it inherits, so a
// change high in the page often reaches a few elements where the look of all below may differ

use super::*;

// what an element has to be for a rule to style it, by the plain parts of the last compound and of
// those the element has to be in below another one
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(super) struct Styled {
    fit: Fit,
    within: Vec<Fit>,
    asked: AskedAbove,
}

impl Styled {
    // from the first compound that asks something of an element below the other one
    pub(super) fn after(parts: &[SelectorPart], first: usize) -> Self {
        let within: Vec<Fit> = (first + 1..parts.len())
            .filter(|&at| !parts[at].is_beside())
            .map(|at| Fit::of(&parts[at - 1].compound))
            .filter(|fit| *fit != Fit::default())
            .collect();
        Self {
            fit: (parts.last())
                .map(|last| Fit::of(&last.compound))
                .unwrap_or_default(),
            asked: AskedAbove::of_fits(&within),
            within,
        }
    }

    // where one of those it is in changed itself, that finds the element
    fn could_be(
        &self,
        document: &Document,
        node: NodeId,
        element: &Element,
        changed: Option<&Vec<&String>>,
    ) -> bool {
        let is_in = |fit: &Fit| {
            let mut above = (document.ancestors(node)).filter_map(|node| document.element(node));
            above.any(|element| fit.fits(element))
        };
        self.fit.could_fit(element, changed)
            && (self.within.is_empty()
                || self.asked.may_be_in(&names_above(document, node))
                    && self.within.iter().all(is_in))
    }
}

// whom a compound styles once it comes to match an element or no longer does
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum Subject {
    // the element it matches
    Itself,
    // these below the element
    Below(Styled),
    // or among its later siblings and below those
    Beside(Styled),
    // the element or anything below it, where that is not worked out
    #[default]
    Any,
}

impl Subject {
    pub(super) fn of(parts: &[SelectorPart], index: usize) -> Self {
        match parts.get(index + 1) {
            Some(next) if next.is_beside() => Self::Beside(Styled::after(parts, index + 1)),
            Some(_) => Self::Below(Styled::after(parts, index + 1)),
            None => Self::Itself,
        }
    }

    // the same for a part of a selector inside a functional pseudo-class, by what the compound
    // with that fits and whom it styles
    pub(super) fn within(fit: &Fit, outer: &Self, parts: &[SelectorPart], index: usize) -> Self {
        let Some(next) = parts.get(index + 1) else {
            return outer.clone();
        };
        let styled = match outer {
            Self::Itself => Styled {
                fit: fit.clone(),
                ..Styled::default()
            },
            Self::Below(styled) | Self::Beside(styled) => styled.clone(),
            Self::Any => return Self::Any,
        };
        match next.is_beside() {
            true => Self::Beside(styled),
            false => Self::Below(styled),
        }
    }
}

// the elements to match against the rules again
#[derive(Debug, Default)]
pub(super) struct Rematched {
    pub(super) alone: Vec<NodeId>,
    // each with everything below it
    pub(super) whole: Vec<NodeId>,
}

type Looked<'a> = crate::hashing::HashSet<&'a Styled>;

#[derive(Default)]
struct Gathered<'a> {
    alone: crate::hashing::HashSet<NodeId>,
    whole: Vec<NodeId>,
    // what is looked for below an element, and among its later siblings and below those
    below: HashMap<NodeId, Looked<'a>>,
    beside: HashMap<NodeId, Looked<'a>>,
}

// what is looked for at some place, from the innermost element that asks to the outermost
struct Active<'a> {
    fits: Rc<Fits<'a>>,
    outer: Option<Rc<Active<'a>>>,
}

impl<'a> Active<'a> {
    fn with(fits: &Rc<Fits<'a>>, outer: Option<Rc<Self>>) -> Option<Rc<Self>> {
        let fits = fits.clone();
        Some(Rc::new(Self { fits, outer }))
    }
}

impl<'a> Gathered<'a> {
    fn add(&mut self, node: NodeId, subject: &'a Subject) {
        match subject {
            Subject::Itself => {
                self.alone.insert(node);
            }
            Subject::Below(styled) => {
                self.below.entry(node).or_default().insert(styled);
            }
            Subject::Beside(styled) => {
                self.beside.entry(node).or_default().insert(styled);
            }
            Subject::Any => self.whole.push(node),
        }
    }

    // looks at each element once, for all that is looked for above and before it
    fn finish(self, document: &Document, changed: &ChangedKeys<'_>) -> Rematched {
        let Self {
            mut alone,
            whole,
            below,
            beside,
        } = self;
        let fits = |looked: HashMap<NodeId, Looked<'a>>| -> HashMap<NodeId, Rc<Fits<'a>>> {
            let looked = looked.into_iter();
            looked
                .map(|(node, styled)| (node, Rc::new(Fits::of(styled))))
                .collect()
        };
        let (below, beside) = (fits(below), fits(beside));
        let parents = beside.keys().filter_map(|&node| document.parent(node));
        let starts = below.keys().copied().chain(parents);
        let starts: crate::hashing::HashSet<NodeId> = starts.collect();
        let inside = |node: NodeId| (document.ancestors(node)).any(|above| starts.contains(&above));
        let outermost = starts.iter().copied().filter(|&node| !inside(node));
        let mut pending: Vec<_> = outermost.map(|node| (node, None)).collect();
        while let Some((node, mut active)) = pending.pop() {
            if let Some(fits) = below.get(&node) {
                active = Active::with(fits, active);
            }
            for child in document.element_children(node) {
                if let Some(element) = document.element(child) {
                    let changed = changed.get(&child);
                    let mut asked =
                        std::iter::successors(active.as_ref(), |now| now.outer.as_ref());
                    if asked.any(|now| now.fits.could_be(document, child, element, changed)) {
                        alone.insert(child);
                    }
                }
                pending.push((child, active.clone()));
                if let Some(fits) = beside.get(&child) {
                    active = Active::with(fits, active);
                }
            }
        }
        Rematched {
            alone: alone.into_iter().collect(),
            whole,
        }
    }
}

// much that is looked for, found by a class of the element
struct Fits<'a> {
    all: Vec<&'a Styled>,
    by_class: HashMap<&'a str, Vec<&'a Styled>>,
    without_class: Vec<&'a Styled>,
}

impl<'a> Fits<'a> {
    fn of(styled: impl IntoIterator<Item = &'a Styled>) -> Self {
        let all: Vec<&Styled> = styled.into_iter().collect();
        let mut by_class: HashMap<&str, Vec<&Styled>> = HashMap::default();
        let mut without_class = Vec::new();
        for &styled in &all {
            match styled.fit.classes.first() {
                Some(class) => by_class.entry(class).or_default().push(styled),
                None => without_class.push(styled),
            }
        }
        Self {
            all,
            by_class,
            without_class,
        }
    }

    fn could_be(
        &self,
        document: &Document,
        node: NodeId,
        element: &Element,
        changed: Option<&Vec<&String>>,
    ) -> bool {
        let any = |styled: &[&Styled]| {
            let mut styled = styled.iter();
            styled.any(|styled| styled.could_be(document, node, element, changed))
        };
        if changed.is_some() {
            return any(&self.all);
        }
        let of_class = |class| self.by_class.get(class).is_some_and(|found| any(found));
        any(&self.without_class) || element.classes().any(of_class)
    }
}

impl Cascades {
    pub(super) fn drop_rematched(
        &mut self,
        rematched: Rematched,
        document: &Document,
        dropped: &mut Dropped,
    ) {
        const FEW: usize = 4096;
        let (entries, shadows) = (&mut self.entries, &mut self.shadows.entries);
        let seen_pseudos = &self.seen_pseudos;
        let mut take = |node: NodeId, taken: &mut dyn FnMut((NodeId, u32), KeptCascade)| {
            let pseudos = seen_pseudos.iter().map(|pseudo| pseudo.packed_key());
            for key in std::iter::once(pseudo_cache_key(None)).chain(pseudos) {
                let key = (node, key);
                let kept = entries.remove(&key).or_else(|| shadows.remove(&key));
                if let Some(kept) = kept {
                    taken(key, kept);
                }
            }
        };
        let cascades = &mut dropped.cascades;
        let boxes = [PseudoElement::Before, PseudoElement::After].map(PseudoElement::packed_key);
        for &node in &rematched.alone {
            let (mut known, mut generated) = (false, false);
            take(node, &mut |key, kept| {
                match key.1 == pseudo_cache_key(None) {
                    true => known = true,
                    false => generated |= boxes.contains(&key.1),
                }
                cascades.push((key, kept));
            });
            if !known {
                dropped.found.unknown.push(node);
            } else if !generated {
                dropped.plain.push(node);
            }
            // what a selector asks of a host can style the parts its tree exposes
            if let Some(root) = document.shadow_root(node) {
                document.walk_subtree(root, |inner| {
                    take(inner, &mut |key, kept| cascades.push((key, kept)));
                    true
                });
            }
        }
        let before = &mut dropped.found.before;
        let mut visited = crate::hashing::HashSet::default();
        for &root in &rematched.whole {
            document.walk_subtree(root, |node| {
                let new = visited.insert(node);
                if new {
                    take(node, &mut |(node, pseudo), (_, cascade)| {
                        if pseudo == pseudo_cache_key(None) {
                            before.insert(node, cascade);
                        }
                    });
                }
                new
            });
        }
        dropped.found.whole.extend(rematched.whole);
        if self.entries.len() > self.roomy.max(FEW) {
            (self.entries).retain(|&(node, _), _| document.is_connected(node));
            self.roomy = self.entries.len() * 2;
        }
    }
}

// the writes that the answers of :has() are asked for again
#[derive(Clone, Copy)]
pub(super) struct Asked<'a> {
    pub(super) written: &'a [NodeId],
    pub(super) since: Option<u64>,
    // only those that read one of these keys
    pub(super) about: Option<&'a Changed>,
}

impl Stylesheet {
    // the elements that writes since the stamp may have given other rules, or none where that can
    // be any
    pub(super) fn rematched_since(
        &self,
        document: &Document,
        written: &crate::dom::Written,
        since: u64,
        answers: &mut HasAnswers,
        state: &StyleState,
    ) -> Option<Rematched> {
        let replaced = document.replaced_since(since);
        // what was put into the tree since is matched whatever was done to it then
        let changes = document
            .selector_changes_since(since)?
            .filter(|&(node, _)| document.stands_since(node, since))
            .collect::<Vec<_>>();
        let mut changed = ChangedKeys::default();
        for &(node, keys) in &changes {
            changed.entry(node).or_default().extend(keys);
        }
        // text and the style attribute are written with no change noted, so where a selector
        // reads them a written text node stands for its parent
        let mut subjects = self.unversioned_subjects(document, &written.nodes, since);
        with_user_agent_sheet(|ua| {
            let mut gathered = Gathered::default();
            gathered.alone.extend(replaced.own);
            gathered.whole = replaced.placed;
            match self.unversioned_descendants() {
                true => gathered.whole.extend(&subjects),
                false => gathered.alone.extend(&subjects),
            }
            let beside = SiblingWrites {
                changes: changes.iter().copied(),
                subjects: &subjects,
                relisted: &replaced.relisted,
                since,
            };
            self.rematch_siblings(ua, document, beside, &mut gathered);
            self.rematch_by_keys(ua, document, &changed, &mut gathered);
            let key = [VALID_KEY.to_string()];
            if self.reads_marks()[2] {
                let valid = revalidated_by_writes(document, written);
                self.rematch_marked(ua, document, &valid, &key, &mut gathered);
            }
            if self.selector_reach() == SelectorReach::Anywhere {
                subjects.extend(written.all());
                let asked = Asked {
                    written: &subjects,
                    since: Some(since),
                    about: None,
                };
                let answers = Some((answers, state));
                self.rematch_by_has(ua, document, asked, answers, &mut gathered)?;
            }
            Some(gathered.finish(document, &changed))
        })
    }

    // the same for what was done to controls and custom elements
    pub(super) fn rematched_by_marks(
        &self,
        document: &Document,
        last: &Marks,
        next: &Marks,
        answers: &mut HasAnswers,
        state: &StyleState,
    ) -> Option<Rematched> {
        let asked = self.reads_marks();
        let moved = MARK_KEYS.into_iter().zip(next.moved(last, document));
        let moved = moved.zip(asked).filter(|(_, asked)| *asked);
        self.rematched_by_state(document, moved.map(|(moved, _)| moved), answers, state)
    }

    // the same for the pointer going from over one chain of elements to over another
    pub(super) fn rematched_by_hover(
        &self,
        document: &Document,
        left: &[NodeId],
        entered: &[NodeId],
        answers: &mut HasAnswers,
        state: &StyleState,
    ) -> Option<Rematched> {
        let gone = left.iter().filter(|node| !entered.contains(node));
        let come = entered.iter().filter(|node| !left.contains(node));
        let moved = [(HOVER_KEY, gone.chain(come).copied().collect())];
        self.rematched_by_state(document, moved.into_iter(), answers, state)
    }

    fn rematched_by_state(
        &self,
        document: &Document,
        moved: impl Iterator<Item = (&'static str, Vec<NodeId>)>,
        answers: &mut HasAnswers,
        state: &StyleState,
    ) -> Option<Rematched> {
        let keyed = moved
            .map(|(key, nodes)| {
                let elements = nodes.into_iter().filter(|&node| document.is_element(node));
                ([key.to_string()], elements.collect::<BTreeSet<_>>())
            })
            .filter(|(_, nodes)| !nodes.is_empty())
            .collect::<Vec<_>>();
        if keyed.is_empty() {
            return Some(Rematched::default());
        }
        let keys = Changed::of(keyed.iter().flat_map(|(key, _)| key));
        let nodes = keyed.iter().flat_map(|(_, nodes)| nodes).copied();
        let nodes = nodes.collect::<Vec<_>>();
        with_user_agent_sheet(|ua| {
            let mut gathered = Gathered::default();
            for (key, nodes) in &keyed {
                self.rematch_marked(ua, document, nodes, key, &mut gathered);
            }
            // the sheets of shadow trees ask of the elements in the tree, of its host and of what
            // is slotted in it
            if (self.shadow_sheets.borrow().values()).any(|sheet| sheet.asks_for(&keyed, &keys)) {
                for &node in &nodes {
                    let around = [Some(node), document.parent(node)];
                    let holders = document
                        .composed_ancestors(node)
                        .chain(around.into_iter().flatten());
                    let hosts = holders.filter(|&node| document.hosts_shadow(node));
                    gathered.whole.extend(hosts);
                }
            }
            let asks = |anchor: &HasAnchor| anchor.keys.overlap(&keys);
            if self.has_anchors()?.chain(ua.has_anchors()?).any(asks) {
                answers.forget_removed(document);
                let asked = Asked {
                    written: &nodes,
                    since: None,
                    about: Some(&keys),
                };
                let answers = Some((answers, state));
                self.rematch_by_has(ua, document, asked, answers, &mut gathered)?;
            }
            Some(gathered.finish(document, &ChangedKeys::default()))
        })
    }

    fn asks_for(&self, keyed: &[([String; 1], BTreeSet<NodeId>)], keys: &Changed) -> bool {
        let used = |(key, _): &([String; 1], _)| self.key_uses(&key[0]).next().is_some();
        keyed.iter().any(used)
            || self.sibling_uses().any(|used| used.keys.overlap(keys))
            || (self.has_anchors().into_iter().flatten()).any(|anchor| anchor.keys.overlap(keys))
    }

    // what writes since the stamp in shadow trees and around them can have given other rules, by
    // the trees' own sheets
    pub(super) fn rematched_by_shadow_sheets(
        &self,
        document: &Document,
        written: &crate::dom::Written,
        since: u64,
    ) -> Option<Rematched> {
        let mut found = Rematched::default();
        if !document.has_shadow_roots() || written.is_empty() {
            return Some(found);
        }
        if (self.shadow_sheets.borrow().values()).any(|sheet| {
            sheet.asks_around_host == Around::Anything || sheet.has_style_container_queries
        }) {
            return None;
        }
        let mut trees: HashMap<NodeId, crate::dom::Written> = HashMap::default();
        for (nodes, part) in [
            (&written.nodes, 0),
            (&written.relisted, 1),
            (&written.attributed, 2),
        ] {
            for &node in nodes {
                let root = document.tree_root(node);
                if document.shadow_host(root).is_some() {
                    let tree = trees.entry(root).or_default();
                    match part {
                        0 => tree.nodes.push(node),
                        1 => tree.relisted.push(node),
                        _ => tree.attributed.push(node),
                    }
                }
            }
        }
        let mut changes: HashMap<NodeId, Vec<SelectorChange<'_>>> = HashMap::default();
        for change in document.selector_changes_since(since)? {
            let root = document.tree_root(change.0);
            changes.entry(root).or_default().push(change);
        }
        for (root, written) in trees {
            let Some((host, _)) = document.shadow_host(root) else {
                continue;
            };
            if self.shadow_sheet_moved_since(document, root, since) {
                found.whole.push(host);
                continue;
            }
            let Some(sheet) = self.shadow_sheet(document, root) else {
                found.whole.extend(written.nodes);
                continue;
            };
            let changes = changes.get(&root).map_or(&[][..], Vec::as_slice);
            match sheet.rematched_in_tree(document, &written, changes, since) {
                Some(reached) => {
                    found.alone.extend(reached.alone);
                    found.whole.extend(reached.whole);
                }
                None => found.whole.push(host),
            }
            if !sheet.slotted_selectors.is_empty() {
                found.whole.extend(shown_in_slots(document, host));
            }
        }
        // the hosts beside a child that came or went, whose sheets may ask for their places
        for host in (written.relisted.iter()).flat_map(|&parent| document.element_children(parent))
        {
            let sheet = document
                .shadow_root(host)
                .and_then(|root| self.shadow_sheet(document, root));
            if sheet.is_some_and(|sheet| sheet.asks_around_host >= Around::Place) {
                found.whole.push(host);
            }
        }
        // a tree's sheet also styles its host and what its slots show, by their own attributes
        let reads = |root: NodeId, slotted: bool, keys: &[String]| {
            self.shadow_sheet(document, root).is_some_and(|sheet| {
                (!slotted || !sheet.slotted_selectors.is_empty())
                    && keys.iter().any(|key| sheet.key_uses(key).next().is_some())
            })
        };
        for &(node, keys) in changes.values().flatten() {
            let mut slots =
                std::iter::successors(document.assigned_slot(node), |&s| document.assigned_slot(s));
            if (document.shadow_root(node)).is_some_and(|root| reads(root, false, keys))
                || slots.any(|slot| reads(document.tree_root(slot), true, keys))
            {
                found.whole.push(node);
            }
        }
        Some(found)
    }

    // the same through this sheet, for writes in the one tree it styles
    fn rematched_in_tree(
        &self,
        document: &Document,
        written: &crate::dom::Written,
        changes: &[SelectorChange<'_>],
        since: u64,
    ) -> Option<Rematched> {
        let none = Self::default();
        let mut subjects = self.unversioned_subjects(document, &written.nodes, since);
        let mut changed = ChangedKeys::default();
        for &(node, keys) in changes {
            changed.entry(node).or_default().extend(keys);
        }
        let mut gathered = Gathered::default();
        gathered.whole.extend(&written.nodes);
        gathered.whole.extend(&subjects);
        let beside = SiblingWrites {
            changes: changes.iter().copied(),
            subjects: &subjects,
            relisted: &written.relisted,
            since,
        };
        self.rematch_siblings(&none, document, beside, &mut gathered);
        self.rematch_by_keys(&none, document, &changed, &mut gathered);
        if self.reads_marks[2] {
            let valid = revalidated_by_writes(document, written);
            let key = [VALID_KEY.to_string()];
            self.rematch_marked(&none, document, &valid, &key, &mut gathered);
        }
        if self.reach == SelectorReach::Anywhere {
            subjects.extend(written.all());
            let asked = Asked {
                written: &subjects,
                since: Some(since),
                about: None,
            };
            self.rematch_by_has(&none, document, asked, None, &mut gathered)?;
        }
        Some(gathered.finish(document, &changed))
    }

    fn rematch_marked<'a>(
        &'a self,
        ua: &'a Self,
        document: &Document,
        nodes: &BTreeSet<NodeId>,
        key: &[String; 1],
        gathered: &mut Gathered<'a>,
    ) {
        let beside = SiblingWrites {
            changes: nodes.iter().map(|&node| (node, &key[..])),
            subjects: &[],
            relisted: &[],
            since: 0,
        };
        self.rematch_siblings(ua, document, beside, gathered);
        let changed = nodes.iter().map(|&node| (node, vec![&key[0]])).collect();
        self.rematch_by_keys(ua, document, &changed, gathered);
    }

    fn rematch_siblings<'a, 'b>(
        &'a self,
        ua: &'a Self,
        document: &Document,
        written: SiblingWrites<'_, impl Iterator<Item = (NodeId, &'b [String])>>,
        gathered: &mut Gathered<'a>,
    ) {
        self.each_restyled_sibling(ua, document, written, |node, used| {
            if !used.in_has {
                gathered.add(node, &used.subject);
            }
            std::ops::ControlFlow::Continue(())
        });
    }

    fn rematch_by_keys<'a>(
        &'a self,
        ua: &'a Self,
        document: &Document,
        changed: &ChangedKeys<'_>,
        gathered: &mut Gathered<'a>,
    ) {
        for (&node, keys) in changed {
            // what a selector asks of a host can style what the tree it hosts exposes
            let own = match document.hosts_shadow(node) {
                true => &Subject::Any,
                false => &Subject::Itself,
            };
            let asks = |asker: &Asker| asker.asks(document, node, changed);
            for used in (keys.iter()).flat_map(|key| self.key_uses(key).chain(ua.key_uses(key))) {
                if used.whole {
                    gathered.add(node, &Subject::Any);
                    continue;
                }
                if (used.own.iter().chain(&used.sized).chain(&used.painted)).any(asks) {
                    gathered.add(node, own);
                }
                for (styled, _) in used
                    .styled_below
                    .iter()
                    .filter(|(_, by)| by.iter().any(asks))
                {
                    gathered.below.entry(node).or_default().insert(styled);
                }
            }
        }
    }

    fn rematch_by_has<'a>(
        &'a self,
        ua: &'a Self,
        document: &Document,
        asked: Asked<'_>,
        answers: Option<(&mut HasAnswers, &StyleState)>,
        gathered: &mut Gathered<'a>,
    ) -> Option<()> {
        self.each_has_reached(ua, document, asked, answers, |node, anchor| {
            match anchor.effect {
                HasEffect::ParentSubtree => anchor.effect.reached(document, node, |node| {
                    gathered.add(node, &Subject::Any);
                }),
                _ => gathered.add(node, &anchor.subject),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::css::random_pages::{BOXES, Dice, STYLES, on_a_fresh_page, page};
    use crate::layout::Size;
    use crate::navigation::Browser;

    fn compound(dice: &mut Dice, depth: usize) -> String {
        let mut found = dice
            .pick(&["", "", "div", "i", "span", "section", "input"])
            .to_string();
        found += dice.pick(&["", "", ".a", ".b", ".c", ".d", ".a.b", ".b.c"]);
        found += dice.pick(&[
            "",
            "",
            "",
            "",
            "[data-x]",
            "[data-x=one]",
            "[class^=a]",
            "[class*=b]",
            "[style*=top]",
        ]);
        if dice.below(2) == 0 {
            let simple = [
                ":first-child",
                ":last-child",
                ":only-child",
                ":nth-child(2n)",
                ":nth-child(2)",
                ":nth-last-child(2)",
                ":first-of-type",
                ":last-of-type",
                ":nth-of-type(2)",
                ":empty",
                ":hover",
                ":focus",
                ":focus-within",
                ":checked",
            ];
            let asked = dice.below(simple.len() + 9);
            found += &match asked.checked_sub(simple.len()) {
                None => simple[asked].to_string(),
                Some(_) if depth > 1 => ":not(:first-child)".to_string(),
                Some(0) => format!(":is({}, {})", selector(dice, 2), selector(dice, 2)),
                Some(1) => format!(":where({})", selector(dice, 2)),
                Some(2) => format!(":nth-child(2 of {})", selector(dice, 2)),
                Some(3) => format!(":has({})", selector(dice, 2)),
                Some(4) => format!(":has(> {})", selector(dice, 2)),
                Some(5) => format!(":has(+ {})", selector(dice, 2)),
                Some(6) => format!(":has(~ {})", selector(dice, 2)),
                Some(_) => format!(":not({})", selector(dice, 2)),
            };
        }
        if found.is_empty() {
            found.push('*');
        }
        found
    }

    fn selector(dice: &mut Dice, depth: usize) -> String {
        let mut found = compound(dice, depth);
        for _ in 0..dice.below(3) {
            found += dice.pick(&[" ", " ", " > ", " + ", " ~ "]);
            found += &compound(dice, depth);
        }
        found
    }

    fn sheet(dice: &mut Dice, rules: usize) -> String {
        let rule = |n: usize| {
            let part = dice.pick(&["", "", "", "", "::before", "::after"]);
            let subject = selector(dice, 0);
            let declared = match dice.below(7) {
                // a box that moves from under the pointer looks as it did before that
                _ if subject.contains(":hover") => format!("color: rgb({n}, 0, 0)"),
                0 => format!("color: rgb({n}, 0, 0)"),
                1 => format!("top: {n}px"),
                2 => format!("margin-left: {n}px"),
                3 => format!("width: {n}px"),
                4 => format!("--gap: {n}px"),
                5 => "margin-top: var(--gap)".to_string(),
                _ => format!("content: '{n}'"),
            };
            format!("{subject}{part} {{ {declared} }}")
        };
        (1..=rules).map(rule).collect::<Vec<_>>().join("\n")
    }

    fn markup(dice: &mut Dice, most: usize) -> String {
        let attributes = format!(
            "{}{}{}",
            dice.pick(&[
                "",
                " class=a",
                " class=b",
                " class='a b'",
                " class='c d'",
                " class=b"
            ]),
            dice.pick(&["", "", " data-x=one", " data-x=two"]),
            dice.pick(&["", "", "", " style='top: 1px'"]),
        );
        if dice.below(8) == 0 {
            return format!("<input type=checkbox{attributes}>");
        }
        let name = dice.pick(&["div", "div", "i", "span", "section"]);
        let inside: String = match dice.below(4) {
            0 => String::new(),
            1 => "text".to_string(),
            _ => (0..dice.below(most + 1))
                .map(|_| markup(dice, most / 2))
                .collect(),
        };
        format!("<{name} tabindex=0{attributes}>{inside}</{name}>")
    }

    // a script that writes to the page, given its elements
    fn write(dice: &mut Dice) -> String {
        let (some, other) = (dice.below(1 << 20), dice.below(1 << 20));
        let class = dice.pick(&["a", "b", "c", "d", "a b", "b c", ""]);
        match dice.below(14) {
            0..3 => format!("pick({some}).className = '{class}'"),
            3 => format!(
                "pick({some}).classList.toggle('{}')",
                dice.pick(&["a", "b", "c"])
            ),
            4 => format!("pick({some}).toggleAttribute('data-x')"),
            5 => format!("pick({some}).dataset.x = '{}'", dice.pick(&["one", "two"])),
            6 => format!(
                "pick({some}).style.top = '{}'",
                dice.pick(&["", "1px", "2px"])
            ),
            7 | 8 => {
                let new = markup(dice, 2);
                format!(
                    "pick({some}).insertAdjacentHTML('{}', `{new}`)",
                    dice.pick(&["beforebegin", "afterend"])
                )
            }
            9 => format!(
                "{{ const node = pick({some}); if (all().length > 6 && node.parentNode.children[1]) node.remove() }}"
            ),
            10 => format!(
                "{{ const [a, b] = [pick({some}), pick({other})]; if (!a.contains(b)) b.before(a) }}"
            ),
            // what a control holds is not written out with it
            11 => format!(
                "{{ const node = pick({some}); if (!('checked' in node)) node.textContent = '{}' }}",
                dice.pick(&["", "x"])
            ),
            12 => format!("pick({some}).focus()"),
            _ => "for (const box of all()) if ('checked' in box) box.checked = !box.checked"
                .to_string(),
        }
    }

    const SETUP: &str = "globalThis.all = () => document.querySelectorAll('main *');
        globalThis.pick = (n) => all()[n % all().length];
        globalThis.inputs = () => Array.from(all()).filter((node) => 'checked' in node);";

    #[test]
    fn pages_written_to_look_like_ones_that_were_so_from_the_start() {
        let viewport = Size {
            width: 600.0,
            height: 400.0,
        };
        for seed in 1..=6 {
            let mut dice = Dice(0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(seed));
            let css = sheet(&mut dice, 30);
            let body: String = (0..4).map(|_| markup(&mut dice, 4)).collect();
            let page_of = |body: &str| format!("<style>{css}</style><main>{body}</main>");
            let mut live = page(&page_of(&body));
            live.evaluate_script(SETUP).unwrap();
            let mut done = Vec::new();
            for _ in 0..40 {
                done.push(write(&mut dice));
                live.evaluate_script(done.last().unwrap()).unwrap();
                // writes can follow each other with nothing, styles or boxes read in between
                match dice.below(5) {
                    0 | 1 => continue,
                    2 => {
                        live.evaluate_script("getComputedStyle(all()[0]).color")
                            .unwrap();
                        continue;
                    }
                    3 => {
                        live.evaluate_script("all()[0].offsetWidth").unwrap();
                        continue;
                    }
                    _ => {}
                }
                let (x, y) = (dice.below(200) as f32, dice.below(200) as f32);
                let look = move |page: &mut Browser| {
                    page.dispatch_at(viewport, x, y, "pointermove").unwrap();
                    let looks = [BOXES, STYLES];
                    looks
                        .map(|look| page.evaluate_script(look).unwrap())
                        .join("\n")
                };
                let known = live
                    .evaluate_script(
                        "JSON.stringify([document.querySelector('main').innerHTML,
                            Array.from(all()).indexOf(document.activeElement),
                            inputs().map((box) => box.checked)])",
                    )
                    .unwrap();
                let body = live
                    .evaluate_script("document.querySelector('main').innerHTML")
                    .unwrap();
                let seen = look(&mut live);
                let state = known.clone();
                let fresh = on_a_fresh_page(page_of(&body), move |page| {
                    page.evaluate_script(SETUP).unwrap();
                    page.evaluate_script(&format!(
                        "{{ const [, focused, checked] = {state};
                            inputs().forEach((box, n) => box.checked = checked[n]);
                            if (focused >= 0) all()[focused].focus(); }}"
                    ))
                    .unwrap();
                    look(page)
                });
                for (seen, fresh) in seen.lines().zip(fresh.lines()) {
                    assert_eq!(
                        seen, fresh,
                        "seed {seed} after {done:#?} at {x} {y}\n{css}\n{known}"
                    );
                }
                assert_eq!(seen.lines().count(), fresh.lines().count());
            }
        }
    }
}
