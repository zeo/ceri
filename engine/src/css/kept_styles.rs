// the styles that scripts read, kept from one read to the next. a write, a tick of the clock or
// a picture that came changes a few of them, and the checks of the cascades tell which

use super::*;

#[derive(Default)]
pub(crate) struct KeptStyles(pub(super) StyleMemo, ContentMemo);

// what an element inherits from, and its style, where nothing in them moves
pub(super) struct Known {
    inputs: (*const Stylesheet, *const StyleState),
    environment: LayoutEnvironment,
    zero_font: UnitFont,
    style: Rc<Style>,
    font_size: f32,
    text: SharedText,
}

// what an element declares. a script that copies a style reads each of its properties by itself
pub(super) struct Declared {
    inputs: (*const Stylesheet, *const StyleState),
    environment: LayoutEnvironment,
    values: Rc<BTreeMap<String, String>>,
}

// enough for an element and those around it, as each map is some kilobytes
const MOST_DECLARED: usize = 256;

// runs with the kept styles as the memo and keeps what the run adds; the caller has them follow
// whatever changed since, and hands the same state each run, as the memo knows a state by its
// address
pub(crate) fn with_kept_styles<R>(kept: &mut KeptStyles, run: impl FnOnce() -> R) -> R {
    let guard = memoize_styles();
    STYLE_MEMO.with(|memo| *memo.borrow_mut() = Some(std::mem::take(&mut kept.0)));
    CONTENT_MEMO.with(|memo| *memo.borrow_mut() = Some(std::mem::take(&mut kept.1)));
    let result = run();
    kept.0 = STYLE_MEMO
        .with(|memo| memo.borrow_mut().take())
        .unwrap_or_default();
    kept.1 = CONTENT_MEMO
        .with(|memo| memo.borrow_mut().take())
        .unwrap_or_default();
    drop(guard);
    result
}

// whether a style worked out under one state stands under the other but for what moves, the
// pictures, the custom properties, and what only selectors ask
fn alike(one: &StyleState, other: &StyleState) -> bool {
    let rest = |state: &StyleState| StyleState {
        hovered: None,
        scroll_offsets: Shared::default(),
        text_selections: Shared::default(),
        clock: 0,
        transitions: Shared::default(),
        custom_properties: Shared::default(),
        image_sizes: Shared::default(),
        pictures: Shared::default(),
        animation_clocks: Shared::default(),
        script_animations: Shared::default(),
        revealed: Shared::default(),
        ..state.clone()
    };
    rest(one) == rest(other)
}

// the keys whose values differ between two maps
fn differing<'a, K: Ord + Copy, V>(
    one: &'a BTreeMap<K, V>,
    other: &'a BTreeMap<K, V>,
    same: impl Fn(&V, &V) -> bool + 'a,
) -> impl Iterator<Item = K> + 'a {
    let gone = one.keys().filter(|key| !other.contains_key(key));
    let new = (other.iter())
        .filter(move |&(key, value)| !one.get(key).is_some_and(|was| same(was, value)));
    gone.chain(new.map(|(key, _)| key)).copied()
}

// whether the style attribute of something an element holds, or shows in a slot, takes on how the
// element is painted
pub(crate) fn paint_is_taken_on(document: &Document, node: NodeId) -> bool {
    let takes_on = |&node: &NodeId| {
        let inline = document.attribute(node, "style");
        inline.is_some_and(|value| contains_ascii_ci(value, b"inherit"))
    };
    document.children(node).iter().any(takes_on)
        || document.has_shadow_roots() && document.flat_children(node).iter().any(takes_on)
}

// the elements whose styles a change can touch
#[derive(Default)]
struct Touched {
    alone: crate::hashing::HashSet<NodeId>,
    // and all that inherits from them
    below: crate::hashing::HashSet<NodeId>,
}

impl Touched {
    fn note_moving(&mut self, before: &StyleState, now: &StyleState) {
        let mut noted = |state: &StyleState| {
            let playing = state.transitions.keys().map(|(node, _)| node);
            let playing = playing.chain(state.animation_clocks.keys());
            let playing = playing.chain(state.script_animations.keys());
            self.below.extend(playing);
        };
        if before.clock != now.clock
            || before.transitions != now.transitions
            || before.animation_clocks != now.animation_clocks
            || before.script_animations != now.script_animations
        {
            noted(before);
            noted(now);
        }
    }

