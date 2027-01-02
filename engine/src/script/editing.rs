// what a user's keys do to a text field: typing, deleting, moving the caret, undoing, the
// clipboard, and the composition of an input method

use super::events::{HostEventFields, ListenerTarget};
use super::*;
use crate::text::{
    next_grapheme_boundary, next_word_boundary, previous_grapheme_boundary, previous_word_boundary,
};

const UNDO_STEPS: usize = 200;

// a text field as it was before an edit
#[derive(Clone)]
struct FieldState {
    value: String,
    selection: TextSelection,
}

// where the last edit left a field, and what kind it was
struct LastEdit {
    value: String,
    caret: usize,
    input_type: &'static str,
}

#[derive(Default)]
pub(super) struct EditHistory {
    undo: Vec<FieldState>,
    redo: Vec<FieldState>,
    last: Option<LastEdit>,
}

impl EditHistory {
    // a run of typing or of deleting that goes on where it left off is one step
    fn record(&mut self, before: FieldState, input_type: &'static str) {
        if self
            .last
            .as_ref()
            .is_some_and(|last| last.value != before.value)
        {
            self.undo.clear();
        }
        let continues = matches!(
            input_type,
            "insertText" | "deleteContentBackward" | "deleteContentForward"
        ) && !self.undo.is_empty()
            && self.last.as_ref().is_some_and(|last| {
                last.input_type == input_type
                    && before.selection.start == before.selection.end
                    && before.selection.start == last.caret
            });
        self.redo.clear();
        if !continues {
            if self.undo.len() == UNDO_STEPS {
                self.undo.remove(0);
            }
            self.undo.push(before);
        }
    }
}

// up or down a line in a text area, which takes a layout to answer
#[derive(Clone, Copy)]
pub(crate) struct LineMove {
    pub(crate) node: NodeId,
    pub(crate) down: bool,
    pub(crate) extend: bool,
}

// the x a run of moves up and down aims for, good while the caret is where the last one left it
#[derive(Clone, Copy)]
pub(super) struct LineGoal {
    pub(super) node: NodeId,
    pub(super) caret: usize,
    pub(super) x: f32,
}

// the focused field as it was when its caret was last brought into view
#[derive(PartialEq)]
pub(super) struct FollowedCaret {
    node: NodeId,
    caret: usize,
    value: String,
}

impl ScriptRuntime {
    // the caret to bring into view, if focus, the caret or the text has changed since the last call
    pub(crate) fn take_caret_move(&mut self) -> Option<(NodeId, usize)> {
        let now = self
            .focused_element
            .filter(|&node| self.is_text_control(node))
            .map(|node| {
                let FieldState { value, selection } = self.field_state(node);
                let (_, caret) = selection_anchor_focus(selection);
                FollowedCaret { node, caret, value }
            });
        if now == self.followed_caret {
            return None;
        }
        let moved = now.as_ref().map(|field| (field.node, field.caret));
        let left = std::mem::replace(&mut self.followed_caret, now)
            .map(|field| field.node)
            .filter(|&node| moved.is_none_or(|(field, _)| field != node));
        // a one-line field shows its start again once focus has left it
        if let Some(node) = left.filter(|&node| !self.is_text_area(node)) {
            self.set_scroll_offset(node, (0.0, 0.0));
        }
        moved
    }

    fn field_state(&self, node: NodeId) -> FieldState {
        let value = self.control_value(node).unwrap_or_default();
        let selection = self.selection_for(node, &value);
        FieldState { value, selection }
    }

    pub(super) fn is_text_area(&self, node: NodeId) -> bool {
        self.document
            .borrow()
            .element(node)
            .is_some_and(|element| element.name == "textarea")
    }

