// what keys and presses do to a select: step a closed one, choose in a list box, or ask for
// the menu the browser draws over the page

use super::*;
use crate::css::{ColorScheme, Display, SystemColors};
use crate::layout::{list_rows, option_label};

const PAGE_STEPS: usize = 3;
const TYPING_PAUSE_MILLISECONDS: u64 = 1000;

#[derive(Default)]
pub(super) struct SelectInput {
    // the select whose menu a key, a press or showPicker asked for
    asked: Option<NodeId>,
    // the select whose menu the press now on its way to the page has closed
    closed: Option<NodeId>,
    press: Option<ListPress>,
    cursor: Option<ListCursor>,
    typed: Option<Typed>,
}

// a pointer held down in a list box, choosing from the option it started at to the one it is over
struct ListPress {
    select: NodeId,
    anchor: usize,
    // what stays selected outside the range, and whether the range is selected or cleared
    kept: Vec<NodeId>,
    on: bool,
    before: Vec<NodeId>,
}

// where shift extends a list box's selection from and where the arrows step from, for as long
// as the selection is the one they left
struct ListCursor {
    select: NodeId,
    anchor: NodeId,
    active: NodeId,
    selected: Vec<NodeId>,
}

struct Typed {
    select: NodeId,
    at: u64,
    text: String,
}