    fn note_custom_properties(&mut self, before: &StyleState, now: &StyleState) {
        let (before, now) = (&before.custom_properties, &now.custom_properties);
        if before.id() == now.id() {
            return;
        }
        let gone = before.keys().filter(|node| !now.contains_key(node));
        let new = now.iter().filter(|&(node, map)| {
            !(before.get(node)).is_some_and(|was| Rc::ptr_eq(was, map) || was == map)
        });
        self.below.extend(gone.chain(new.map(|(node, _)| node)));
    }

    // whether the element inherits from one that is touched with all below or from none in the
    // page, asked of each element above once
    fn holds(&self, document: &Document, node: NodeId, known: &mut HashMap<NodeId, bool>) -> bool {
        let mut passed = Vec::new();
        let mut around = Some(node);
        let held = loop {
            let Some(at) = around else {
                break passed.last() != Some(&document.root());
            };
            if let Some(&held) = known.get(&at) {
                break held;
            }
            passed.push(at);
            if self.below.contains(&at) {
                break true;
            }
            around = document.event_parent(at);
        };
        known.extend(passed.into_iter().map(|node| (node, held)));
        held
    }

    fn spares(&self, document: &Document, relisted: bool) -> impl FnMut(NodeId) -> bool {
        let untouched = self.alone.is_empty() && self.below.is_empty() && !relisted;
        let mut held = HashMap::default();
        move |node| {
            untouched || !self.alone.contains(&node) && !self.holds(document, node, &mut held)
        }
    }
}

impl KeptStyles {
    // drops the styles that what came since can have changed and leaves the rest to the sheet and
    // the state as they are now, the state being put in the place of the last one. says whether
    // it could tell; the check is the last one before, and the stamp that of the writes
    pub(crate) fn follow(
        &mut self,
        sheet: &Stylesheet,
        document: &Document,
        [before, now]: [&StyleState; 2],
        (check, stamp): (u64, u64),
    ) -> bool {
        if !alike(before, now) || sheet.may_read_written(document, stamp) {
            return false;
        }
        let found = sheet.restyled_since(check);
        if found.everything {
            return false;
        }
        let mut touched = Touched::default();
        let paints_below = sheet.inherits_paint_anywhere();
        for &Restyled { node, extent, .. } in &found.elements {
            let stays =
                extent == Extent::Paint && !paints_below && !paint_is_taken_on(document, node);
            match stays {
                true => touched.alone.insert(node),
                false => touched.below.insert(node),
            };
        }
        touched.below.extend(found.whole);
        touched.below.extend(found.unknown);
        let written = document.replaced_since(stamp);
        touched.below.extend(written.placed);
        touched.alone.extend(written.own);
        let pictures = differing(&before.image_sizes, &now.image_sizes, |was, is| was == is);
        touched.alone.extend(pictures);
        touched.note_custom_properties(before, now);
        // a style says itself that it moves, and so does one that takes after another that does
        let ticked = before.clock <= now.clock
            && before.transitions == now.transitions
            && before.animation_clocks == now.animation_clocks
            && before.script_animations == now.script_animations;
        if !ticked {
            touched.note_moving(before, now);
        }

        self.1.clear();
        let StyleMemo {
            entries,
            shared,
            known: elements,
            declared,
        } = &mut self.0;
        let moved = before.clock != now.clock;
        let relisted = !written.relisted.is_empty();
        let mut stands = touched.spares(document, relisted);
        let sheet = std::ptr::from_ref(sheet);
        entries.retain(|&(node, _), slot| {
            let moving = |(_, _, wake, moving, _): &MemoizedStyle| {
                *moving != Moves::Nothing || wake.is_some()
            };
            // what one in motion hands down gives those in it a style for each moment
            let many = slot.as_slice().len() > 1;
            let gone = moved && (many || slot.as_slice().iter().any(moving));
            if gone || !stands(node) {
                return false;
            }
            for (inputs, ..) in slot.as_mut_slice() {
                inputs.stylesheet = sheet;
            }
            true
        });
        drop(stands);
        // those that moved are held by nothing else
        shared.retain(|_, slot| slot.forget_unused());
        if ticked {
            touched.note_moving(before, now);
        }
        let mut stands = touched.spares(document, relisted);
        elements.retain(|&node, known| {
            known.inputs.0 = sheet;
            stands(node)
        });
        declared.retain(|&node, known| {
            known.inputs.0 = sheet;
            stands(node)
        });
        if shared.len() > entries.len() + 256 {
            shared.clear();
        }
        true
    }