    pub(super) fn fire_input_event(
        &mut self,
        node: NodeId,
        event: &str,
        input_type: &'static str,
        data: &str,
    ) -> Result<EventDispatch, ScriptError> {
        let fields = HostEventFields {
            data: data.to_string(),
            input_type,
            ..HostEventFields::default()
        };
        self.fire(ListenerTarget::Node(node), event, fields)
    }

    fn set_field_state(&mut self, node: NodeId, value: String, selection: TextSelection) {
        self.control_values.insert(node, value);
        self.mark_user_edit(node);
        self.text_selections.insert(node, selection);
    }

    // replaces part of a field as its user asked: beforeinput may refuse, input reports it
    fn edit_text(
        &mut self,
        node: NodeId,
        range: (usize, usize),
        text: &str,
        input_type: &'static str,
    ) -> Result<bool, ScriptError> {
        if range.0 == range.1 && text.is_empty() {
            return Ok(false);
        }
        let data = if input_type == "insertLineBreak" {
            ""
        } else {
            text
        };
        let asked = self.fire_input_event(node, "beforeinput", input_type, data)?;
        self.drain_microtasks()?;
        if asked.default_prevented || self.focused_element != Some(node) {
            return Ok(true);
        }
        let text = self.fit_text(node, range, text);
        let data = if data.is_empty() { "" } else { &text };
        let (start, end) = range;
        if start == end && text.is_empty() {
            return Ok(false);
        }
        let before = self.field_state(node);
        let (value, caret) = replace_utf16_range(&before.value, start, end, &text);
        self.uncommitted
            .entry(node)
            .or_insert_with(|| before.value.clone());
        let history = self.edit_history.entry(node).or_default();
        history.record(before, input_type);
        history.last = Some(LastEdit {
            value: value.clone(),
            caret,
            input_type,
        });
        self.set_field_state(
            node,
            value,
            TextSelection {
                start: caret,
                end: caret,
                direction: SelectionDirection::None,
            },
        );
        self.fire_input_event(node, "input", input_type, data)?;
        self.drain_microtasks()?;
        self.dispatch_event(node, "selectionchange")?;
        Ok(true)
    }

    // puts a whole text into a field that need not have the focus, as the user has the browser do
    pub(super) fn fill_field(&mut self, node: NodeId, text: &str) -> Result<(), ScriptError> {
        if self.is_disabled(node) || self.is_readonly(node) {
            return Ok(());
        }
        let input_type = "insertReplacementText";
        let before = self.field_state(node);
        let text = self.fit_text(node, (0, utf16_len(&before.value)), text);
        if text == before.value {
            return Ok(());
        }
        let caret = utf16_len(&text);
        let history = self.edit_history.entry(node).or_default();
        history.record(before, input_type);
        history.last = Some(LastEdit {
            value: text.clone(),
            caret,
            input_type,
        });
        let selection = TextSelection {
            start: caret,
            end: caret,
            direction: SelectionDirection::None,
        };
        self.set_field_state(node, text.clone(), selection);
        self.uncommitted.remove(&node);
        self.fire_input_event(node, "input", input_type, &text)?;
        self.drain_microtasks()?;
        self.dispatch_event(node, "change")?;
        self.drain_microtasks()
    }

    // a drop on a field puts its text in at the point and leaves it selected
    pub(super) fn drop_text(
        &mut self,
        node: NodeId,
        offset: usize,
        text: &str,
    ) -> Result<(), ScriptError> {
        self.focus_node(node)?;
        let before = self.field_state(node).value;
        let offset = offset.min(utf16_len(&before));
        self.edit_text(node, (offset, offset), text, "insertFromDrop")?;
        let FieldState { value, selection } = self.field_state(node);
        if value == before {
            return Ok(());
        }
        let selection = TextSelection {
            start: offset.min(selection.end),
            ..selection
        };
        self.set_field_state(node, value, selection);
        Ok(())
    }

