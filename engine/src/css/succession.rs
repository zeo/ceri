// a page's sheet is made anew whenever one of its texts changes, while the others style most of
// the page; what was worked out for elements the changed texts do not name is carried over

use super::*;

// the texts a sheet was made of, in order
#[derive(Clone, Default)]
pub(super) struct Parts {
    texts: Vec<Rc<ParsedSheet>>,
    // the cascade layers they name, lowest first
    layers: Vec<String>,
}

impl std::fmt::Debug for Parts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Parts").field(&self.texts.len()).finish()
    }
}

impl Parts {
    pub(super) fn of(joined: &ParsedSheet, texts: Vec<Rc<ParsedSheet>>) -> Self {
        let name = |&id: &usize| joined.layer_names[id].clone();
        Self {
            texts,
            layers: joined.layer_order.iter().map(name).collect(),
        }
    }
}

// the text of a sheet script writes its rules into, cut between them into runs that come out the
// same around a rule that is added or taken away
pub(crate) fn rule_runs(text: &str) -> Vec<&str> {
    const SHORT: usize = 1 << 10;
    const LONG: usize = 1 << 14;
    // a comment can hold a brace that ends nothing
    if text.len() < 2 * SHORT || text.contains("/*") {
        return vec![text];
    }
    let mut runs = Vec::new();
    let (mut start, mut cursor) = (0, 0);
    loop {
        let from = cursor;
        let Some(Ok(_)) = next_sheet_item(text, &mut cursor) else {
            break;
        };
        let length = cursor - start;
        let ends = length >= SHORT && {
            use std::hash::Hasher;
            let mut hasher = crate::hashing::Fast::default();
            hasher.write(&text.as_bytes()[from..cursor]);
            hasher.finish() >> 61 == 0
        };
        if (ends || length >= LONG) && text[cursor..].starts_with('\n') {
            runs.push(&text[start..cursor]);
            cursor += 1;
            start = cursor;
        }
    }
    if start < text.len() {
        runs.push(&text[start..]);
    }
    runs
}

// the texts only one of the two has
fn apart(before: &[Rc<ParsedSheet>], now: &[Rc<ParsedSheet>]) -> Vec<Rc<ParsedSheet>> {
    let same = |(a, b): &(&Rc<ParsedSheet>, &Rc<ParsedSheet>)| Rc::ptr_eq(a, b);
    let head = before.iter().zip(now).take_while(same).count();
    let (before, now) = (&before[head..], &now[head..]);
    let ends = before.iter().rev().zip(now.iter().rev());
    let tail = ends.take_while(same).count();
    let (mut before, now) = (&before[..before.len() - tail], &now[..now.len() - tail]);
    let mut apart = Vec::new();
    for text in now {
        match before.iter().position(|old| Rc::ptr_eq(old, text)) {
            Some(at) => {
                apart.extend_from_slice(&before[..at]);
                before = &before[at + 1..];
            }
            None => apart.push(text.clone()),
        }
    }
    apart.extend_from_slice(before);
    apart
}

// where the :has() anchors of a page's sheet, with those of the browser's own after them, are in
// the next one
fn moved_anchors(before: &Stylesheet, now: &Stylesheet) -> Vec<Option<usize>> {
    let asks = |sheet: &Stylesheet| -> Vec<u64> {
        (sheet.has_anchors().into_iter().flatten())
            .map(|anchor| anchor.asks)
            .collect()
    };
    let (last, next) = (asks(before), asks(now));
    let own = with_user_agent_sheet(|ua| asks(ua).len());
    let mut from = 0;
    let moved = last.iter().map(|asked| {
        let at = next[from..].iter().position(|asks| asks == asked)?;
        from += at + 1;
        Some(from - 1)
    });
    let moved: Vec<Option<usize>> = moved.collect();
    let own = (0..own).map(|nth| Some(next.len() + nth));
    moved.into_iter().chain(own).collect()
}

// what a sheet took the place of, and what came or went between the two
#[derive(Debug)]
pub(super) struct Succession {
    before: Rc<Stylesheet>,
    changed: Changed,
}