    #[cfg(feature = "recheck")]
    pub(crate) fn recheck(&self, sheet: &Stylesheet, document: &Document, state: &StyleState) {
        for (&node, known) in &self.0.known {
            let _environment = use_layout_environment(known.environment);
            let _styles = memoize_styles();
            let fresh = sheet.computed_style(document, node, state);
            assert_eq!(
                fresh,
                Some((*known.style, known.font_size)),
                "a kept computed style of {node:?} went stale"
            );
        }
        for (&node, declared) in &self.0.declared {
            let _environment = use_layout_environment(declared.environment);
            let _styles = memoize_styles();
            let fresh = sheet.declared_values(StyleContext {
                document,
                node,
                pseudo: None,
                parent_font_size: 16.0,
                parent_color: Color::BLACK,
                parent_weight: FontWeight::NORMAL,
                parent_text: SharedText::default(),
                state,
            });
            assert_eq!(
                fresh, *declared.values,
                "the kept declarations of {node:?} went stale"
            );
        }
    }
}

impl Stylesheet {
    // what an element declares, kept as long as its style would be
    pub(super) fn kept_declarations(
        &self,
        context: StyleContext<'_>,
    ) -> Rc<BTreeMap<String, String>> {
        if context.pseudo.is_some() {
            return Rc::new(self.declared_values(context));
        }
        let node = context.node;
        let inputs = (std::ptr::from_ref(self), std::ptr::from_ref(context.state));
        let environment = layout_environment();
        let known = STYLE_MEMO.with(|memo| {
            let memo = memo.borrow();
            let known = memo.as_ref()?.declared.get(&node)?;
            let stands = known.inputs == inputs && known.environment == environment;
            stands.then(|| known.values.clone())
        });
        known.unwrap_or_else(|| {
            let values = Rc::new(self.declared_values(context));
            STYLE_MEMO.with(|memo| {
                let mut memo = memo.borrow_mut();
                let Some(StyleMemo { declared, .. }) = memo.as_mut() else {
                    return;
                };
                if declared.len() >= MOST_DECLARED {
                    declared.clear();
                }
                let values = values.clone();
                declared.insert(
                    node,
                    Declared {
                        inputs,
                        environment,
                        values,
                    },
                );
            });
            values
        })
    }

    // an element's style and its font size in pixels
    pub(crate) fn computed_style(
        &self,
        document: &Document,
        node: NodeId,
        state: &StyleState,
    ) -> Option<(Style, f32)> {
        let (style, font_size, _) = self.computed_with_text(document, node, state)?;
        Some((*style, font_size))
    }