    // what of a text a field takes in place of a range: its characters, up to its maxlength
    fn fit_text(&self, node: NodeId, (start, end): (usize, usize), text: &str) -> String {
        let text: String = if self.is_number_input(node) {
            text.chars()
                .filter(|character| character.is_ascii_digit() || "+-.,eE".contains(*character))
                .collect()
        } else if self.is_text_area(node) {
            text.to_string()
        } else {
            text.replace('\n', " ")
        };
        match self.user_input_max_length(node) {
            Some(maximum) => {
                let length = utf16_len(&self.control_value(node).unwrap_or_default());
                truncate_utf16(&text, maximum.saturating_sub(length - (end - start)))
            }
            None => text,
        }
    }

    // types into the focused field, over what it has selected
    fn type_text(&mut self, text: &str, input_type: &'static str) -> Result<bool, ScriptError> {
        let Some(node) = self
            .focused_element
            .filter(|&node| self.is_text_control(node) && !self.is_readonly(node))
        else {
            return Ok(false);
        };
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let FieldState { selection, .. } = self.field_state(node);
        self.edit_text(node, (selection.start, selection.end), &text, input_type)
    }

    pub(crate) fn insert_text(&mut self, text: &str) -> Result<bool, ScriptError> {
        let _heap = heap::enter(self.heap_id);
        if self.composition.is_some() {
            return self.composition_commit(text);
        }
        if std::mem::take(&mut self.key_text_suppressed) {
            return Ok(false);
        }
        let typed = if self.focused_host().is_some() {
            self.type_into_host(text, "insertText", text)?
        } else {
            self.type_text(text, "insertText")?
        };
        if let Some(node) = self.focused_element.filter(|_| typed) {
            self.scroll_into_view_if_needed(node, false)?;
        }
        Ok(typed)
    }

    // the change event of a field its user edited, owed once they are done with it
    pub(super) fn commit_edit(&mut self, node: NodeId) -> Result<(), ScriptError> {
        if let Some(before) = self.uncommitted.remove(&node)
            && self.control_value(node).unwrap_or_default() != before
        {
            self.dispatch_event(node, "change")?;
            self.drain_microtasks()?;
        }
        Ok(())
    }

    fn undo_edit(&mut self, node: NodeId, redo: bool) -> Result<bool, ScriptError> {
        if self.is_readonly(node) {
            return Ok(false);
        }
        let input_type = if redo { "historyRedo" } else { "historyUndo" };
        let now = self.field_state(node);
        let Some(history) = self.edit_history.get(&node) else {
            return Ok(false);
        };
        // a value script set since is not one to step back from
        let steps = if redo { &history.redo } else { &history.undo };
        if steps.is_empty()
            || history
                .last
                .as_ref()
                .is_some_and(|last| last.value != now.value)
        {
            return Ok(false);
        }
        let asked = self.fire_input_event(node, "beforeinput", input_type, "")?;
        self.drain_microtasks()?;
        if asked.default_prevented {
            return Ok(true);
        }
        let Some(history) = self.edit_history.get_mut(&node) else {
            return Ok(true);
        };
        let (from, to) = if redo {
            (&mut history.redo, &mut history.undo)
        } else {
            (&mut history.undo, &mut history.redo)
        };
        let Some(state) = from.pop() else {
            return Ok(true);
        };
        to.push(now);
        history.last = Some(LastEdit {
            value: state.value.clone(),
            caret: state.selection.end,
            input_type,
        });
        self.set_field_state(node, state.value, state.selection);
        self.fire_input_event(node, "input", input_type, "")?;
        self.drain_microtasks()?;
        Ok(true)
    }

