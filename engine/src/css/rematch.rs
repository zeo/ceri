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
            crate::host::between::pause();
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
            crate::host::between::pause();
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
        let boxes = [PseudoElement::Before, PseudoElement::After];
        let box_keys = boxes.map(PseudoElement::packed_key);
        for &node in &rematched.alone {
            crate::host::between::pause();
            let (mut known, mut generated) = (false, [false; 2]);
            take(node, &mut |key, kept| {
                known |= key.1 == pseudo_cache_key(None);
                for (generated, box_key) in generated.iter_mut().zip(box_keys) {
                    *generated |= key.1 == box_key;
                }
                cascades.push((key, kept));
            });
            if known {
                let without = boxes.into_iter().zip(generated).filter(|(_, had)| !had);
                (dropped.plain).extend(without.map(|(pseudo, _)| (node, pseudo)));
            } else {
                dropped.found.unknown.push(node);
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
            crate::host::between::pause();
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
        // what was put into the tree since is matched whatever was done to it then, and so are the
        // elements beside it
        let changes = document
            .selector_changes_since(since)?
            .filter(|&(node, _)| document.keeps_its_place_since(node, since))
            .collect::<Vec<_>>();
        let mut changed = ChangedKeys::default();
        for &(node, keys) in &changes {
            crate::host::between::pause();
            if document.stands_since(node, since) {
                changed.entry(node).or_default().extend(keys);
            }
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
            let marks = self.reads_marks();
            let told = Some((&mut *answers, state));
            self.rematch_controls(ua, document, written, marks, told, &mut gathered)?;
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
                    crate::host::between::pause();
                    let around = [Some(node), document.parent(node)];
                    let holders = document
                        .composed_ancestors(node)
                        .chain(around.into_iter().flatten());
                    let hosts = holders.filter(|&node| document.hosts_shadow(node));
                    gathered.whole.extend(hosts);
                }
                for (key, nodes) in &keyed {
                    let changes = nodes.iter().map(|&node| (node, &key[..]));
                    let below = self.hosts_looking_up(document, &changes.collect::<Vec<_>>());
                    gathered.whole.extend(below);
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
        let mut trees: HashMap<NodeId, crate::dom::Written> = HashMap::default();
        for (nodes, part) in [
            (&written.nodes, 0),
            (&written.relisted, 1),
            (&written.attributed, 2),
        ] {
            for &node in nodes {
                crate::host::between::pause();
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
            crate::host::between::pause();
            let root = document.tree_root(change.0);
            changes.entry(root).or_default().push(change);
        }
        for (root, written) in trees {
            crate::host::between::pause();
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
        // the hosts and the slotted elements beside a child that came or went, where the sheets of
        // the trees may ask for their places
        let asks_place = |sheet: &Stylesheet| sheet.asks_around_host >= Around::Place;
        let relisted = match (self.shadow_sheets.borrow().values()).any(|sheet| asks_place(sheet)) {
            true => document.replaced_since(since).relisted,
            false => Vec::new(),
        };
        let mut slots_ask: HashMap<NodeId, bool> = HashMap::default();
        for child in (relisted.iter()).flat_map(|&parent| document.element_children(parent)) {
            crate::host::between::pause();
            let hosted = (document.shadow_root(child))
                .and_then(|root| self.shadow_sheet(document, root))
                .is_some_and(|sheet| asks_place(&sheet));
            let mut slots = std::iter::successors(document.assigned_slot(child), |&slot| {
                document.assigned_slot(slot)
            });
            if hosted
                || slots.any(|slot| {
                    *slots_ask.entry(slot).or_insert_with(|| {
                        let sheet = self.shadow_sheet(document, document.tree_root(slot));
                        sheet.is_some_and(|sheet| {
                            !sheet.slotted_selectors.is_empty() && asks_place(&sheet)
                        })
                    })
                })
            {
                found.whole.push(child);
            }
        }
        // a tree's sheet also styles its host and what its slots show, by their own attributes
        let reads = |root: NodeId, slotted: bool, keys: &[String]| {
            self.shadow_sheet(document, root).is_some_and(|sheet| {
                (!slotted || !sheet.slotted_selectors.is_empty())
                    && keys.iter().any(|key| sheet.key_uses(key).next().is_some())
            })
        };
        let names_part = |node: NodeId, keys: &[String]| {
            let element = document.element(node);
            let trees = element.map(|element| self.trees_naming_part(document, node, element));
            let mut sheets = trees.into_iter().flatten().filter_map(|tree| tree.sheet);
            sheets.any(|sheet| {
                let mut used = keys.iter().flat_map(|key| sheet.key_uses(key));
                used.any(|used| used.of_parts)
            })
        };
        let changes = changes.into_values().flatten().collect::<Vec<_>>();
        for &(node, keys) in &changes {
            crate::host::between::pause();
            let mut slots =
                std::iter::successors(document.assigned_slot(node), |&s| document.assigned_slot(s));
            if (document.shadow_root(node)).is_some_and(|root| reads(root, false, keys))
                || slots.any(|slot| reads(document.tree_root(slot), true, keys))
                || names_part(node, keys)
            {
                found.whole.push(node);
            }
        }
        for host in self.hosts_looking_at(document, written, &changes, since) {
            crate::host::between::pause();
            // with its tree, but not with what its slots show
            found.alone.push(host);
            found.alone.extend(shown_in_slots(document, host));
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
            crate::host::between::pause();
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
        self.rematch_controls(
            &none,
            document,
            written,
            self.reads_marks,
            None,
            &mut gathered,
        )?;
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

    // the controls that what was written elsewhere in their form can have turned
    fn rematch_controls<'a>(
        &'a self,
        ua: &'a Self,
        document: &Document,
        written: &crate::dom::Written,
        marks: [bool; MARK_KEYS.len()],
        mut answers: Option<(&mut HasAnswers, &StyleState)>,
        gathered: &mut Gathered<'a>,
    ) -> Option<()> {
        type Turned = fn(&Document, &crate::dom::Written) -> BTreeSet<NodeId>;
        let turned: [(&str, Turned); 2] = [
            (VALID_KEY, revalidated_by_writes),
            (DEFAULT_KEY, resubmitted_by_writes),
        ];
        let read = |key| {
            MARK_KEYS
                .iter()
                .zip(marks)
                .any(|(&mark, read)| read && mark == key)
        };
        for (key, turned) in turned.into_iter().filter(|&(key, _)| read(key)) {
            let nodes = turned(document, written);
            let key = [key.to_string()];
            self.rematch_marked(ua, document, &nodes, &key, gathered);
            if !nodes.is_empty() && self.reach.max(ua.reach) == SelectorReach::Anywhere {
                let asked = Asked {
                    written: &nodes.into_iter().collect::<Vec<_>>(),
                    since: None,
                    about: Some(&Changed::of(&key)),
                };
                let answers = answers
                    .as_mut()
                    .map(|(known, state)| (&mut **known, *state));
                self.rematch_by_has(ua, document, asked, answers, gathered)?;
            }
        }
        Some(())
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
            crate::host::between::pause();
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
                if used.own.iter().any(asks)
                    || used.of_parts && document.attribute(node, "part").is_some()
                {
                    gathered.add(node, own);
                }
                for (styled, _) in used.below.iter().filter(|(_, by)| by.iter().any(asks)) {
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
    use crate::css::random_pages::{BOXES, Dice, document, on_a_fresh_page, page, seeds, styles};
    use crate::layout::Size;
    use crate::navigation::Browser;

    // runs each script and compares what the one that looks says after it
    fn says(browser: &mut Browser, look: &str, steps: &[(&str, &str)]) {
        for (script, expected) in steps {
            browser.evaluate_script(script).unwrap();
            let seen = browser.evaluate_script(look).unwrap();
            assert_eq!(&seen, expected, "after {script}");
        }
    }

    const COLORS: &str = "Array.from(document.querySelectorAll('[id]'),
        (node) => node.id + ' ' + getComputedStyle(node).color.replace('rgb(0, 0, 0)', '-')
            .replace('rgb(255, 0, 0)', 'red')).join(', ')";

    #[test]
    fn a_second_generated_box_is_made_where_the_first_one_stands() {
        for (one, other) in [("before", "after"), ("after", "before")] {
            let mut browser = page(&format!(
                "<style>.tab::{one} {{ content: 'a' }}
                    .tab.on::{other} {{ content: ''; display: block; height: 50px }}
                    .tab {{ font-size: 10px; line-height: 10px }}</style>
                <div id=t class=tab></div>"
            ));
            let steps = [
                ("0", "10"),
                ("t.className = 'tab on'", "60"),
                ("t.className = 'tab'", "10"),
            ];
            says(&mut browser, "t.offsetHeight", &steps);
        }
    }

    #[test]
    fn a_head_that_was_shown_and_is_hidden_leaves_no_boxes() {
        for (shown, hide) in [
            (".dbg head", "document.documentElement.className = ''"),
            ("head:not([hidden])", "document.head.hidden = true"),
        ] {
            let mut browser = document(&format!(
                "<!doctype html><html class=dbg><head><style>* {{ margin: 0 }}
                    {shown}, style {{ display: block }}</style></head><body><p id=a>x</p>"
            ));
            let look = "a.getBoundingClientRect().top > 0";
            says(&mut browser, look, &[("0", "true"), (hide, "false")]);
        }
    }

    #[test]
    fn dir_follows_the_text_under_dir_auto() {
        const RTL: &str = "\\u05e9\\u05dc\\u05d5\\u05dd";
        let mut browser = page(
            "<style>:dir(rtl) { color: red } p:dir(rtl) { padding-left: 40px }
                section:has(> :dir(rtl)) { color: red } p:dir(rtl) + b { color: red }</style>
            <section id=s><p id=p dir=auto>abc</p><b id=b></b></section>
            <div id=d dir=auto><span id=n>abc</span><i id=i></i></div>",
        );
        let ltr = "s -, p -, b -, d -, n -, i -; 0";
        let first = "s red, p red, b red, d -, n -, i -; 40";
        let second = "s -, p -, b -, d red, n red, i red; 0";
        let look = format!(
            "{COLORS} + '; ' + (p.getBoundingClientRect(), getComputedStyle(p).paddingLeft.slice(0, -2))"
        );
        says(
            &mut browser,
            &look,
            &[
                ("0", ltr),
                (&format!("p.firstChild.data = '{RTL}'"), first),
                ("p.firstChild.data = 'abc'", ltr),
                (&format!("p.firstChild.insertData(0, '{RTL}')"), first),
                ("p.firstChild.deleteData(0, 4)", ltr),
                (&format!("n.textContent = '{RTL}'"), second),
                ("n.textContent = ''", ltr),
                (&format!("n.append('{RTL}')"), second),
                ("n.prepend(new Text('abc'))", ltr),
                ("n.firstChild.remove()", second),
                (
                    &format!("n.replaceChildren('1'); i.innerHTML = '<u>{RTL}</u>'"),
                    second,
                ),
                ("n.innerHTML = '<u>a</u>'", ltr),
                ("d.dir = ''; n.textContent = ''", ltr),
                ("d.dir = 'auto'", second),
                ("n.textContent = 'a'", ltr),
            ],
        );
    }

    #[test]
    fn an_attribute_that_changes_an_element_whole_reaches_its_siblings() {
        let mut browser = page(
            "<style>[hidden] + p, input[disabled] ~ i, svg[viewBox='0 0 2 2'] + b,
                div:has(> svg[viewBox='0 0 2 2']) { color: red }</style>
            <section id=d>x</section><p id=p>y</p><input id=n><u id=u></u><i id=i></i>
            <div id=v><svg id=s viewBox='0 0 1 1'></svg><b id=b></b></div>",
        );
        let none = "d -, p -, n -, u -, i -, v -, s -, b -";
        says(
            &mut browser,
            COLORS,
            &[
                ("0", none),
                (
                    "d.hidden = true",
                    "d -, p red, n -, u -, i -, v -, s -, b -",
                ),
                ("d.hidden = false", none),
                (
                    "n.disabled = true",
                    "d -, p -, n rgb(84, 84, 84), u -, i red, v -, s -, b -",
                ),
                ("n.disabled = false", none),
                (
                    "s.setAttribute('viewBox', '0 0 2 2')",
                    "d -, p -, n -, u -, i -, v red, s red, b red",
                ),
                ("s.setAttribute('viewBox', '0 0 1 1')", none),
            ],
        );
    }

    #[test]
    fn the_default_button_follows_the_others_of_its_form() {
        let mut browser = page(
            "<style>button { color: black } button:default, form:has(b + button:default) b,
                button:default + u { color: red }</style>
            <form id=f><div id=w></div><b id=x></b><button id=b>B</button><u id=u></u></form>",
        );
        let own = "f -, w -, x red, b red, u red";
        let other = "f -, w -, n red, x -, b -, u -";
        says(
            &mut browser,
            COLORS,
            &[
                ("0", own),
                ("w.innerHTML = '<button id=n></button>'", other),
                ("n.type = 'button'", "f -, w -, n -, x red, b red, u red"),
                ("n.type = 'submit'", other),
                ("n.remove()", own),
            ],
        );
    }

    #[test]
    fn has_invalid_follows_the_ticked_button_of_the_group() {
        let body = "<form id=f><label id=l><input type=radio name=a required></label>
            <label id=m><input id=c type=radio name=a checked></label></form>";
        let css = "input { color: black } label:has(:invalid) { color: red }";
        for (turn, turned) in [
            ("m.remove()", "f -, l red"),
            ("c.removeAttribute('checked')", "f -, l red, m -, c -"),
        ] {
            let mut browser = page(&format!("<style>{css}</style>{body}"));
            says(
                &mut browser,
                COLORS,
                &[("0", "f -, l -, m -, c -"), (turn, turned)],
            );
        }
    }

    #[test]
    fn a_part_follows_the_pointer_and_what_was_done_to_it() {
        let viewport = Size {
            width: 200.0,
            height: 100.0,
        };
        let inner = "<x-b id=o exportparts=btn><template shadowrootmode=open>
            <button part=btn style='position: absolute; left: 0; top: 0; width: 50px; height: 20px'>go</button>
            <input type=checkbox part=btn></template></x-b>";
        let css = "x-b::part(btn) { color: black }
            x-b::part(btn):hover, x-b::part(btn):focus { color: red }
            x-b::part(btn):checked { color: red }
            x-b::part(btn):hover::after { content: 'x' }";
        let direct = format!("<style>{css}</style>{inner}");
        let within = format!(
            "<x-a id=a><template shadowrootmode=open><style>{css}</style>{inner}</template></x-a>"
        );
        let forwarded = format!(
            "<style>{}</style><x-a id=a><template shadowrootmode=open>{}</template></x-a>",
            css.replace("x-b", "x-a"),
            inner
        );
        for (body, host) in [
            (direct, "o"),
            (within, "a.shadowRoot.querySelector('x-b')"),
            (forwarded, "a.shadowRoot.querySelector('x-b')"),
        ] {
            let mut browser = page(&body);
            let look = format!(
                "Array.from({host}.shadowRoot.querySelectorAll('[part]'), (part) =>
                    getComputedStyle(part).color == 'rgb(255, 0, 0)').join()"
            );
            says(&mut browser, &look, &[("0", "false,false")]);
            let state =
                |browser: &mut Browser, expected: &str| says(browser, &look, &[("0", expected)]);
            browser
                .dispatch_at(viewport, 5.0, 5.0, "pointermove")
                .unwrap();
            state(&mut browser, "true,false");
            browser
                .dispatch_at(viewport, 150.0, 90.0, "pointermove")
                .unwrap();
            state(&mut browser, "false,false");
            let write = |script: &str| {
                format!("var [go, box] = {host}.shadowRoot.querySelectorAll('[part]'); {script}")
            };
            says(
                &mut browser,
                &look,
                &[
                    (&write("go.focus()"), "true,false"),
                    (&write("go.blur(); box.checked = true"), "false,true"),
                    (&write("box.checked = false"), "false,false"),
                    (&write("box.setAttribute('checked', '')"), "false,false"),
                ],
            );
        }
    }

    #[test]
    fn places_among_the_children_of_a_host_and_beside_it_are_asked_for_again() {
        let mut browser = page(
            "<div id=h><template shadowrootmode=open><style>::slotted(:last-child) { color: red }</style>
                <slot></slot></template><p id=a>a</p></div>
            <x-o id=o><template shadowrootmode=open><x-i><template shadowrootmode=open>
                <style>::slotted(:first-child) { color: red }</style><slot></slot></template><b></b><slot></slot></x-i>
                </template><p id=c>c</p></x-o>
            <form id=f><x-a id=x><template shadowrootmode=open><style>:host(:first-child) { color: red }</style>
                x</template></x-a></form>
            <div id=g><x-a id=y><template shadowrootmode=open><style>:host(:first-child) { color: red }</style>
                x</template></x-a></div>",
        );
        says(
            &mut browser,
            COLORS,
            &[
                ("0", "h -, a red, o -, c red, f -, x red, g -, y red"),
                (
                    "h.append(document.createElement('p'))",
                    "h -, a -, o -, c red, f -, x red, g -, y red",
                ),
                (
                    "o.prepend(document.createElement('p'))",
                    "h -, a -, o -, c -, f -, x red, g -, y red",
                ),
                (
                    "f.prepend(document.createElement('p'))",
                    "h -, a -, o -, c -, f -, x -, g -, y red",
                ),
                (
                    "g.style.top = '1px'; g.prepend(document.createElement('p'))",
                    "h -, a -, o -, c -, f -, x -, g -, y -",
                ),
                (
                    "h.lastChild.remove()",
                    "h -, a red, o -, c -, f -, x -, g -, y -",
                ),
            ],
        );
    }

    fn counted(work: impl FnOnce()) -> impl Fn(&str) -> u64 {
        crate::profile::enable(true);
        work();
        let phases = crate::profile::phases();
        crate::profile::enable(false);
        move |name| {
            let phase = phases.iter().find(|phase| phase.0 == name);
            phase.map_or(0, |phase| phase.3)
        }
    }

    // each selector of a tree's sheet, a write that turns it on, one that turns it off and one
    // that does not matter to it
    const AROUND: [(&str, &str, &str, &str); 8] = [
        (
            ":host-context(.dark)",
            "o.className = 'dark'",
            "o.className = ''",
            "o.title = 'x'",
        ),
        (
            ":host-context([dir=rtl]) u",
            "document.body.dir = 'rtl'",
            "document.body.dir = 'ltr'",
            "o.className = 'x'",
        ),
        (
            ":host(:not(.off)):has(.on)",
            "inner.className = 'on'",
            "inner.className = ''",
            "inner.className = 'x'",
        ),
        (
            ":host:has(s) u",
            "tree.append(document.createElement('s'))",
            "tree.lastElementChild.remove()",
            "far.append('x')",
        ),
        (
            ":host(:nth-child(1 of .on))",
            "h.previousElementSibling.className = ''; h.className = 'on'",
            "h.previousElementSibling.className = 'on'",
            "h.previousElementSibling.className = ''; far.className = 'x'",
        ),
        (
            "::slotted(:empty)",
            "light.textContent = ''",
            "light.textContent = 'x'",
            "far.textContent = ''",
        ),
        (
            "::slotted([style*=top])",
            "light.style.top = '1px'",
            "light.removeAttribute('style')",
            "far.style.top = '1px'",
        ),
        (
            ":host([style*=top]) u",
            "h.style.top = '1px'",
            "h.style.top = ''",
            "far.style.top = '1px'",
        ),
    ];

    #[test]
    fn a_sheet_that_looks_around_its_host_follows_the_writes_there() {
        let anywhere = [(
            ":host-context(main:nth-child(2)) u",
            "document.body.prepend(document.createElement('p'))",
            "document.body.firstChild.remove()",
        )];
        let around = AROUND.map(|(selector, on, off, _)| (selector, on, off));
        for (selector, on, off) in around.into_iter().chain(anywhere) {
            let mut browser = page(&format!(
                "<main id=o><p></p><p></p><x-h id=h><template shadowrootmode=open><style>
                    {selector} {{ width: 77px }} u, :host, ::slotted(b) {{ display: block; width: 9px }}</style>
                    <u></u><slot></slot></template><b id=light>x</b></x-h><p></p></main><p id=far></p>"
            ));
            browser
                .evaluate_script("var tree = h.shadowRoot; var inner = tree.querySelector('u')")
                .unwrap();
            let look = "(() => {
                const [boxes, styles] = [
                    [h, inner, light].map((node) => node.offsetWidth),
                    [h, inner, light].map((node) => parseInt(getComputedStyle(node).width)),
                ];
                return boxes.join() == styles.join() ? boxes.some((width) => width == 77) : 'apart';
            })()";
            says(
                &mut browser,
                look,
                &[("0", "false"), (on, "true"), (off, "false"), (on, "true")],
            );
        }
    }

    #[test]
    fn a_style_query_in_a_tree_follows_the_properties_around_it() {
        let mut browser = page(
            "<main id=o><x-h id=h><template shadowrootmode=open><style>u { width: 9px; display: block }
                @container style(--on: 1) { u { width: 77px } }</style><u></u></template></x-h></main>",
        );
        let look = "h.shadowRoot.querySelector('u').offsetWidth";
        let steps = [
            ("0", "9"),
            ("o.style.setProperty('--on', '1')", "77"),
            ("o.style.setProperty('--on', '2')", "9"),
        ];
        says(&mut browser, look, &steps);
    }

    #[test]
    fn what_no_sheet_of_a_tree_looks_at_restyles_none_of_them() {
        let hosts = |selector: &str, count: usize| {
            format!(
                "<x-h><template shadowrootmode=open><style>{selector} {{ width: 7px }}
                    u {{ color: red }}</style><u></u><u></u><slot></slot></template><b>x</b></x-h>"
            )
            .repeat(count)
        };
        for (selector, _, _, apart) in AROUND {
            let mut browser = page(&format!(
                "<style>.x {{ color: red }}</style><main id=o><p></p><p></p>
                    <x-h id=h><template shadowrootmode=open><u></u></template></x-h><p></p>
                    <div>{}</div></main><p id=far></p>",
                hosts(selector, 40)
            ));
            browser
                .evaluate_script("var inner = h.shadowRoot.querySelector('u'); o.offsetWidth")
                .unwrap();
            let calls = counted(|| {
                let script = format!("{apart}; getComputedStyle(far).color; o.offsetWidth");
                browser.evaluate_script(&script).unwrap();
            });
            assert_eq!(calls("kept: all cascades dropped"), 0, "{selector}");
            // a recheck build works every kept cascade out again to compare
            assert!(
                cfg!(feature = "recheck") || calls("style: cascade") < 20,
                "{selector} worked out {}",
                calls("style: cascade")
            );
        }
    }

    fn compound(dice: &mut Dice, depth: usize) -> String {
        let mut found = dice
            .pick(&[
                "", "", "div", "i", "span", "section", "input", "button", "x-h", "svg",
            ])
            .to_string();
        found += dice.pick(&["", "", ".a", ".b", ".c", ".d", ".a.b", ".b.c"]);
        found += dice.pick(&[
            "",
            "",
            "",
            "",
            "",
            "",
            "[data-x]",
            "[data-x=one]",
            "[class^=a]",
            "[class*=b]",
            "[style*=top]",
            "[hidden]",
            "[disabled]",
            "[viewBox='0 0 2 2']",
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
                ":default",
                ":invalid",
                ":disabled",
                ":dir(rtl)",
                ":dir(ltr)",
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

    // one that reaches out of the tree its sheet is in or into another
    fn crossing(dice: &mut Dice, inside: bool) -> String {
        match dice.below(if inside { 9 } else { 2 }) {
            0 | 1 => {
                let state =
                    dice.pick(&["", ":hover", ":focus", ":checked", ":disabled", ":dir(rtl)"]);
                format!("{}::part(p){state}", compound(dice, 1))
            }
            2 => format!("::slotted({})", compound(dice, 2)),
            3 => format!(":host({})", compound(dice, 2)),
            4 => format!(":host({}):has({})", compound(dice, 2), selector(dice, 2)),
            5 => format!(":host-context({}) {}", compound(dice, 2), compound(dice, 1)),
            6 => format!("::slotted(:has({}))", selector(dice, 2)),
            7 => format!(":host(:has({}))", selector(dice, 2)),
            _ => format!(":host({}) {}", compound(dice, 2), compound(dice, 1)),
        }
    }

    fn sheet(dice: &mut Dice, rules: usize, inside: bool) -> String {
        let rule = |n: usize| {
            let part = dice.pick(&["", "", "", "", "::before", "::after"]);
            let subject = match dice.below(if inside { 3 } else { 8 }) {
                0 => crossing(dice, inside),
                _ => selector(dice, 0),
            };
            let declared = match dice.below(10) {
                // a box that moves from under the pointer looks as it did before that
                _ if subject.contains(":hover") => format!("color: rgb({n}, 0, 0)"),
                0 => format!("color: rgb({n}, 0, 0)"),
                1 => format!("top: {n}px"),
                2 => format!("margin-left: {n}px"),
                3 => format!("width: {n}px"),
                4 => format!("--gap: {n}px"),
                5 => "margin-top: var(--gap)".to_string(),
                6 => format!("background-color: rgb({n}, 0, 0)"),
                7 => format!("outline-color: rgb({n}, 0, 0)"),
                _ => format!("content: '{n}'"),
            };
            format!("{subject}{part} {{ {declared} }}")
        };
        (1..=rules).map(rule).collect::<Vec<_>>().join("\n")
    }

    // with shadow trees where they are read from markup, which is not so for what a script inserts
    fn markup(dice: &mut Dice, most: usize, trees: bool) -> String {
        let attributes = format!(
            "{}{}{}{}",
            dice.pick(&[
                "",
                " class=a",
                " class=b",
                " class='a b'",
                " class='c d'",
                " class=b"
            ]),
            dice.pick(&["", "", " data-x=one", " data-x=two"]),
            dice.pick(&[
                "",
                "",
                "",
                "",
                " style='top: 1px'",
                " style='background-color: inherit'"
            ]),
            dice.pick(&["", "", "", "", " dir=auto", " part=p"]),
        );
        match dice.below(16) {
            0 | 1 => return format!("<input type=checkbox{attributes}>"),
            2 => {
                let ticked = dice.pick(&["", " checked"]);
                return format!("<input type=radio name=r required{ticked}{attributes}>");
            }
            3 => return format!("<button{attributes}>b</button>"),
            4 => {
                return format!(
                    "<svg viewBox='0 0 1 1' width=9 height=9{attributes}><g></g></svg>"
                );
            }
            _ => {}
        }
        let mut inside: String = match dice.below(5) {
            0 => String::new(),
            1 => "text".to_string(),
            2 => "\u{5e9}\u{5dc}".to_string(),
            _ => (0..dice.below(most + 1))
                .map(|_| markup(dice, most / 2, trees))
                .collect(),
        };
        let mut name = dice.pick(&["div", "div", "i", "span", "section", "form"]);
        if trees && dice.below(4) == 0 {
            name = "x-h";
            let css = sheet(dice, 5, true);
            let tree: String = (0..2).map(|_| markup(dice, most / 2, true)).collect();
            inside = format!(
                "<template shadowrootmode=open shadowrootserializable><style>{css}</style>\
                {tree}<slot></slot></template>{inside}"
            );
        }
        format!("<{name} tabindex=0{attributes}>{inside}</{name}>")
    }

    // a script that writes to the page, given its elements
    fn write(dice: &mut Dice) -> String {
        let (some, other) = (dice.below(1 << 20), dice.below(1 << 20));
        let class = dice.pick(&["a", "b", "c", "d", "a b", "b c", ""]);
        match dice.below(20) {
            0..3 => format!("pick({some}).setAttribute('class', '{class}')"),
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
                let new = markup(dice, 2, false);
                format!(
                    "pick({some}).insertAdjacentHTML('{}', `{new}`)",
                    dice.pick(&["beforebegin", "afterend"])
                )
            }
            9 => format!(
                "{{ const node = pick({some}); if (all().length > 6 && node.parentNode.children[1]) node.remove() }}"
            ),
            10 => format!(
                "{{ const [a, b] = [pick({some}), pick({other})]; if (!holds(a, b)) b.before(a) }}"
            ),
            // what a control holds is not written out with it
            11 => format!(
                "{{ const node = pick({some}); if (!('checked' in node)) node.textContent = '{}' }}",
                dice.pick(&["", "x", "\u{5e9}"])
            ),
            12 => format!("pick({some}).focus()"),
            13 => {
                let data = dice.pick(&["", "x", "\u{5e9}\u{5dc}", "1"]);
                format!(
                    "{{ const all = texts(); if (all.length) all[{some} % all.length].data = '{data}' }}"
                )
            }
            14 => format!(
                "pick({some}).toggleAttribute('{}')",
                dice.pick(&["hidden", "disabled", "required", "checked"])
            ),
            15 => {
                let (name, value) = [
                    ("dir", "auto"),
                    ("dir", "rtl"),
                    ("dir", ""),
                    ("part", "p"),
                    ("part", ""),
                    ("viewBox", "0 0 2 2"),
                ][dice.below(6)];
                format!("pick({some}).setAttribute('{name}', '{value}')")
            }
            16 => {
                let property = dice.pick(&["backgroundColor", "outlineColor"]);
                let value = dice.pick(&["", "inherit", "red", "blue"]);
                format!("pick({some}).style.{property} = '{value}'")
            }
            17 => {
                let scheme = dice.pick(&["dark", "light", ""]);
                format!("document.querySelector('meta').content = '{scheme}'")
            }
            _ => "for (const box of all()) if ('checked' in box) box.checked = !box.checked"
                .to_string(),
        }
    }

    const SETUP: &str = "globalThis.within = (root) => Array.from(root.querySelectorAll('*'))
            .filter((node) => node.localName != 'style')
            .flatMap((node) => node.shadowRoot ? [node, ...within(node.shadowRoot)] : [node]);
        globalThis.all = () => within(document.querySelector('main'));
        globalThis.pick = (n) => all()[n % all().length];
        globalThis.texts = () => all().flatMap((node) => Array.from(node.childNodes))
            .filter((node) => node.nodeType == 3);
        globalThis.holds = (one, other) => {
            for (let at = other; at; at = at.parentNode ?? at.host) if (at == one) return true;
        };
        globalThis.inputs = () => all().filter((node) => 'checked' in node);
        globalThis.focused = () => {
            let at = document.activeElement;
            while (at?.shadowRoot?.activeElement) at = at.shadowRoot.activeElement;
            return all().indexOf(at);
        };
        globalThis.markup = () => document.querySelector('main')
            .getHTML({ serializableShadowRoots: true });
        globalThis.scheme = () => document.querySelector('meta').content;";

    #[test]
    fn pages_written_to_look_like_ones_that_were_so_from_the_start() {
        let viewport = Size {
            width: 600.0,
            height: 400.0,
        };
        let (mut looks, mut told_apart) = (0, 0);
        for seed in seeds(8) {
            let mut dice = Dice(0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(seed));
            let css = sheet(&mut dice, 30, false);
            let body: String = (0..4)
                .map(|_| markup(&mut dice, 4, seed % 2 == 0))
                .collect();
            let styles = styles(seed % 4 < 2);
            let page_of = |scheme: &str, body: &str| {
                format!(
                    "<meta name=color-scheme content='{scheme}'><style>{css}</style><main>{body}</main>"
                )
            };
            let mut live = page(&page_of("", &body));
            live.evaluate_script(SETUP).unwrap();
            let mut done = Vec::new();
            for _ in 0..40 {
                done.push(write(&mut dice));
                // some elements refuse some writes
                let script = format!("try {{ {} }} catch {{}}", done.last().unwrap());
                live.evaluate_script(&script).unwrap();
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
                let read = styles.clone();
                let look = move |page: &mut Browser| {
                    page.dispatch_at(viewport, x, y, "pointermove").unwrap();
                    [BOXES, &read[..]]
                        .map(|look| page.evaluate_script(look).unwrap())
                        .join("\n")
                };
                // one that was disabled gives up the focus with the next frame
                live.advance_time(20).unwrap();
                let known = live
                    .evaluate_script(
                        "JSON.stringify([markup(), focused(), inputs().map((box) => box.checked)])",
                    )
                    .unwrap();
                let body = live.evaluate_script("markup()").unwrap();
                let scheme = live.evaluate_script("scheme()").unwrap();
                let seen = look(&mut live);
                let state = known.clone();
                let written = body.clone();
                let (read_again, fresh) = on_a_fresh_page(page_of(&scheme, &body), move |page| {
                    page.evaluate_script(SETUP).unwrap();
                    let read_again = page.evaluate_script("markup()").unwrap();
                    page.evaluate_script(&format!(
                        "{{ const [, focused, checked] = {state};
                            inputs().forEach((box, n) => box.checked = checked[n]);
                            if (focused >= 0) all()[focused]?.focus(); }}"
                    ))
                    .unwrap();
                    (read_again, look(page))
                });
                looks += 1;
                // a tree that no markup makes, as with a form in a form, has no page to be held to
                if read_again != written {
                    told_apart += 1;
                    continue;
                }
                for (seen, fresh) in seen.lines().zip(fresh.lines()) {
                    assert_eq!(
                        seen, fresh,
                        "seed {seed} after {done:#?} at {x} {y} under {scheme}\n{css}\n{known}"
                    );
                }
                assert_eq!(seen.lines().count(), fresh.lines().count());
            }
        }
        assert!(
            told_apart * 2 < looks,
            "{told_apart} of {looks} pages had no like"
        );
    }
}