// the rules of the texts that came or went
#[derive(Debug)]
struct Changed {
    rules: Vec<Rule>,
    scope_chains: Vec<Box<[Rc<ScopeBlock>]>>,
    index: RuleIndex,
    keyframes: bool,
    // these can make elements look different that they do not name: by what stands around them,
    // by a name they call or by a counter that runs on
    reaches_others: bool,
    // those that make something a container, whose size and name what is in it can ask for
    containers: Option<RuleIndex>,
    // these can set elements in motion or give them custom properties, which is followed for ones
    // that nothing else is kept for
    concerns_all: bool,
    // the generated boxes and the parts these style
    pseudos: Vec<PseudoElement>,
    // the shadow roots with another list of linked and scripted sheets
    trees: Vec<NodeId>,
}

impl Changed {
    // none where the rest of the rules may not weigh against each other as they did, or where
    // looking for what these name costs as much as styling the page again
    fn between(before: &Stylesheet, now: &Stylesheet) -> Option<Self> {
        let (last, next) = (&*before.parts.borrow(), &*now.parts.borrow());
        if before.has_style_container_queries || now.has_style_container_queries {
            return None;
        }
        if !last.layers.starts_with(&next.layers) && !next.layers.starts_with(&last.layers) {
            return None;
        }
        let texts = apart(&last.texts, &next.texts);
        let count = texts.iter().map(|text| text.rules.len()).sum::<usize>();
        if count * 2 > now.rules.len() || texts.iter().any(|text| text.anonymous_layers > 0) {
            return None;
        }
        let mut joined = ParsedSheet::default();
        for text in &texts {
            crate::host::between::pause();
            joined.append(text, 0);
        }
        let rules = std::mem::take(&mut joined.rules);
        let scope_chains = std::mem::take(&mut joined.scope_chains);
        let (old, new) = (before.tree_styles.as_ref(), now.tree_styles.as_ref());
        let roots = old.into_iter().chain(new).flat_map(HashMap::keys);
        let sheets = |of: Option<&HashMap<NodeId, Vec<SheetString>>>, root| of?.get(root).cloned();
        let trees = roots.filter(|root| sheets(old, root) != sheets(new, root));
        let of_rules = Self::of(rules, scope_chains);
        Some(Self {
            trees: trees.copied().collect(),
            keyframes: !joined.keyframes.is_empty(),
            reaches_others: of_rules.reaches_others
                || !joined.position_tries.is_empty()
                || !joined.counter_styles.is_empty()
                || !joined.registered_properties.is_empty(),
            ..of_rules
        })
    }

    // the rules under media queries that now answer otherwise, none where those are most
    fn by_media(sheet: &Stylesheet, before: &[bool], now: &[bool]) -> Option<Self> {
        let moved = before.iter().zip(now).map(|(before, now)| before != now);
        let moved: Vec<bool> = moved.collect();
        let (own, of_browser) = moved.split_at_checked(sheet.media.len())?;
        if sheet.has_style_container_queries || of_browser.contains(&true) {
            return None;
        }
        let lists = sheet.media.iter().zip(own).filter(|(_, moved)| **moved);
        let lists: crate::hashing::HashSet<_> = lists.map(|(list, _)| Rc::as_ptr(list)).collect();
        let asks = |condition: &RuleCondition| match condition {
            RuleCondition::Media(list) => lists.contains(&Rc::as_ptr(list)),
            RuleCondition::TypedMedia { screen, print } => [screen, print]
                .iter()
                .any(|list| lists.contains(&Rc::as_ptr(list))),
            RuleCondition::Container(_) => false,
        };
        let rules = sheet
            .rules
            .iter()
            .filter(|rule| rule.conditions.iter().any(asks));
        let rules: Vec<Rule> = rules.cloned().collect();
        (rules.len() * 2 <= sheet.rules.len()).then(|| Self::of(rules, sheet.scope_chains.clone()))
    }