    // the keys that work on a whole field: select all, undo, redo, copy, cut and paste
    fn run_editing_shortcut(&mut self, node: NodeId, shortcut: &str) -> Result<bool, ScriptError> {
        let FieldState { value, selection } = self.field_state(node);
        match shortcut {
            "a" => {
                return self.set_text_selection(
                    node,
                    0,
                    utf16_len(&value),
                    SelectionDirection::Forward,
                );
            }
            "z" => return self.undo_edit(node, false),
            "y" => return self.undo_edit(node, true),
            _ => {}
        }
        let Some(clipboard) = self.clipboard_provider.clone() else {
            return Ok(false);
        };
        if shortcut == "v" {
            let text = clipboard
                .read_text()
                .map_err(|error| runtime_error(format!("clipboard read failed: {error}")))?;
            return self.type_text(&text, "insertFromPaste");
        }
        let selected = utf16_substring(&value, selection.start, selection.end);
        if selected.is_empty() {
            return Ok(false);
        }
        clipboard
            .write_text(&selected)
            .map_err(|error| runtime_error(format!("clipboard write failed: {error}")))?;
        if shortcut == "x" && !self.is_readonly(node) {
            self.edit_text(node, (selection.start, selection.end), "", "deleteByCut")?;
        }
        Ok(true)
    }

    // whether undo or redo has a step to take where the user is editing
    pub(super) fn can_undo(&self, redo: bool) -> bool {
        match self
            .focused_element
            .filter(|&node| self.is_text_control(node))
        {
            Some(node) => self.edit_history.get(&node).is_some_and(|history| {
                !if redo { &history.redo } else { &history.undo }.is_empty()
            }),
            None => self
                .selected_host()
                .is_some_and(|(host, _)| self.host_has_steps(host, redo)),
        }
    }

    // document.execCommand: copy and cut go through the host clipboard while the page is
    // transiently active, and the rest edit the focused text control or the editing host the
    // selection is in; a command that is not enabled reports false
    pub(super) fn exec_command(
        &mut self,
        document: NodeId,
        command: &str,
        value: &str,
    ) -> Result<bool, ScriptError> {
        let command = command.to_ascii_lowercase();
        if matches!(command.as_str(), "copy" | "cut") {
            if !self.transiently_active()
                || self
                    .current_events
                    .iter()
                    .any(|(_, event)| event.event_type() == command)
            {
                return Ok(false);
            }
            let target = self
                .active_element_in(document)
                .or_else(|| self.document.borrow().body_of(document))
                .unwrap_or(document);
            let key = if command == "copy" { "c" } else { "x" };
            if self.clipboard_shortcut(target, key)? {
                return Ok(true);
            }
        }
        let control = self
            .focused_element
            .filter(|&node| self.is_text_control(node))
            .filter(|&node| self.frame_of_node(node) == self.current_frame());
        match (command.as_str(), control) {
            ("copy", Some(node)) => self.run_editing_shortcut(node, "c"),
            ("cut", Some(node)) => self.run_editing_shortcut(node, "x"),
            ("copy", None) => self.copy_selection(false),
            ("selectall", Some(node)) => self.run_editing_shortcut(node, "a"),
            ("undo", Some(node)) => self.undo_edit(node, false),
            ("redo", Some(node)) => self.undo_edit(node, true),
            ("inserttext", Some(_)) => self.type_text(value, "insertText"),
            ("delete", Some(node)) => {
                self.delete_by_key(node, "Backspace", KeyModifiers::default())
            }
            ("forwarddelete", Some(node)) => {
                self.delete_by_key(node, "Delete", KeyModifiers::default())
            }
            (_, None) => self.run_host_command(&command, value),
            _ => Ok(false),
        }
    }

