// what the sheets of shadow trees ask of their hosts and of what is slotted in them beyond the
// place of those, and which hosts a write can so give other rules

use super::*;

// where the selectors of a sheet look around the host of its tree
#[derive(Clone, Debug, Default)]
pub(super) struct Looks {
    // the keys that :host-context() asks the host and all above it for
    above: Option<Keys>,
    // whether they look at the elements beside the host or in those
    beside: bool,
    // the keys they ask for in the host and in its tree, where they look there
    within: Option<Keys>,
    // whether they read text or a style attribute there, whose writes note no key
    unnoted: bool,
    // whether they look where that is not worked out
    anywhere: bool,
}

impl Looks {
    pub(super) fn note(&mut self, selector: &Selector) {
        for part in &selector.parts {
            if let Some(ShadowPseudo::Slotted(inner)) = &part.compound.shadow_pseudo {
                self.note_asked(inner, true);
            }
            self.note_host(&part.compound);
        }
    }

    pub(super) fn finish(&mut self) {
        for keys in [&mut self.above, &mut self.within] {
            *keys = keys.take().map(Keys::finish);
        }
    }

    // a compound that may name the host
    fn note_host(&mut self, compound: &CompoundSelector) {
        if !compound.mentions_host() {
            return;
        }
        for class in &compound.pseudo_classes {
            match class {
                PseudoClass::Host(Some(of)) => self.note_only(of, false),
                PseudoClass::HostContext(of) => {
                    let [part] = &of.parts[..] else {
                        self.anywhere = true;
                        continue;
                    };
                    self.anywhere |= part.compound.asks_around() != Around::Nothing;
                    let above = self.above.get_or_insert_default();
                    compound_keys(&part.compound, &mut |key| above.add(key));
                }
                // it looks from the root of the tree
                PseudoClass::Has(relatives) => {
                    (relatives.iter()).for_each(|has| self.note_within(&has.selector));
                }
                class => {
                    for inner in class.inner() {
                        match &inner.parts[..] {
                            [part] => self.note_host(&part.compound),
                            parts => {
                                let mut parts = parts.iter();
                                self.anywhere |= parts.any(|part| part.compound.mentions_host());
                            }
                        }
                    }
                }
            }
        }
    }

    fn note_only(&mut self, selector: &Selector, slotted: bool) {
        match &selector.parts[..] {
            [part] => self.note_asked(&part.compound, slotted),
            _ => self.anywhere = true,
        }
    }

    // what a compound asks of the host or of something slotted, whose siblings are in the host
    fn note_asked(&mut self, compound: &CompoundSelector, slotted: bool) {
        if compound.reads_unversioned() {
            self.within.get_or_insert_default();
            self.unnoted = true;
        }
        for class in &compound.pseudo_classes {
            match class {
                PseudoClass::Has(relatives) => {
                    for has in relatives {
                        let inside = matches!(
                            relative_has_relation(has),
                            HasRelation::Child | HasRelation::Descendant
                        );
                        let mut parts = has.selector.parts.iter();
                        self.anywhere |= parts.any(|part| part.compound.has_complex_argument());
                        self.beside |= !slotted && !inside;
                        self.note_within(&has.selector);
                    }
                }
                PseudoClass::NthChild(_, of) | PseudoClass::NthLastChild(_, of)
                    if !of.is_empty() =>
                {
                    self.beside |= !slotted;
                    self.anywhere |= of.iter().any(siblings::asks_around);
                    of.iter().for_each(|selector| self.note_within(selector));
                }
                class => (class.inner()).for_each(|inner| self.note_only(inner, slotted)),
            }
        }
    }

    fn note_within(&mut self, selector: &Selector) {
        self.unnoted |= selector.reads_unversioned();
        let within = self.within.get_or_insert_default();
        for part in &selector.parts {
            compound_keys(&part.compound, &mut |key| within.add(key));
        }
    }

    // whether a write to an element there can matter, by the keys it changed where that is all
    // it did
    fn sees(&self, changed: Option<&Changed>) -> bool {
        self.within
            .as_ref()
            .is_some_and(|keys| self.unnoted || changed.is_none_or(|changed| keys.overlap(changed)))
    }
}