// the menu of a closed select: its look, and a row for every option and every group's label
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Choices {
    pub(crate) style: String,
    pub(crate) rows: Vec<Choice>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Choice {
    // none for the label of a group
    pub(crate) option: Option<NodeId>,
    pub(crate) label: String,
    pub(crate) grouped: bool,
    pub(crate) disabled: bool,
    pub(crate) selected: bool,
    pub(crate) style: String,
}

// the option a number of steps away among those that can be chosen, or the last on the way
fn step(able: &[usize], from: Option<usize>, forward: bool, steps: usize) -> Option<usize> {
    if forward {
        let ahead = able.iter().filter(|&&at| from.is_none_or(|from| at > from));
        ahead.take(steps).last().copied()
    } else {
        let behind = able
            .iter()
            .rev()
            .filter(|&&at| from.is_none_or(|from| at < from));
        behind.take(steps).last().copied()
    }
}

// the option a key moves to, none inside when there is nowhere to go, or none at all for a key
// that moves nowhere; a closed select takes the sideways arrows too
fn step_to(
    key: &str,
    able: &[usize],
    active: Option<usize>,
    page: usize,
    sideways: bool,
) -> Option<Option<usize>> {
    Some(match key {
        "Home" => able.first().copied(),
        "End" => able.last().copied(),
        "ArrowDown" => step(able, active, true, 1),
        "ArrowUp" => step(able, active, false, 1),
        "ArrowRight" if sideways => step(able, active, true, 1),
        "ArrowLeft" if sideways => step(able, active, false, 1),
        "PageDown" => step(able, active, true, page),
        "PageUp" => step(able, active, false, page),
        _ => return None,
    })
}

impl ScriptRuntime {
    pub(super) fn is_select(&self, node: NodeId) -> bool {
        self.with_element(node, |element| element.name == "select")
            .unwrap_or(false)
    }

    fn list_box_rows(&self, select: NodeId) -> Option<usize> {
        self.with_element(select, |element| {
            let rows = (element.name == "select").then(|| list_rows(element))?;
            rows.map(|rows| rows as usize)
        })
        .flatten()
    }

    // a select that shows one option at a time, which always has one chosen
    pub(super) fn drops_down(&self, select: NodeId) -> bool {
        self.list_box_rows(select).is_none() && !self.is_select_multiple(select)
    }

    pub(crate) fn focused_list_box(&self) -> bool {
        self.focused_element
            .is_some_and(|focused| self.list_box_rows(focused).is_some())
    }

    fn selected_options(&self, options: &[NodeId]) -> Vec<NodeId> {
        let mut selected = options.to_vec();
        selected.retain(|&option| self.is_option_selected(option));
        selected
    }

    // where the options are that a user can choose: those neither disabled nor undisplayed
    fn choosable(&mut self, select: NodeId, options: &[NodeId]) -> Vec<usize> {
        let shown = self
            .with_computed_styles(Some(select), |stylesheet, document, state| {
                let shown = options.iter().map(|&option| {
                    stylesheet
                        .computed_style(document, option, state)
                        .is_none_or(|(style, _)| style.display != Display::None)
                });
                Some(shown.collect::<Vec<_>>())
            })
            .unwrap_or_else(|| vec![true; options.len()]);
        (0..options.len())
            .filter(|&at| shown[at] && !self.is_option_disabled(options[at]))
            .collect()
    }

    // input and change for a choice the user made, when it isn't what was chosen before
    fn report_choice(
        &mut self,
        select: NodeId,
        before: &[NodeId],
        typed: bool,
    ) -> Result<bool, ScriptError> {
        let options = self.options_of(select);
        if self.selected_options(&options) == before {
            return Ok(false);
        }
        if !typed {
            self.fire_value_input(select)?;
        }
        self.dispatch_event(select, "change")?;
        self.drain_microtasks()?;
        Ok(true)
    }

    pub(super) fn press_select_key(
        &mut self,
        select: NodeId,
        key: &str,
        modifiers: KeyModifiers,
    ) -> Result<bool, ScriptError> {
        let rows = self.list_box_rows(select);
        let command = modifiers.control || modifiers.meta;
        let typing = self.typed_so_far(select).is_some();
        let opens = match key {
            "Enter" | "F4" => !modifiers.alt,
            " " => !modifiers.alt && !typing,
            "ArrowUp" | "ArrowDown" => modifiers.alt,
            _ => false,
        };
        if rows.is_none() && opens && !command {
            self.select_input.asked = Some(select);
            return Ok(true);
        }
        let multiple = rows.is_some() && self.is_select_multiple(select);
        if modifiers.alt || (command && !multiple) {
            return Ok(false);
        }
        let options = self.options_of(select);
        let able = self.choosable(select, &options);
        let before = self.selected_options(&options);
        let place = |node: NodeId| options.iter().position(|&option| option == node);
        let cursor = self
            .select_input
            .cursor
            .as_ref()
            .filter(|cursor| cursor.select == select && cursor.selected == before);
        let active = cursor
            .map(|cursor| cursor.active)
            .or(before.last().copied())
            .and_then(place);
        let anchor = cursor
            .map(|cursor| cursor.anchor)
            .or(before.first().copied())
            .and_then(place);
        if multiple && key == " " && !typing {
            let Some(at) = active else {
                return Ok(false);
            };
            let on = !before.contains(&options[at]);
            self.choose_range(select, &options, &able, (at, at), &before, on);
            return self.report_choice(select, &before, false);
        }
        if command && key.eq_ignore_ascii_case("a") {
            let all = (0, options.len().saturating_sub(1));
            self.choose_range(select, &options, &able, all, &[], true);
            return self.report_choice(select, &before, false);
        }
        let page = rows.map_or(PAGE_STEPS, |rows| rows - 1);
        let letter = !command && key.chars().count() == 1 && (key != " " || typing);
        let target = match step_to(key, &able, active, page, rows.is_none()) {
            Some(target) => target,
            None if letter => {
                let document = self.document.clone();
                let label = |at: usize| option_label(&document.borrow(), options[at]);
                self.find_typed(select, key, &able, active, label)
            }
            None => return Ok(false),
        };
        let Some(target) = target else {
            return Ok(true);
        };
        if command {
            self.select_input.cursor = Some(ListCursor {
                select,
                anchor: options[anchor.unwrap_or(target)],
                active: options[target],
                selected: before,
            });
        } else {
            let from = match modifiers.shift && multiple && !letter {
                true => anchor.unwrap_or(target),
                false => target,
            };
            self.choose_range(select, &options, &able, (from, target), &[], true);
            self.report_choice(select, &before, letter && rows.is_some())?;
        }
        if rows.is_some() {
            self.scroll_into_view_if_needed(options[target], false)?;
        }
        Ok(true)
    }

    // selects or clears the options of a range, leaving only the kept ones selected outside it
    fn choose_range(
        &mut self,
        select: NodeId,
        options: &[NodeId],
        able: &[usize],
        (anchor, active): (usize, usize),
        kept: &[NodeId],
        on: bool,
    ) {
        let range = anchor.min(active)..=anchor.max(active);
        for (at, &option) in options.iter().enumerate() {
            let selected = match range.contains(&at) && able.contains(&at) {
                true => on,
                false => kept.contains(&option),
            };
            self.set_option_selected_raw(option, selected, true);
        }
        if let (Some(&anchor), Some(&active)) = (options.get(anchor), options.get(active)) {
            self.select_input.cursor = Some(ListCursor {
                select,
                anchor,
                active,
                selected: self.selected_options(options),
            });
        }
    }

    fn typed_so_far(&self, select: NodeId) -> Option<&str> {
        let typed = self.select_input.typed.as_ref()?;
        let fresh = self.clock.saturating_sub(typed.at) <= TYPING_PAUSE_MILLISECONDS;
        (typed.select == select && fresh).then_some(&typed.text)
    }

    // the option typing leads to: the next that starts with a letter typed once or again and
    // again, else the one that starts with all of what was typed without a pause
    fn find_typed(
        &mut self,
        select: NodeId,
        key: &str,
        able: &[usize],
        active: Option<usize>,
        label: impl Fn(usize) -> String,
    ) -> Option<usize> {
        let mut text = self.typed_so_far(select).unwrap_or_default().to_string();
        text.push_str(&key.to_lowercase());
        let first = text.chars().next()?;
        let repeated = text.chars().all(|letter| letter == first);
        let sought = if repeated {
            first.to_string()
        } else {
            text.clone()
        };
        self.select_input.typed = Some(Typed {
            select,
            at: self.clock,
            text,
        });
        let start = active.map_or(0, |active| active + usize::from(repeated));
        let (wrapped, ahead): (Vec<_>, Vec<_>) = able.iter().copied().partition(|&at| at < start);
        let mut sought_from = ahead.into_iter().chain(wrapped);
        sought_from.find(|&at| label(at).to_lowercase().starts_with(&sought))
    }

    // the row of an open menu a key moves to
    pub(crate) fn step_choice(
        &mut self,
        select: NodeId,
        key: &str,
        choices: &Choices,
        active: Option<usize>,
        page: usize,
    ) -> Option<usize> {
        let rows = &choices.rows;
        let able: Vec<usize> = (0..rows.len()).filter(|&at| !rows[at].disabled).collect();
        let typing = self.typed_so_far(select).is_some();
        match step_to(key, &able, active, page, false) {
            Some(target) => target,
            None if key.chars().count() == 1 && (key != " " || typing) => {
                self.find_typed(select, key, &able, active, |at| rows[at].label.clone())
            }
            None => None,
        }
    }

    pub(super) fn begin_press(&mut self) -> Option<NodeId> {
        self.select_input.press = None;
        self.select_input.closed.take()
    }

    // a press on a closed select asks for its menu, unless it has just closed it, and one on an
    // option of a list box chooses it
    pub(super) fn press_select(
        &mut self,
        node: NodeId,
        closed: Option<NodeId>,
    ) -> Result<bool, ScriptError> {
        let select = match self.is_select(node) {
            true => Some(node),
            false => self.document.borrow().select_ancestor(node),
        };
        let Some(select) = select.filter(|&select| !self.is_disabled(select)) else {
            return Ok(false);
        };
        if self.list_box_rows(select).is_none() {
            self.select_input.asked = (closed != Some(select)).then_some(select);
            return Ok(true);
        }
        let options = self.options_of(select);
        let Some(at) = options.iter().position(|&option| option == node) else {
            return Ok(false);
        };
        if !self.choosable(select, &options).contains(&at) {
            return Ok(false);
        }
        let multiple = self.is_select_multiple(select);
        let modifiers = self.pointer.modifiers;
        let toggles = multiple && (modifiers.control || modifiers.meta);
        let before = self.selected_options(&options);
        let anchor = self
            .select_input
            .cursor
            .as_ref()
            .filter(|cursor| cursor.select == select && cursor.selected == before)
            .map(|cursor| cursor.anchor)
            .or(before.first().copied())
            .filter(|_| multiple && modifiers.shift)
            .and_then(|anchor| options.iter().position(|&option| option == anchor));
        self.select_input.press = Some(ListPress {
            select,
            anchor: anchor.unwrap_or(at),
            on: !(toggles && before.contains(&node)),
            kept: if toggles { before.clone() } else { Vec::new() },
            before,
        });
        Ok(self.drag_select(node))
    }

    pub(super) fn drag_select(&mut self, node: NodeId) -> bool {
        let Some(press) = self.select_input.press.take() else {
            return false;
        };
        let options = self.options_of(press.select);
        let able = self.choosable(press.select, &options);
        let at = options.iter().position(|&option| option == node);
        let moved = at.filter(|at| able.contains(at));
        if let Some(at) = moved {
            let anchor = match self.is_select_multiple(press.select) {
                true => press.anchor,
                false => at,
            };
            self.choose_range(
                press.select,
                &options,
                &able,
                (anchor, at),
                &press.kept,
                press.on,
            );
        }
        self.select_input.press = Some(press);
        moved.is_some()
    }

    // the pointer let go: what it chose is reported, wherever that was
    pub(crate) fn release_select(&mut self) -> Result<bool, ScriptError> {
        let Some(press) = self.select_input.press.take() else {
            return Ok(false);
        };
        let _heap = heap::enter(self.heap_id);
        self.report_choice(press.select, &press.before, false)
    }

    pub(super) fn show_select_picker(&mut self, select: NodeId) -> Result<Value, ScriptError> {
        let (name, message) = if self.is_disabled(select) {
            (
                "InvalidStateError",
                "showPicker() cannot be used on immutable controls.",
            )
        } else if !self.transiently_active() {
            ("NotAllowedError", "showPicker() requires a user gesture.")
        } else {
            self.select_input.asked = Some(select);
            return Ok(Value::Undefined);
        };
        Err(self.throw_value(dom_exception(name, message)))
    }

    pub(crate) fn take_asked_menu(&mut self) -> Option<NodeId> {
        self.select_input.asked.take()
    }

    // a press outside a select's menu closed it, so if it lands on that select it opens no other
    pub(crate) fn note_menu_closed(&mut self, select: NodeId) {
        self.select_input.closed = Some(select);
    }

    // the choice made in a select's menu, and the click a browser follows one with
    pub(crate) fn choose_option(
        &mut self,
        select: NodeId,
        option: Option<NodeId>,
        click: bool,
    ) -> Result<(), ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let options = self.options_of(select);
        let before = self.selected_options(&options);
        if let Some(option) = option.filter(|option| options.contains(option)) {
            let toggled = self.is_select_multiple(select) && before.contains(&option);
            self.set_option_selected_state(option, !toggled, true);
        }
        self.report_choice(select, &before, false)?;
        if click {
            self.simulate_click(select, true)?;
        }
        Ok(())
    }

    // what the menu of a select shows, none for one that has no menu to open
    pub(crate) fn choices(&mut self, select: NodeId) -> Option<Choices> {
        let closed = self.is_select(select)
            && self.document.borrow().is_connected(select)
            && !self.is_disabled(select)
            && self.list_box_rows(select).is_none();
        if !closed {
            return None;
        }
        let _heap = heap::enter(self.heap_id);
        let values = self.computed_values(select, None, false);
        let style: String = [
            "color",
            "direction",
            "font-family",
            "font-size",
            "font-style",
            "font-weight",
        ]
        .iter()
        .filter_map(|name| Some(format!("{name}: {};", values.get(*name)?)))
        .collect();
        let listed: Vec<NodeId> = {
            let document = self.document.borrow();
            let named = |node: &NodeId| {
                let name = document.element(*node).map(|element| element.name.as_str());
                matches!(name, Some("option" | "optgroup"))
            };
            document.descendants(select).filter(named).collect()
        };
        let scheme = values.get("color-scheme").map_or("", String::as_str);
        let (looks, field) =
            self.with_computed_styles(Some(select), |stylesheet, document, state| {
                let dark = scheme.contains("dark")
                    && (!scheme.contains("light") || state.color_scheme == ColorScheme::Dark);
                let scheme = if dark {
                    ColorScheme::Dark
                } else {
                    ColorScheme::Light
                };
                let look = |&node: &NodeId| {
                    let (style, _) = stylesheet.computed_style(document, node, state)?;
                    let background = (style.background.alpha > 0).then_some(style.background);
                    (style.display != Display::None).then_some((style.color, background))
                };
                let looks = listed.iter().map(look).collect::<Vec<_>>();
                Some((looks, SystemColors::for_scheme(scheme).field))
            })?;
        let paint = |name: &str, color: Color| {
            let Color {
                red,
                green,
                blue,
                alpha,
            } = color;
            let alpha = f32::from(alpha) / 255.0;
            format!("{name}: rgba({red}, {green}, {blue}, {alpha});")
        };
        // a see-through background shows the field colour under it, the window being no part of it
        let over = values
            .get("background-color")
            .map_or("transparent", String::as_str);
        let style = style
            + &paint("background-color", field)
            + &format!("background-image: linear-gradient({over}, {over});");
        let mut rows = Vec::new();
        for (&node, look) in listed.iter().zip(looks) {
            let Some((color, background)) = look else {
                continue;
            };
            let document = self.document.borrow();
            let is_named = |node: NodeId, name: &str| {
                document
                    .element(node)
                    .is_some_and(|element| element.name == name)
            };
            let is_group = is_named(node, "optgroup");
            let grouped = document
                .ancestors(node)
                .take_while(|&above| above != select)
                .any(|above| is_named(above, "optgroup"));
            let label = match is_group {
                true => document
                    .attribute(node, "label")
                    .unwrap_or_default()
                    .to_string(),
                false => option_label(&document, node),
            };
            rows.push(Choice {
                option: (!is_group).then_some(node),
                label,
                grouped,
                disabled: is_group || self.is_option_disabled(node),
                selected: !is_group && self.is_option_selected(node),
                style: paint("color", color)
                    + &background.map_or_else(String::new, |color| paint("background", color)),
            });
        }
        Some(Choices { style, rows })
    }
}