    // Backspace and Delete, by character or by word
    fn delete_by_key(
        &mut self,
        node: NodeId,
        key: &str,
        modifiers: KeyModifiers,
    ) -> Result<bool, ScriptError> {
        if self.is_readonly(node) {
            return Ok(false);
        }
        let FieldState { value, selection } = self.field_state(node);
        let units = value.encode_utf16().collect::<Vec<_>>();
        let by_word = word_modifier(modifiers);
        let back = key == "Backspace";
        let caret = selection.start;
        let (range, input_type) = match (selection.start != selection.end, back, by_word) {
            (true, true, _) => ((selection.start, selection.end), "deleteContentBackward"),
            (true, false, _) => ((selection.start, selection.end), "deleteContentForward"),
            (false, true, true) => (
                (previous_word_boundary(&units, caret), caret),
                "deleteWordBackward",
            ),
            (false, true, false) => (
                (previous_grapheme_boundary(&units, caret), caret),
                "deleteContentBackward",
            ),
            (false, false, true) => (
                (caret, next_word_boundary(&units, caret)),
                "deleteWordForward",
            ),
            (false, false, false) => (
                (caret, next_grapheme_boundary(&units, caret)),
                "deleteContentForward",
            ),
        };
        self.edit_text(node, range, "", input_type)
    }

    // the arrows step a number field, which is a change of its own each time
    fn step_number(&mut self, node: NodeId, step: f64) -> Result<(), ScriptError> {
        // step="any" has no steps to take
        let Ok(next) = self.stepped_number(node, step) else {
            return Ok(());
        };
        let value = crate::range::serialize(next);
        if self.control_value(node).as_ref() == Some(&value) {
            return Ok(());
        }
        let asked = self.fire_input_event(node, "beforeinput", "insertText", &value)?;
        self.drain_microtasks()?;
        if asked.default_prevented {
            return Ok(());
        }
        let handle = self.node_handle(node);
        self.set_element_value(&handle, value);
        self.mark_user_edit(node);
        self.uncommitted.remove(&node);
        self.fire_value_input(node)?;
        self.dispatch_event(node, "change")?;
        self.drain_microtasks()
    }

    // the arrows, Home and End, with shift to extend the selection
    fn move_caret(
        &mut self,
        node: NodeId,
        key: &str,
        modifiers: KeyModifiers,
    ) -> Result<bool, ScriptError> {
        let FieldState { value, selection } = self.field_state(node);
        let units = value.encode_utf16().collect::<Vec<_>>();
        let by_word = word_modifier(modifiers);
        let lines = self.is_text_area(node);
        // Cmd with an arrow goes to the edge on macOS
        let edge = modifiers.meta && cfg!(target_os = "macos");
        let whole = edge || (modifiers.control && !cfg!(target_os = "macos"));
        let (anchor, focus) = selection_anchor_focus(selection);
        let collapse = !modifiers.shift && selection.start != selection.end;
        let newline = u16::from(b'\n');
        let line_start = || {
            units[..focus]
                .iter()
                .rposition(|&unit| unit == newline)
                .map_or(0, |at| at + 1)
        };
        let line_end = || {
            units[focus..]
                .iter()
                .position(|&unit| unit == newline)
                .map_or(units.len(), |at| focus + at)
        };
        let target = match key {
            "ArrowLeft" if edge => line_start(),
            "ArrowRight" if edge => line_end(),
            "ArrowLeft" if by_word => previous_word_boundary(&units, focus),
            "ArrowRight" if by_word => next_word_boundary(&units, focus),
            "ArrowLeft" if collapse => selection.start,
            "ArrowRight" if collapse => selection.end,
            "ArrowLeft" => previous_grapheme_boundary(&units, focus),
            "ArrowRight" => next_grapheme_boundary(&units, focus),
            "Home" if whole => 0,
            "End" if whole => units.len(),
            "Home" => line_start(),
            "End" => line_end(),
            "ArrowUp" if edge || !lines => 0,
            "ArrowDown" if edge || !lines => units.len(),
            "ArrowUp" | "ArrowDown" => {
                self.line_move = Some(LineMove {
                    node,
                    down: key == "ArrowDown",
                    extend: modifiers.shift,
                });
                return Ok(true);
            }
            _ => return Ok(false),
        };
        let anchor = if modifiers.shift { anchor } else { target };
        self.select_from(node, anchor, target)?;
        Ok(true)
    }

