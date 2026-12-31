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
        let Some(Ok(_)) = next_css_item(text, &mut cursor) else {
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

// what a sheet took the place of, and what came or went between the two
#[derive(Debug)]
pub(crate) struct Succession {
    before: Rc<Stylesheet>,
    changed: Changed,
}

// the rules of the texts that came or went
#[derive(Debug)]
struct Changed {
    rules: Vec<Rule>,
    scope_chains: Vec<Box<[Rc<ScopeBlock>]>>,
    index: RuleIndex,
    // those that declare a custom property, and whether there is one
    custom: Option<RuleIndex>,
    // ::part() and ::slotted() style elements by what stands around them
    across_trees: bool,
    names_containers: bool,
    // keyframes came or went, or what else a style can call by a name
    keyframes: bool,
    called_by_name: bool,
    // counters run on through the elements after the one that moves them
    counters: bool,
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
            joined.append(text, 0);
        }
        let rules = joined.rules;
        let declaring = |found: &dyn Fn(&str) -> bool| {
            let declared = rules.iter().enumerate().filter(|(_, rule)| {
                (rule.declarations.iter()).any(|declaration| found(&declaration.property))
            });
            declared.map(|(index, _)| index).collect::<Vec<_>>()
        };
        let custom = declaring(&|name| name.starts_with("--"));
        let containers =
            declaring(&|name| matches!(name, "container" | "container-name" | "container-type"));
        let counters = declaring(&|name| {
            matches!(name, "counter-reset" | "counter-increment" | "counter-set")
        });
        let (slotted, parts) = collect_shadow_selectors(&rules);
        let (old, new) = (before.tree_styles.as_ref(), now.tree_styles.as_ref());
        let roots = old.into_iter().chain(new).flat_map(HashMap::keys);
        let sheets = |of: Option<&HashMap<NodeId, Vec<String>>>, root| of?.get(root).cloned();
        let trees = roots.filter(|root| sheets(old, root) != sheets(new, root));
        Some(Self {
            index: RuleIndex::build(&rules, 0..rules.len()),
            custom: (!custom.is_empty()).then(|| RuleIndex::build_subset(&rules, &custom)),
            across_trees: !slotted.is_empty() || !parts.is_empty(),
            names_containers: !containers.is_empty(),
            counters: !counters.is_empty(),
            trees: trees.copied().collect(),
            keyframes: !joined.keyframes.is_empty(),
            called_by_name: !joined.position_tries.is_empty()
                || !joined.counter_styles.is_empty()
                || !joined.registered_properties.is_empty(),
            scope_chains: joined.scope_chains,
            rules,
        })
    }

    // whether a selector among these matches the element, whatever the conditions around its
    // rule say
    fn names(&self, index: &RuleIndex, target: CascadeTarget<'_>) -> bool {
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
        let ancestors = ancestor_bloom(document, node);
        index.any_candidate(element, pseudo, is_root, |entry| {
            if !entry.passes_prefilter(bloom, ancestors, flags) {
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

    // the elements of the page these name, themselves or by a pseudo-element
    fn named(&self, index: &RuleIndex, document: &Document, state: &StyleState) -> Vec<NodeId> {
        let pseudos = [
            None,
            Some(PseudoElement::Before),
            Some(PseudoElement::After),
        ];
        let others = index.by_pseudo.keys().map(|&pseudo| Some(pseudo));
        let backdrop = index
            .backdrop
            .is_some()
            .then_some(Some(PseudoElement::Backdrop));
        let asked = pseudos
            .into_iter()
            .chain(others)
            .chain(backdrop)
            .collect::<Vec<_>>();
        let elements = document.connected_elements();
        elements
            .filter(|&(node, element)| {
                asked.iter().any(|&pseudo| {
                    self.names(
                        index,
                        CascadeTarget {
                            element,
                            document,
                            node,
                            pseudo,
                            state,
                            host_only: false,
                        },
                    )
                })
            })
            .map(|(node, _)| node)
            .collect()
    }
}

impl Succession {
    // what a write reaches is told by the sheet that styled the page until now
    pub(crate) fn before(&self) -> &Stylesheet {
        &self.before
    }

    // the elements whose styles the new sheet may make differ, or none where that can be any
    pub(crate) fn restyled(&self, document: &Document, state: &StyleState) -> Option<Vec<NodeId>> {
        let Changed {
            index,
            across_trees,
            names_containers,
            called_by_name,
            counters,
            ..
        } = &self.changed;
        if *across_trees || *names_containers || *called_by_name || *counters {
            return None;
        }
        let mut restyled = self.changed.named(index, document, state);
        if self.changed.keyframes {
            restyled.extend(state.animation_clocks.keys());
        }
        restyled.extend(self.trees_and_hosts(document));
        Some(restyled)
    }

    pub(crate) fn changes_keyframes(&self) -> bool {
        self.changed.keyframes
    }

    // the same for their custom properties
    pub(super) fn custom_properties_restyled(
        &self,
        document: &Document,
        state: &StyleState,
    ) -> Option<Vec<NodeId>> {
        let changed = &self.changed;
        if changed.names_containers || changed.called_by_name {
            return None;
        }
        let mut restyled = self.trees_and_hosts(document);
        if let Some(custom) = &changed.custom {
            if changed.across_trees {
                return None;
            }
            restyled.extend(changed.named(custom, document, state));
        }
        Some(restyled)
    }

    fn trees_and_hosts(&self, document: &Document) -> Vec<NodeId> {
        let trees = self.changed.trees.iter().copied();
        let hosted = |root| Some([root, document.shadow_host(root)?.0]);
        trees.filter_map(hosted).flatten().collect()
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
        *self.before.borrow_mut() = changed.map(|changed| Rc::new(Succession { before, changed }));
    }

    // what changed since the sheet something was worked out under, where that is known
    pub(crate) fn succeeded(&self, sheet: u64) -> Option<Rc<Succession>> {
        let succession = self.before.borrow();
        succession
            .as_ref()
            .filter(|last| last.before.identity == sheet)
            .cloned()
    }

    // nothing is kept under the sheet before this one any more
    pub(crate) fn forget_before(&self) {
        self.before.take();
    }

    // nor under this one, so the next takes nothing over
    pub(super) fn forget_succession(&self) {
        self.before.take();
        self.parts.take();
    }

    pub(super) fn carry_over(
        &self,
        cascades: &mut Cascades,
        document: &Document,
        state: &StyleState,
        pass: u64,
    ) -> bool {
        let Some(succession) = self.before.borrow().clone() else {
            return false;
        };
        let Succession { before, changed } = &*succession;
        // what it kept stays with it, for a transition to start from
        let mut kept = before.cascades.borrow().clone();
        let Some(matching) = &mut kept.matching else {
            return false;
        };
        if matching.beside_sheets_version == document.beside_sheets_version() {
            // it moved for sheets, which are compared here text by text
            matching.rules_version = document.rules_version();
        }
        before.check_cascades(&mut kept, document, state, pass);
        let mut pseudos = vec![(0, None)];
        pseudos.extend(kept.seen_pseudos.iter().map(|&p| (p.packed_key(), Some(p))));
        let named = |node: NodeId, key: u32| {
            let Some(element) = document.element(node) else {
                return true;
            };
            let Some(&(_, pseudo)) = pseudos.iter().find(|(known, _)| *known == key) else {
                return true;
            };
            let target = CascadeTarget {
                element,
                document,
                node,
                pseudo,
                state,
                host_only: false,
            };
            changed.names(&changed.index, target)
        };
        kept.entries.retain(|&(node, key), _| !named(node, key));
        if changed.trees.is_empty() && !changed.across_trees {
            // a page's own rules reach into a tree only by the parts it exposes
            let outside = |node| document.shadow_host(document.tree_root(node)).is_none();
            let shadows = &mut kept.shadows.entries;
            shadows.retain(|&(node, key), _| !outside(node) || !named(node, key));
        } else {
            kept.shadows = ShadowCascades::default();
        }
        if changed.names_containers {
            for key in std::mem::take(&mut kept.sized_by_containers) {
                kept.entries.remove(&key);
                kept.shadows.entries.remove(&key);
            }
        }
        // sheets of shadow trees are kept by their text
        for (text, sheet) in before.shadow_sheets.borrow().iter() {
            let mut known = self.shadow_sheets.borrow_mut();
            known.entry(text.clone()).or_insert_with(|| sheet.clone());
        }
        // these go by a rule's place in the sheet
        kept.rule_sets.clear();
        kept.has_answers.clear();
        crate::profile::count("kept: cascades carried over");
        *cascades = kept;
        true
    }
}

#[cfg(test)]
mod tests {
    use crate::navigation::{Browser, ResourceBundle};

    fn page(body: &str) -> Browser {
        let mut resources = ResourceBundle::default();
        // the text of a sheet stays as it was when script writes into it
        let reset = "body { margin: 0 } head, style { display: none !important }";
        let page = format!("<!doctype html><style>{reset}</style>{body}");
        resources
            .insert("/index.html", "text/html; charset=utf-8", page.into_bytes())
            .expect("the page should be accepted");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("the page should load");
        browser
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

    struct Dice(u64);

    impl Dice {
        fn below(&mut self, sides: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % sides as u64) as usize
        }

        fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
            from[self.below(from.len())]
        }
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

    const STYLES: &str = "(() => {
        const seen = [];
        const read = (node, pseudo) => {
            const style = getComputedStyle(node, pseudo);
            const names = ['width', 'height', 'color', 'padding-left', 'content', 'display',
                'margin-left', 'margin-top', '--gap', 'container-type', 'animation-name', 'top'];
            seen.push((node.id || node.localName) + (pseudo || '') + ' '
                + names.map(name => style.getPropertyValue(name)).join('|'));
        };
        for (const node of document.querySelectorAll('html, body, main, main *')) {
            read(node); read(node, '::before'); read(node, '::after');
            if (node.shadowRoot) for (const inner of node.shadowRoot.querySelectorAll('u')) read(inner);
        }
        seen.push('moving ' + document.getAnimations().length);
        return seen.join('\\n');
    })()";

    const BOXES: &str = "Array.from(document.querySelectorAll('body, main, main *'), node => {
        const { x, y, width, height } = node.getBoundingClientRect();
        return [node.id || node.localName, x, y, width, height].join(' ');
    }).join('\\n')";

    // what fresh pages look like, each laid out on a thread that keeps nothing of the others
    fn fresh_looks(html: String, looks: [&'static str; 2]) -> [String; 2] {
        let looking = std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(move || {
                let mut page = page(&html);
                looks.map(|look| page.evaluate_script(look).unwrap())
            });
        looking.unwrap().join().unwrap()
    }

    #[test]
    fn pages_whose_sheets_come_and_go_look_like_ones_that_had_them_all_along() {
        for seed in 1..=6 {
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
                    1 => [STYLES, BOXES],
                    2 => [BOXES, STYLES],
                    _ => [STYLES, STYLES],
                };
                let fresh = fresh_looks(model.html(), looks);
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