    fn of(rules: Vec<Rule>, scope_chains: Vec<Box<[Rc<ScopeBlock>]>>) -> Self {
        let mut declared = rules.iter().flat_map(|rule| rule.declarations.iter());
        let runs_on = declared.any(|declaration| {
            matches!(
                declaration.property.as_str(),
                "counter-reset" | "counter-increment" | "counter-set"
            )
        });
        let holds = |rule: &Rule| {
            let mut declared = rule.declarations.iter();
            declared.any(|declaration| {
                matches!(
                    declaration.property.as_str(),
                    "container" | "container-name" | "container-type"
                )
            })
        };
        let holding: Vec<usize> = (0..rules.len()).filter(|&at| holds(&rules[at])).collect();
        let mut declared = rules.iter().flat_map(|rule| rule.declarations.iter());
        let concerns_all = declared.any(|declaration| {
            ["--", "transition", "animation"]
                .iter()
                .any(|kind| declaration.property.starts_with(kind))
        });
        let (slotted, parts) = collect_shadow_selectors(&rules);
        let selectors = rules.iter().flat_map(|rule| rule.selectors.iter());
        let mut pseudos: Vec<_> = selectors
            .filter_map(|selector| selector.parts.last()?.compound.pseudo_element)
            .collect();
        pseudos.sort_unstable_by_key(|pseudo| pseudo.packed_key());
        pseudos.dedup();
        Self {
            index: RuleIndex::build(&rules, 0..rules.len()),
            trees: Vec::new(),
            pseudos,
            keyframes: false,
            concerns_all,
            containers: (!holding.is_empty()).then(|| RuleIndex::build_subset(&rules, &holding)),
            reaches_others: runs_on || !slotted.is_empty() || !parts.is_empty(),
            scope_chains,
            rules,
        }
    }

    // whether a selector among these matches the element, whatever the conditions around its
    // rule say
    fn names(&self, target: CascadeTarget<'_>) -> bool {
        self.names_by(&self.index, target)
    }

    fn names_by(&self, index: &RuleIndex, target: CascadeTarget<'_>) -> bool {
        let CascadeTarget {
            element,
            document,
            node,
            pseudo,
            state,
            ..
        } = target;
        let is_root = is_root_element(document, node, state);
        let bloom = element.class_bloom();
        let flags = active_state_flags(state);
        let ancestors = names_above(document, node);
        index.any_candidate(element, pseudo, is_root, |entry| {
            if !entry.passes_prefilter(bloom, &ancestors, flags) {
                return false;
            }
            let rule = &self.rules[entry.rule as usize];
            let selector = &rule.selectors[entry.selector_index()];
            if rule.scopes == 0 {
                return selector.matches_checked_element(element, document, node, pseudo, state);
            }
            let scopes = &self.scope_chains[rule.scopes as usize - 1];
            match_scoped_rule(scopes, selector, document, node, pseudo, state).is_some()
        })
    }
}

// whether two cascades say the same, though the rules may have moved in the sheet since
pub(super) fn alike(one: &Cascade, other: &Cascade) -> bool {
    fn ranked(cascade: &Cascade) -> Vec<(&str, Specificity, &str)> {
        let mut ranked: Vec<_> = cascade.iter().collect();
        ranked.sort_unstable_by_key(|&(name, &(rank, order, _))| (rank, order, name));
        let ranked = ranked.into_iter();
        ranked
            .map(|(name, (rank, _, value))| (name.as_str(), *rank, value.as_str()))
            .collect()
    }
    ranked(one) == ranked(other)
}

impl Stylesheet {
    // called on a sheet that is to stand where the other one stood
    pub(crate) fn succeed(&self, before: &Rc<Stylesheet>) {
        // one that styled nothing hands on what it was to carry over itself
        let unused = before.cascades.borrow().matching.is_none();
        let earlier = before.before.take().filter(|_| unused);
        let before = earlier.map_or_else(|| before.clone(), |earlier| earlier.before.clone());
        let changed = Changed::between(&before, self);
        if changed.is_some() {
            self.lineage.set(before.lineage.get());
        }
        *self.before.borrow_mut() = changed.map(|changed| Rc::new(Succession { before, changed }));
    }

    // a number that a sheet has in common with those it took over from, as what was worked out
    // under one stands under the next but for what the checks found
    pub(crate) fn lineage(&self) -> u64 {
        self.lineage.get()
    }

    // nothing is kept under this sheet any more, so the next takes nothing over
    pub(super) fn forget_succession(&self) {
        self.before.take();
        self.parts.take();
    }