impl Stylesheet {
    fn looks(&self) -> impl Iterator<Item = &Looks> {
        (self.indexes.keys.iter()).map(|group| &group.cache.host_looks)
    }

    fn looks_anywhere(&self) -> bool {
        self.has_style_container_queries || self.looks().any(|looks| looks.anywhere)
    }

    fn a_shadow_sheet(&self, asks: impl Fn(&Self) -> bool) -> bool {
        let sheets = self.shadow_sheets.borrow();
        sheets.values().any(|sheet| asks(sheet))
    }

    fn own_sheet(&self, document: &Document, host: NodeId, asks: impl Fn(&Self) -> bool) -> bool {
        let root = document.shadow_root(host);
        root.and_then(|root| self.shadow_sheet(document, root))
            .is_some_and(|sheet| asks(&sheet))
    }

    // the hosts whose own sheets look at something written since the stamp
    pub(super) fn hosts_looking_at(
        &self,
        document: &Document,
        written: &crate::dom::Written,
        changes: &[SelectorChange<'_>],
        since: u64,
    ) -> BTreeSet<NodeId> {
        let mut found = self.hosts_looking_up(document, changes);
        if self.a_shadow_sheet(Self::looks_anywhere) {
            let asks = |host: &NodeId| self.own_sheet(document, *host, Self::looks_anywhere);
            found.extend(document.hosts().filter(asks));
        }
        let beside = |sheet: &Self| sheet.looks().any(|looks| looks.beside);
        let within = |sheet: &Self| sheet.looks().any(|looks| looks.within.is_some());
        let (some_beside, some_within) = (self.a_shadow_sheet(beside), self.a_shadow_sheet(within));
        if !some_beside && !some_within {
            return found;
        }
        // where no child came or went, what an attribute noted tells what a write did
        let attributes_only = document.structural_stamp() <= since;
        let mut changed: HashMap<NodeId, Changed> = HashMap::default();
        for &(node, keys) in changes.iter().filter(|_| attributes_only) {
            changed.entry(node).or_default().extend(keys);
        }
        let none = Changed::default();
        let mut passed = crate::hashing::HashSet::default();
        for node in written.all() {
            let changed = attributes_only.then(|| changed.get(&node).unwrap_or(&none));
            let sees = |sheet: &Self| sheet.looks().any(|looks| looks.sees(changed));
            for around in std::iter::once(node).chain(document.composed_ancestors(node)) {
                let new = passed.insert(around);
                if !new && !attributes_only {
                    break;
                }
                if some_within {
                    // the element may be a host, or show in the slots of others
                    let slots = std::iter::successors(document.assigned_slot(around), |&slot| {
                        document.assigned_slot(slot)
                    });
                    let trees = slots.map(|slot| document.tree_root(slot));
                    let showing = trees.filter_map(|root| Some(document.shadow_host(root)?.0));
                    let hosts = std::iter::once(around).chain(showing);
                    found.extend(hosts.filter(|&host| self.own_sheet(document, host, sees)));
                }
                if some_beside && new {
                    let children = document.element_children(around);
                    found.extend(children.filter(|&host| self.own_sheet(document, host, beside)));
                }
            }
        }
        found
    }

    // the hosts whose :host-context() asks for a key that changed on them or above them
    pub(super) fn hosts_looking_up(
        &self,
        document: &Document,
        changes: &[SelectorChange<'_>],
    ) -> BTreeSet<NodeId> {
        let changed = Changed::of(changes.iter().flat_map(|(_, keys)| keys.iter()));
        let asks = |sheet: &Self| {
            let mut above = sheet.looks().filter_map(|looks| looks.above.as_ref());
            above.any(|keys| keys.overlap(&changed))
        };
        if changes.is_empty() || !self.a_shadow_sheet(asks) {
            return BTreeSet::new();
        }
        let nodes: crate::hashing::HashSet<NodeId> =
            changes.iter().map(|&(node, _)| node).collect();
        let looks = |&host: &NodeId| {
            let mut above = std::iter::once(host).chain(document.composed_ancestors(host));
            self.own_sheet(document, host, asks) && above.any(|above| nodes.contains(&above))
        };
        document.hosts().filter(looks).collect()
    }
}