    // the same with what the text in it inherits
    pub(crate) fn computed_with_text(
        &self,
        document: &Document,
        node: NodeId,
        state: &StyleState,
    ) -> Option<(Rc<Style>, f32, SharedText)> {
        document.element(node)?;
        let inputs = (std::ptr::from_ref(self), std::ptr::from_ref(state));
        let (environment, zero_font) = (layout_environment(), ZERO_FONT.with(std::cell::Cell::get));
        let (mut font_size, mut color) = (state.font_sizes.initial(), Color::BLACK);
        let (mut weight, mut text) = (FontWeight::NORMAL, SharedText::default());
        let mut computed = None;
        // a shadow tree inherits from its host, and a slotted element from its slot
        let mut chain = Vec::new();
        let mut around = Some(node);
        while let Some(current) = around {
            if document.element(current).is_some() {
                let known = STYLE_MEMO.with(|memo| {
                    let memo = memo.borrow();
                    let known = memo.as_ref()?.known.get(&current)?;
                    let stands = known.inputs == inputs
                        && known.environment == environment
                        && known.zero_font == zero_font
                        && !is_asked_moving(node);
                    stands.then(|| (known.style.clone(), known.font_size, known.text.clone()))
                });
                if let Some((style, size, inherited)) = known {
                    (font_size, color, weight) = (size, style.color, style.font_weight);
                    text = inherited;
                    computed = Some(style);
                    break;
                }
                chain.push(current);
            }
            around = document.event_parent(current);
        }
        let mut still = true;
        for current in chain.into_iter().rev() {
            let _containers =
                push_container_env_from_map(document.ancestors(current), &state.container_sizes);
            let (reported, outer) = (moment_reports(), ANIMATION_WAKE.with(std::cell::Cell::take));
            let style = self.style_for_rc(StyleContext {
                document,
                node: current,
                pseudo: None,
                parent_font_size: font_size,
                parent_color: color,
                parent_weight: weight,
                parent_text: text.clone(),
                state,
            });
            let wake = ANIMATION_WAKE.with(|own| own.replace(outer));
            if let Some(delay) = wake {
                note_animation_wake(delay);
            }
            still &= moment_reports() == reported && wake.is_none();
            font_size = style
                .font_size
                .resolve(font_size, font_size)
                .unwrap_or(font_size)
                .max(0.0);
            color = style.color;
            weight = style.font_weight;
            text = text.child(&style);
            if still && !is_asked_moving(current) {
                STYLE_MEMO.with(|memo| {
                    if let Some(memo) = memo.borrow_mut().as_mut() {
                        let known = Known {
                            inputs,
                            environment,
                            zero_font,
                            style: style.clone(),
                            font_size,
                            text: text.clone(),
                        };
                        memo.known.insert(current, known);
                    }
                });
            }
            computed = Some(style);
        }
        computed.map(|style| (style, font_size, text))
    }
}

#[cfg(test)]
mod tests {
    use crate::css::random_pages::page;

    #[test]
    fn what_takes_on_how_the_element_around_it_is_painted_follows_it() {
        let mut browser = page(
            "<div id=p style='background-color: red; outline: 1px solid red'>
                <b id=c style='background-color: inherit'><i id=d style='background: inherit'></i></b>
                <x-a id=h><template shadowrootmode=open><style>:host, u { background: inherit }</style>
                    <u></u><slot style='background: inherit'></slot></template>
                    <s id=l style='background: INHERIT'></s></x-a></div>",
        );
        let look = "[c, d, h, h.shadowRoot.querySelector('u'), l]
            .map((node) => getComputedStyle(node).backgroundColor).join(' ')";
        for (script, color) in [
            ("0", "rgb(255, 0, 0)"),
            ("p.style.backgroundColor = 'blue'", "rgb(0, 0, 255)"),
            ("p.style.backgroundColor = 'lime'", "rgb(0, 255, 0)"),
        ] {
            browser.evaluate_script(script).unwrap();
            let seen = browser.evaluate_script(look).unwrap();
            assert_eq!(seen, [color; 5].join(" "), "after {script}");
        }
    }

    #[test]
    fn the_color_scheme_a_meta_names_is_followed() {
        let mut browser = page("<p id=p>x</p>");
        let look =
            "[document.documentElement, p].map((node) => getComputedStyle(node).color).join(' ')";
        let light = "rgb(0, 0, 0) rgb(0, 0, 0)";
        let dark = "rgb(255, 255, 255) rgb(255, 255, 255)";
        for (script, expected) in [
            ("document.body.offsetHeight", light),
            (
                "var meta = document.createElement('meta'); meta.name = 'color-scheme';
                    meta.content = 'dark'; document.head.append(meta)",
                dark,
            ),
            ("meta.content = 'normal'", light),
            ("meta.content = 'dark'", dark),
            ("meta.remove()", light),
        ] {
            browser.evaluate_script(script).unwrap();
            assert_eq!(
                browser.evaluate_script(look).unwrap(),
                expected,
                "after {script}"
            );
        }
    }
}