    // whether the element may have the box or the part to show, by its own declarations where
    // they are known
    fn may_show(
        &self,
        document: &Document,
        (node, element): (NodeId, &Element),
        own: Option<&Cascade>,
        pseudo: PseudoElement,
        state: &StyleState,
    ) -> bool {
        let declares = |name: &str, value: Option<&str>| {
            own.is_none_or(|own| {
                own.iter().any(|(property, (.., declared))| {
                    let says = |value| declared.contains(value) || declared.contains("var(");
                    property == "all" || property.starts_with(name) && value.is_none_or(says)
                })
            })
        };
        match pseudo {
            PseudoElement::Before | PseudoElement::After => {
                self.may_generate(document, node, pseudo, state)
            }
            PseudoElement::Marker => declares("display", Some("list-item")),
            PseudoElement::Placeholder => matches!(element.name.as_str(), "input" | "textarea"),
            PseudoElement::SliderTrack | PseudoElement::SliderThumb => element.name == "input",
            PseudoElement::Selection => !state.text_selections.is_empty(),
            PseudoElement::Backdrop => state.top_layer.contains(&node),
            PseudoElement::ScrollbarBase
            | PseudoElement::Scrollbar
            | PseudoElement::ScrollbarTrack
            | PseudoElement::ScrollbarThumb
            | PseudoElement::ScrollbarCorner => {
                matches!(element.name.as_str(), "html" | "body") || declares("overflow", None)
            }
            PseudoElement::ViewTransition
            | PseudoElement::ViewTransitionGroup(_)
            | PseudoElement::ViewTransitionImagePair(_)
            | PseudoElement::ViewTransitionOld(_)
            | PseudoElement::ViewTransitionNew(_) => document.view_transition().is_some(),
            PseudoElement::Unrendered | PseudoElement::Unstyled => false,
            _ => true,
        }
    }

    // drops the cascades of the elements that rules which came, went or changed their mind name
    fn drop_named(
        &self,
        changed: &Changed,
        kept: &mut Cascades,
        dropped: &mut Dropped,
        document: &Document,
        state: &StyleState,
    ) {
        let mut pseudos = vec![(pseudo_cache_key(None), None)];
        pseudos.extend(kept.seen_pseudos.iter().map(|&p| (p.packed_key(), Some(p))));
        let names = |node, element, pseudo| {
            changed.names(CascadeTarget {
                element,
                document,
                node,
                pseudo,
                state,
                host_only: false,
            })
        };
        let named = |&(node, key): &(NodeId, u32)| {
            crate::host::between::pause();
            let Some(element) = document.element(node) else {
                return true;
            };
            let known = pseudos.iter().find(|(known, _)| *known == key);
            known.is_none_or(|&(_, pseudo)| names(node, element, pseudo))
        };
        // a page's own rules reach into a tree only by the parts it exposes
        let outside = |node| document.shadow_host(document.tree_root(node)).is_none();
        let own = kept.entries.keys().filter(|key| named(key));
        let around = kept.shadows.entries.keys();
        let around = around.filter(|key| outside(key.0) && named(key));
        for key in own.chain(around).copied().collect::<Vec<_>>() {
            let entry = kept.entries.remove(&key);
            let entry = entry.or_else(|| kept.shadows.entries.remove(&key));
            dropped.cascades.extend(entry.map(|entry| (key, entry)));
        }
        dropped.found.keyframes |= changed.keyframes;
        let taken = dropped.cascades.iter().map(|(key, _)| *key);
        let taken: crate::hashing::HashSet<_> = taken.collect();
        // the boxes and parts that no rule gave anything before were not asked for
        if !changed.pseudos.is_empty() {
            for (node, element) in document.connected_elements() {
                crate::host::between::pause();
                let own = (kept.entries.get(&(node, pseudo_cache_key(None))))
                    .map(|(_, cascade)| &**cascade);
                let mut new = changed.pseudos.iter().filter(|pseudo| {
                    let key = (node, pseudo.packed_key());
                    !kept.entries.contains_key(&key)
                        && !kept.shadows.entries.contains_key(&key)
                        && !taken.contains(&key)
                });
                if new.any(|&pseudo| {
                    self.may_show(document, (node, element), own, pseudo, state)
                        && names(node, element, Some(pseudo))
                }) {
                    dropped.found.elements.push(Restyled {
                        node,
                        extent: Extent::Contents,
                        custom: false,
                        passes_on: false,
                    });
                }
            }
        }
        if changed.concerns_all {
            let elements = document.connected_elements().map(|(node, _)| node);
            let unknown = elements.filter(|&node| {
                crate::host::between::pause();
                let key = (node, pseudo_cache_key(None));
                !kept.entries.contains_key(&key)
                    && !kept.shadows.entries.contains_key(&key)
                    && !taken.contains(&key)
                    && named(&key)
            });
            dropped.found.unknown.extend(unknown);
        }
        if changed.reaches_others {
            dropped.found.everything = true;
            for key in std::mem::take(&mut kept.sized_by_containers) {
                let sized = kept.entries.remove(&key);
                dropped.cascades.extend(sized.map(|entry| (key, entry)));
            }
            dropped.cascades.extend(kept.shadows.entries.drain());
        }
        if let Some(containers) = &changed.containers {
            let held = |&(node, element): &(NodeId, &Element)| {
                crate::host::between::pause();
                let target = CascadeTarget {
                    element,
                    document,
                    node,
                    pseudo: None,
                    state,
                    host_only: false,
                };
                changed.names_by(containers, target)
            };
            let holders = document.connected_elements().filter(held);
            let restyled = Rematched {
                alone: Vec::new(),
                whole: holders.map(|(node, _)| node).collect(),
            };
            kept.drop_rematched(restyled, document, dropped);
        }
    }