    pub(super) fn select_from(
        &mut self,
        node: NodeId,
        anchor: usize,
        focus: usize,
    ) -> Result<bool, ScriptError> {
        let direction = if focus < anchor {
            SelectionDirection::Backward
        } else {
            SelectionDirection::Forward
        };
        let (start, end) = (anchor.min(focus), anchor.max(focus));
        if !self.store_text_selection(node, start, end, direction) {
            return Ok(false);
        }
        if start != end {
            self.dispatch_event(node, "select")?;
        }
        self.dispatch_event(node, "selectionchange")?;
        self.drain_microtasks()?;
        Ok(true)
    }

    pub(crate) fn take_line_move(&mut self) -> Option<LineMove> {
        self.line_move.take()
    }

    // the caret of a field, and the x its moves up and down aim for when that isn't its own
    pub(crate) fn field_caret(&self, node: NodeId) -> (usize, Option<f32>) {
        let caret = selection_anchor_focus(self.field_state(node).selection).1;
        let goal = self
            .line_goal
            .filter(|goal| goal.node == node && goal.caret == caret);
        (caret, goal.map(|goal| goal.x))
    }

    // the line a LineMove asked for, once a layout has found it; past the last line the caret
    // goes to the edge of the text
    pub(crate) fn finish_line_move(
        &mut self,
        line_move: LineMove,
        offset: Option<usize>,
        x: Option<f32>,
    ) -> Result<bool, ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let FieldState { value, selection } = self.field_state(line_move.node);
        let edge = if line_move.down { utf16_len(&value) } else { 0 };
        let target = offset.unwrap_or(edge);
        let (anchor, _) = selection_anchor_focus(selection);
        let anchor = if line_move.extend { anchor } else { target };
        self.line_goal = x.map(|x| LineGoal {
            node: line_move.node,
            caret: target,
            x,
        });
        let moved = self.select_from(line_move.node, anchor, target)?;
        self.drain_microtasks()?;
        Ok(moved)
    }

    fn begin_composition(&mut self) -> Result<Option<NodeId>, ScriptError> {
        if let Some(composition) = &self.composition {
            return Ok(Some(composition.node));
        }
        if let Some(host) = self.focused_host() {
            self.dispatch_event_with_details(host, "compositionstart", "", "")?;
            self.drain_microtasks()?;
            let kept = self.focused_host() == Some(host);
            self.composition = kept.then_some(TextComposition {
                node: host,
                start: 0,
                end: 0,
            });
            return Ok(kept.then_some(host));
        }
        let Some(control) = self
            .focused_element
            .filter(|&node| self.is_selection_control(node) && !self.is_readonly(node))
        else {
            return Ok(None);
        };
        let before = self.field_state(control);
        let dispatch = self.dispatch_event_with_details(control, "compositionstart", "", "")?;
        self.drain_microtasks()?;
        if dispatch.default_prevented {
            return Ok(None);
        }
        self.composition = Some(TextComposition {
            node: control,
            start: before.selection.start,
            end: before.selection.end,
        });
        self.uncommitted
            .entry(control)
            .or_insert_with(|| before.value.clone());
        self.edit_history
            .entry(control)
            .or_default()
            .record(before, "insertCompositionText");
        Ok(Some(control))
    }

    // puts an input method's text where its last text was, within the field's maxlength
    fn compose(&mut self, composition: &TextComposition, text: &str) -> Result<bool, ScriptError> {
        let control = composition.node;
        if self.is_editing_host(control) {
            return self.compose_in_host(composition, text);
        }
        let value = self.control_value(control).unwrap_or_default();
        let length = utf16_len(&value);
        let start = composition.start.min(length);
        let end = composition.end.min(length).max(start);
        let text = match self.user_input_max_length(control) {
            Some(maximum) => truncate_utf16(text, maximum.saturating_sub(length - (end - start))),
            None => text.to_string(),
        };
        let changed = start != end || !text.is_empty();
        if changed {
            self.fire_input_event(control, "beforeinput", "insertCompositionText", &text)?;
        }
        let (value, caret) = replace_utf16_range(&value, start, end, &text);
        self.edit_history.entry(control).or_default().last = Some(LastEdit {
            value: value.clone(),
            caret,
            input_type: "insertCompositionText",
        });
        self.set_field_state(
            control,
            value,
            TextSelection {
                start: caret,
                end: caret,
                direction: SelectionDirection::None,
            },
        );
        self.composition = Some(TextComposition {
            node: control,
            start,
            end: caret,
        });
        if changed {
            self.fire_input_event(control, "input", "insertCompositionText", &text)?;
            self.drain_microtasks()?;
        }
        Ok(changed)
    }

    pub(crate) fn composition_update(
        &mut self,
        text: &str,
        _cursor: Option<(usize, usize)>,
    ) -> Result<bool, ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let Some(control) = self.begin_composition()? else {
            return Ok(false);
        };
        let Some(composition) = self.composition.clone() else {
            return Ok(false);
        };
        let update = self.dispatch_event_with_details(control, "compositionupdate", "", text)?;
        self.drain_microtasks()?;
        Ok(self.compose(&composition, text)? || update.handled)
    }

    pub(crate) fn composition_commit(&mut self, text: &str) -> Result<bool, ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let Some(composition) = self.composition.clone() else {
            return self.insert_text(text);
        };
        self.end_composition(&composition, text)
    }

    pub(crate) fn composition_cancel(&mut self) -> Result<bool, ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let Some(composition) = self.composition.clone() else {
            return Ok(false);
        };
        let update =
            self.dispatch_event_with_details(composition.node, "compositionupdate", "", "")?;
        self.drain_microtasks()?;
        Ok(self.end_composition(&composition, "")? || update.handled)
    }

    fn end_composition(
        &mut self,
        composition: &TextComposition,
        text: &str,
    ) -> Result<bool, ScriptError> {
        let control = composition.node;
        let editable = self.is_editing_host(control)
            || (self.is_selection_control(control) && !self.is_readonly(control));
        if !editable {
            self.composition = None;
            return Ok(false);
        }
        let changed = self.compose(composition, text)?;
        self.composition = None;
        let end = self.dispatch_event_with_details(control, "compositionend", "", text)?;
        self.drain_microtasks()?;
        Ok(changed || end.handled)
    }

    pub(crate) fn key_down_with_modifiers(
        &mut self,
        key: &str,
        modifiers: KeyModifiers,
    ) -> Result<bool, ScriptError> {
        let _heap = heap::enter(self.heap_id);
        self.unclaimed_key = false;
        // escape frees the pointer and takes the page out of fullscreen before anything else
        // sees it, as browsers do
        if key == "Escape" && (self.leave_pointer_lock(false)? | self.leave_fullscreen()?) {
            return Ok(true);
        }
        self.note_key_press(key);
        self.drop_lost_focus()?;
        let Some(focused) = self.key_target() else {
            return Ok(false);
        };
        let mut dispatch =
            self.dispatch_event_with_modifiers(focused, "keydown", key, "", modifiers)?;
        self.drain_microtasks()?;
        if self.composition.is_some() {
            self.key_text_suppressed = false;
            return Ok(dispatch.handled);
        }
        // a listener may have moved the focus, and the key types wherever it went
        let focused = self.key_target().unwrap_or(focused);
        if !dispatch.default_prevented && key == " " && !self.is_text_control(focused) {
            self.hold_space(focused);
        }
        // a link follows on the press of the key alone
        let follows = key == "Enter" && self.is_link(focused);
        if !dispatch.default_prevented
            && !follows
            && (key == "Enter" || (modifiers.type_text() && key.chars().count() == 1))
        {
            let press =
                self.dispatch_event_with_modifiers(focused, "keypress", key, "", modifiers)?;
            self.drain_microtasks()?;
            dispatch.handled |= press.handled;
            dispatch.default_prevented = press.default_prevented;
        }
        self.key_text_suppressed = dispatch.default_prevented;
        if dispatch.default_prevented {
            return Ok(dispatch.handled);
        }
        let acted = self.key_default(focused, key, modifiers)?;
        if acted && self.focused_element == Some(focused) && self.is_text_control(focused) {
            self.scroll_into_view_if_needed(focused, false)?;
        }
        // a space typed into a field is text to come and scrolls nothing
        let typed =
            key == " " && (self.is_text_control(focused) || self.focused_host() == Some(focused));
        self.unclaimed_key = !acted && !typed;
        Ok(dispatch.handled || acted)
    }

    // whether the last key was left for the window to scroll with
    pub(crate) fn take_unclaimed_key(&mut self) -> bool {
        std::mem::take(&mut self.unclaimed_key)
    }

    // what a key does when no listener prevented it
    fn key_default(
        &mut self,
        focused: NodeId,
        key: &str,
        modifiers: KeyModifiers,
    ) -> Result<bool, ScriptError> {
        let command = modifiers.control || modifiers.meta;
        if key == "Escape" {
            if !self.close_newest()? {
                return Ok(false);
            }
            self.drain_microtasks()?;
            return Ok(true);
        }
        if key == "Tab" && !command && !modifiers.alt && !self.in_design_mode(focused) {
            return self.move_focus_sequential(modifiers.shift);
        }
        if self.step_range_by_key(focused, key)? {
            return Ok(true);
        }
        let shortcut = key.to_ascii_lowercase();
        // the clipboard keys fire their events wherever the keys go, and a handler that takes
        // one over leaves the element's own copying or pasting undone
        if command && !modifiers.alt && matches!(shortcut.as_str(), "c" | "x" | "v") {
            if self.clipboard_shortcut(focused, &shortcut)? {
                return Ok(true);
            }
            if shortcut == "c" && !self.is_text_control(focused) {
                return self.copy_selection(false);
            }
        }
        if self.is_select(focused) {
            return self.press_select_key(focused, key, modifiers);
        }
        if self.focused_host() == Some(focused) {
            let taken = self.press_host_key(focused, key, modifiers)?;
            if taken {
                self.reveal_host_caret();
            }
            return Ok(taken);
        }
        if !self.is_text_control(focused) {
            return Ok(!command && !modifiers.alt && self.press_control(focused, key)?);
        }
        if command && !modifiers.alt {
            match shortcut.as_str() {
                "z" if modifiers.shift => return self.run_editing_shortcut(focused, "y"),
                "a" if !self.starts_selection(focused)? => return Ok(true),
                "a" | "c" | "x" | "v" | "y" | "z" => {
                    return self.run_editing_shortcut(focused, &shortcut);
                }
                _ => {}
            }
        }
        match key {
            "Enter" if self.is_text_area(focused) => {
                Ok(!command && self.type_text("\n", "insertLineBreak")?)
            }
            "Enter" if self.is_readonly(focused) => self.submit_implicitly(focused),
            "Enter" => {
                let asked = self.fire_input_event(focused, "beforeinput", "insertLineBreak", "")?;
                self.drain_microtasks()?;
                if asked.default_prevented {
                    return Ok(true);
                }
                self.commit_edit(focused)?;
                self.submit_implicitly(focused)?;
                Ok(true)
            }
            "Backspace" | "Delete" => self.delete_by_key(focused, key, modifiers),
            "ArrowUp" | "ArrowDown"
                if self.is_number_input(focused) && !self.is_readonly(focused) =>
            {
                self.step_number(focused, if key == "ArrowUp" { 1.0 } else { -1.0 })?;
                Ok(true)
            }
            _ => self.move_caret(focused, key, modifiers),
        }
    }
}