    // the same for the rules whose media queries answer otherwise than they did. says whether
    // it could tell which
    pub(super) fn drop_by_media(
        &self,
        (before, now): (&[bool], &[bool]),
        cascades: &mut Cascades,
        dropped: &mut Dropped,
        document: &Document,
        state: &StyleState,
    ) -> bool {
        let Some(changed) = Changed::by_media(self, before, now) else {
            return false;
        };
        crate::profile::count("kept: cascades dropped by a media query");
        self.drop_named(&changed, cascades, dropped, document, state);
        true
    }

    pub(super) fn carry_over(
        &self,
        cascades: &mut Cascades,
        dropped: &mut Dropped,
        document: &Document,
        state: &StyleState,
        pass: u64,
    ) -> bool {
        let Some(succession) = self.before.take() else {
            return false;
        };
        let Succession { before, changed } = &*succession;
        // what it kept stays with it while a page is drawn from it still
        let mut kept = before.cascades.borrow().clone();
        let Some(matching) = &mut kept.matching else {
            return false;
        };
        if matching.beside_sheets_version == document.beside_sheets_version() {
            // it moved for sheets, which are compared here text by text
            matching.rules_version = document.rules_version();
        }
        before.check_cascades(&mut kept, dropped, document, state, pass);
        self.drop_named(changed, &mut kept, dropped, document, state);
        let trees = changed.trees.iter().copied();
        let hosted = |root| Some([root, document.shadow_host(root)?.0]);
        let whole = trees.filter_map(hosted).flatten().collect();
        let restyled = Rematched {
            alone: Vec::new(),
            whole,
        };
        kept.drop_rematched(restyled, document, dropped);
        // sheets of shadow trees are kept by their text
        for (text, sheet) in before.shadow_sheets.borrow().iter() {
            let mut known = self.shadow_sheets.borrow_mut();
            known.entry(text.clone()).or_insert_with(|| sheet.clone());
        }
        // these go by a rule's place in the sheet
        kept.rule_sets.clear();
        kept.has_answers.follow(&moved_anchors(before, self));
        crate::profile::count("kept: cascades carried over");
        *cascades = kept;
        true
    }
}

#[cfg(test)]
mod tests {
    use crate::css::random_pages::{BOXES, Dice, on_a_fresh_page, page, seeds, styles};

    #[test]
    fn answers_of_has_go_with_what_was_asked_to_the_next_sheet() {
        let sheet = |texts: &[&'static str]| {
            super::Stylesheet::parse_parts(texts.iter().map(|text| (*text).into())).0
        };
        let (kept, gone, other) = (
            "main:has(> .open, i) { color: red }",
            "p:has(b) { color: blue }",
            "u:has(+ s) { color: lime }",
        );
        let moved = super::moved_anchors(&sheet(&[kept, gone, gone]), &sheet(&[other, kept, gone]));
        assert_eq!(moved[..4], [Some(1), Some(2), Some(3), None]);
        // those of the browser's own sheet come after
        let own = (4..).map(Some).take(moved.len() - 4);
        assert!(moved[4..].iter().copied().eq(own));
        let node = crate::dom::NodeId::from_raw(1);
        let mut answers = super::HasAnswers::default();
        for index in 0..4 {
            answers.note(node, index, Some(node), index as u64);
        }
        answers.follow(&moved);
        let known = [0, 1, 2, 3].map(|index| answers.of(node, index, 0).is_some());
        assert_eq!(known, [false, true, true, true]);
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

    #[test]
    fn the_runs_of_a_scripted_sheet_stand_around_a_new_rule() {
        let rules = (0..400).map(|n| format!(".rule-{n} {{ width: {n}px; content: '}}' }}"));
        let mut rules = rules.collect::<Vec<_>>();
        let text = rules.join("\n");
        let before = super::rule_runs(&text);
        assert_eq!(before.join("\n"), text);
        assert!(before.len() > 3, "{} runs", before.len());
        rules.insert(200, "@media print { b { color: red } }".to_string());
        let text = rules.join("\n");
        let now = super::rule_runs(&text);
        assert_eq!(now.join("\n"), text);
        let new = now.iter().filter(|run| !before.contains(run)).count();
        assert!(new <= 2, "{new} runs are new");
    }

    #[test]
    fn a_late_sheet_restyles_only_what_it_names() {
        let filler = "<section><b class='wide'></b><i></i></section>".repeat(60);
        let mut browser = page(&format!(
            "<style>b {{ display: block; height: 4px }} .wide {{ width: 50px }}
                i {{ width: 1px }} section i {{ width: 2px }} section {{ padding: 1px }}
                .a {{ top: 1px }} .b {{ top: 1px }}</style>
            <div><b id='one' class='wide'></b><b id='two' class='wide late'></b></div>{filler}"
        ));
        let mut widths = |script: &str| {
            let read = "one.offsetWidth + ',' + two.offsetWidth";
            browser
                .evaluate_script(&format!("{script}; {read}"))
                .unwrap()
        };
        assert_eq!(widths("0"), "50,50");
        let calls = counted(|| {
            let late = "var late = document.createElement('style');
                late.textContent = '.late { width: 21px }'; document.head.append(late)";
            assert_eq!(widths(late), "50,21");
            assert_eq!(widths("late.disabled = true"), "50,50");
            assert_eq!(widths("late.disabled = false"), "50,21");
            assert_eq!(widths("late.textContent = '#one { width: 9px }'"), "9,50");
            assert_eq!(widths("late.remove()"), "50,50");
        });
        assert_eq!(calls("kept: all cascades dropped"), 0);
        assert_eq!(calls("kept: cascades carried over"), 5);
        // a recheck build works every kept cascade out again to compare
        assert!(
            cfg!(feature = "recheck") || calls("style: cascade") < 40,
            "worked out {}",
            calls("style: cascade")
        );
    }

    #[test]
    fn a_late_sheet_makes_the_boxes_it_names() {
        let mut browser = page(
            "<style>b, i { display: block; height: 4px } .p { top: 1px } .q { top: 1px } .r { top: 1px }
                li, p { list-style: inside; font-size: 10px }</style>
            <b id='one'></b><i id='two'></i><div><li id='three'><u id='mark'>x</u></li></div><p id='four'>x</p>
            <style id='own'>.p { left: 1px } .q { left: 1px } .r { left: 1px } .s { left: 1px }</style>",
        );
        let mut heights = |script: &str| {
            let read = "[one.scrollHeight, two.scrollHeight, four.offsetHeight > 30 || mark.offsetLeft > 90].join()";
            browser
                .evaluate_script(&format!("{script}; {read}"))
                .unwrap()
        };
        assert_eq!(heights("0"), "4,4,false");
        let box_of = "::before { content: ''; display: block; height: 50px }";
        let late = format!(
            "var late = document.createElement('style');
            late.textContent = \"#one{box_of}\"; document.head.append(late)"
        );
        assert_eq!(heights(&late), "50,4,false");
        assert_eq!(heights("late.remove()"), "4,4,false");
        let rule = format!(
            "own.sheet.insertRule(\"#two{}\", 0)",
            box_of.replace("before", "after")
        );
        assert_eq!(heights(&rule), "4,50,false");
        assert_eq!(heights("own.sheet.deleteRule(0)"), "4,4,false");
        let rule = "own.sheet.insertRule('#three::marker { content: \"mmmmmmmmmmmmmmmmmm\" }', 0)";
        assert_eq!(heights(rule), "4,4,true");
        assert_eq!(heights("own.sheet.deleteRule(0)"), "4,4,false");
        let rule = "own.sheet.insertRule('#four::first-letter { font-size: 60px }', 0)";
        assert_eq!(heights(rule), "4,4,true");
    }

    fn plain_rule(dice: &mut Dice) -> String {
        let subject = dice.pick(&[
            ".a",
            ".b",
            ".c",
            ".d",
            "b",
            "i",
            "*",
            "#n3",
            "[title]",
            "p > .a",
            ".b + .c",
            ".d ~ i",
            ".a:has(.c)",
            "p:has(+ p)",
            ":is(.a, .b):not(.c)",
            ".a::before",
            ".b::after",
            "p .d",
            "x-host",
            "x-host::part(knob)",
            "div:nth-child(2) b",
            ":root",
            "body",
            ".c::before",
            "b::after",
            "#n6::before",
            ".d::first-letter",
            "p::marker",
            "u",
            ":first-child",
        ]);
        let declared = dice.pick(&[
            "width: 11px",
            "width: 12px",
            "width: 13px !important",
            "height: 5px",
            "height: 6px",
            "color: red",
            "color: green",
            "--gap: 3px",
            "--gap: 4px",
            "padding-left: var(--gap)",
            "content: 'x'",
            "content: 'yy'",
            "width: revert-layer",
            "display: block",
            "display: list-item",
            "container-type: inline-size",
            "margin: 1px 2px",
            "margin-left: 7px",
            "all: unset",
            "animation: held 9s paused",
            "counter-increment: n",
            "content: counter(n)",
            "position: absolute",
            "float: left",
            "font-size: 20px",
            "box-sizing: border-box",
            "box-sizing: inherit",
        ]);
        format!("{subject} {{ {declared} }}")
    }

    fn rule(dice: &mut Dice) -> String {
        let rule = plain_rule(dice);
        match dice.below(14) {
            0 => format!("@media (min-width: 1px) {{ {rule} }}"),
            1 => format!("@media (max-width: 1px) {{ {rule} }}"),
            2 => format!("@layer low {{ {rule} }}"),
            3 => format!("@layer high {{ {rule} }}"),
            4 => format!("@layer {{ {rule} }}"),
            5 => format!("@layer high, low; {rule}"),
            // what moves by the size of a container starts with the frame after it is known
            6 if !rule.contains("animation") => {
                format!("@container (min-width: 20px) {{ {rule} }}")
            }
            7 => format!("@scope (p) to (.d) {{ {rule} }}"),
            8 => {
                let wide = 40 + dice.below(3);
                format!("@keyframes held {{ from, to {{ width: {wide}px }} }} {rule}")
            }
            _ => rule,
        }
    }

    fn sheet(dice: &mut Dice, rules: usize) -> String {
        let rules = (0..rules).map(|_| rule(dice)).collect::<Vec<_>>();
        rules.join("\n")
    }

    // what the page is made of, so another that never knew a different sheet can be made alike
    struct Model {
        sheets: Vec<String>,
        classes: Vec<String>,
        // the rules of a sheet script writes into, after all others
        written: Vec<String>,
    }

    impl Model {
        const BIG: &str = "b, i { display: inline-block; width: 30px; height: 3px }
            p { display: block; margin: 2px } div { width: 90px } .q1 { top: 1px }
            .q2 { top: 1px } .q3 { top: 1px } .q4 { top: 1px } .q5 { top: 1px }
            .q6 { top: 1px } .q7 { top: 1px } .q8 { top: 1px } .q9 { top: 1px }";

        fn html(&self) -> String {
            let styles = self.sheets.iter();
            let styles: String = styles.map(|css| format!("<style>{css}</style>")).collect();
            let written = self.written.join("\n");
            let class = |n: usize| &self.classes[n];
            format!(
                "{styles}<style id=written>{written}</style><main><div><p id=n0 class='{}'><b id=n1 class='{}'>b</b><i id=n2 \
                class='{}'>i</i></p><p id=n3 class='{}'><b id=n4 class='{}' title=t></b></p></div>\
                <div><i id=n5 class='{}'>i</i><b id=n6 class='{}'><i id=n7 class='{}'></i></b>\
                <x-host id=n8 class='{}'><template shadowrootmode=open><style>u {{ width: 5px; \
                display: block }}</style><u part=knob>u</u><slot></slot></template>\
                <b id=n9 class='{}'>s</b></x-host></div></main>",
                class(0),
                class(1),
                class(2),
                class(3),
                class(4),
                class(5),
                class(6),
                class(7),
                class(8),
                class(9)
            )
        }

        // changes the model and says how a script makes the page follow
        fn step(&mut self, dice: &mut Dice) -> String {
            let nth = |n: usize| format!("document.querySelectorAll('main ~ style, style')[{n}]");
            // the page's own reset stands before these
            let at = dice.below(self.sheets.len());
            match dice.below(8) {
                6 => {
                    let at = dice.below(self.written.len());
                    let rule = plain_rule(dice);
                    self.written.insert(at, rule.clone());
                    format!("written.sheet.insertRule({rule:?}, {at})")
                }
                7 => {
                    let at = dice.below(self.written.len());
                    self.written.remove(at);
                    format!("written.sheet.deleteRule({at})")
                }
                0 | 1 => {
                    let count = 1 + dice.below(3);
                    let css = sheet(dice, count);
                    self.sheets.insert(at, css.clone());
                    format!(
                        "var s = document.createElement('style'); s.textContent = {css:?}; {}.before(s)",
                        nth(at + 1)
                    )
                }
                2 if self.sheets.len() > 3 => {
                    self.sheets.remove(at);
                    format!("{}.remove()", nth(at + 1))
                }
                3 => {
                    let count = 1 + dice.below(3);
                    self.sheets[at] = sheet(dice, count);
                    format!("{}.textContent = {:?}", nth(at + 1), self.sheets[at])
                }
                _ => {
                    let node = dice.below(self.classes.len());
                    let class = dice.pick(&["a", "b", "c", "d", "a c", "b d", ""]);
                    self.classes[node] = class.to_string();
                    format!("n{node}.className = {class:?}")
                }
            }
        }
    }

    #[test]
    fn pages_whose_sheets_come_and_go_look_like_ones_that_had_them_all_along() {
        for seed in seeds(8) {
            let styles = styles(seed % 2 == 0);
            let mut dice = Dice(0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(seed));
            let mut model = Model {
                sheets: vec![
                    Model::BIG.to_string(),
                    sheet(&mut dice, 3),
                    sheet(&mut dice, 2),
                ],
                classes: (0..10)
                    .map(|_| dice.pick(&["a", "b", "c", "d", ""]).to_string())
                    .collect(),
                written: (0..160)
                    .map(|n| match n % 40 {
                        0 => plain_rule(&mut dice),
                        _ => format!(".unused-{n} {{ margin-left: {n}px }}"),
                    })
                    .collect(),
            };
            let mut live = page(&model.html());
            let mut done = Vec::new();
            for _ in 0..12 {
                done.push(model.step(&mut dice));
                live.evaluate_script(done.last().unwrap()).unwrap();
                // sheets can follow each other with nothing, styles or boxes read in between
                let looks = match dice.below(4) {
                    0 => continue,
                    1 => [&styles[..], BOXES],
                    2 => [BOXES, &styles[..]],
                    _ => [&styles[..], &styles[..]],
                };
                let looks = looks.map(str::to_string);
                let same = looks.clone();
                let fresh = on_a_fresh_page(model.html(), move |page| {
                    same.map(|look| page.evaluate_script(&look).unwrap())
                });
                for (look, fresh) in looks.iter().zip(fresh) {
                    let seen = live.evaluate_script(look).unwrap();
                    for (seen, known) in seen.lines().zip(fresh.lines()) {
                        assert_eq!(seen, known, "seed {seed} after {done:#?}\n{}", model.html());
                    }
                }
            }
        }
    }
}
