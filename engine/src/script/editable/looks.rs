// the commands that change how text looks: formats, colours and fonts
use super::*;
use crate::css::{FONT_SIZE_KEYWORDS, KEYWORD_FONT_SIZES, Style, VerticalAlign};

pub(in crate::script) struct Format {
    pub(super) command: &'static str,
    pub(super) input_type: &'static str,
    // the first is what the command writes, any of them is what it recognises
    tags: &'static [&'static str],
    // what goes when the format is switched
    clears: &'static [&'static str],
    property: &'static str,
    value: &'static str,
    // what switches it off inside an element that has it by itself, a heading for one
    off: Option<&'static str>,
}

// the one property that holds several formats at once
const DECORATION: &str = "text-decoration-line";

const FORMATS: &[Format] = &[
    Format {
        command: "bold",
        input_type: "formatBold",
        tags: &["b", "strong"],
        clears: &["b", "strong"],
        property: "font-weight",
        value: "bold",
        off: Some("normal"),
    },
    Format {
        command: "italic",
        input_type: "formatItalic",
        tags: &["i", "em"],
        clears: &["i", "em"],
        property: "font-style",
        value: "italic",
        off: Some("normal"),
    },
    Format {
        command: "underline",
        input_type: "formatUnderline",
        tags: &["u"],
        clears: &["u"],
        property: DECORATION,
        value: "underline",
        off: None,
    },
    Format {
        command: "strikethrough",
        input_type: "formatStrikeThrough",
        tags: &["strike", "s", "del"],
        clears: &["strike", "s", "del"],
        property: DECORATION,
        value: "line-through",
        off: None,
    },
    Format {
        command: "subscript",
        input_type: "formatSubscript",
        tags: &["sub"],
        clears: &["sub", "sup"],
        property: "vertical-align",
        value: "sub",
        off: None,
    },
    Format {
        command: "superscript",
        input_type: "formatSuperscript",
        tags: &["sup"],
        clears: &["sub", "sup"],
        property: "vertical-align",
        value: "super",
        off: None,
    },
];

pub(super) fn format_named(command: &str) -> Option<&'static Format> {
    FORMATS.iter().find(|format| format.command == command)
}

pub(in crate::script) struct Look {
    tag: Option<&'static str>,
    clears: &'static [&'static str],
    property: &'static str,
    value: String,
    // what a font element says it with
    attribute: Option<(&'static str, String)>,
}

impl Format {
    fn look(&self, on: bool) -> Look {
        Look {
            tag: on.then_some(self.tags[0]),
            clears: self.clears,
            property: self.property,
            value: if on {
                self.value
            } else {
                self.off.unwrap_or_default()
            }
            .to_string(),
            attribute: None,
        }
    }

    fn is_named_by(&self, value: &str) -> bool {
        match self.property {
            "font-weight" => {
                value.starts_with("bold")
                    || value.parse::<f32>().is_ok_and(|weight| weight >= 600.0)
            }
            DECORATION => value.split(' ').any(|line| line == self.value),
            _ => value == self.value,
        }
    }

    fn is_shown_by(&self, style: &Style) -> bool {
        match self.command {
            "bold" => style.font_weight.0 >= 600,
            "italic" => style.italic,
            "underline" => style.text_decoration.underline,
            "strikethrough" => style.text_decoration.line_through,
            "subscript" => style.vertical_align == VerticalAlign::Sub,
            _ => style.vertical_align == VerticalAlign::Super,
        }
    }

    fn is_inherited(&self) -> bool {
        self.off.is_some()
    }
}

impl Look {
    fn plain(property: &'static str, value: String) -> Look {
        Look {
            tag: None,
            clears: &[],
            property,
            value,
            attribute: None,
        }
    }

    // None when the command refuses the value; a colour that is not one gives an empty look
    pub(super) fn asked_for(command: &str, value: &str) -> Option<Look> {
        match command {
            "forecolor" | "backcolor" | "hilitecolor" => {
                let hashed = format!("#{value}");
                let named = [value, &hashed]
                    .into_iter()
                    .find_map(|text| Some((text, crate::css::parse_color(text)?)));
                let Some((text, color)) = named else {
                    return Some(Look::plain("color", String::new()));
                };
                if command != "forecolor" {
                    return Some(Look::plain("background-color", text.to_string()));
                }
                let written = match color.alpha {
                    255 => format!("#{:02x}{:02x}{:02x}", color.red, color.green, color.blue),
                    _ => geometry::color_text(color),
                };
                Some(Look {
                    attribute: Some(("color", written)),
                    ..Look::plain("color", text.to_string())
                })
            }
            "fontname" if !value.is_empty() => Some(Look {
                attribute: Some(("face", value.to_string())),
                ..Look::plain("font-family", value.to_string())
            }),
            "fontsize" => {
                let keyword = crate::css::parse_legacy_font_size(value)?;
                // the legacy sizes start at 1 with the second keyword
                let size = FONT_SIZE_KEYWORDS
                    .iter()
                    .position(|&name| name == keyword)?;
                Some(Look {
                    attribute: Some(("size", size.to_string())),
                    ..Look::plain("font-size", keyword.to_string())
                })
            }
            _ => None,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.value.is_empty()
    }

    fn element(&self, with_css: bool) -> &'static str {
        match (&self.attribute, self.tag) {
            (Some(_), _) if !with_css => "font",
            (None, Some(tag)) if !with_css => tag,
            _ => "span",
        }
    }
}

impl ScriptRuntime {
    fn declared(&self, node: NodeId, property: &str) -> Option<String> {
        self.inline_declarations(node)
            .into_iter()
            .find_map(|(name, value)| (name == property).then_some(value))
    }

    fn has_look(&self, node: NodeId, look: &Look) -> bool {
        if self.has_tag(node, look.clears) {
            return true;
        }
        if let Some((name, _)) = look.attribute
            && self.has_tag(node, &["font"])
            && self.document.borrow().attribute(node, name).is_some()
        {
            return true;
        }
        self.declared(node, look.property)
            .is_some_and(|value| match look.property {
                DECORATION => value.split(' ').any(|line| line == look.value),
                _ => true,
            })
    }

    // takes a look off an element, and gives what stands for it if it still says anything
    fn without_look(&mut self, node: NodeId, look: &Look) -> Option<NodeId> {
        if let Some(value) = self.declared(node, look.property) {
            let rest = match look.property {
                DECORATION => value
                    .split(' ')
                    .filter(|&line| line != look.value)
                    .collect::<Vec<_>>()
                    .join(" "),
                _ => String::new(),
            };
            self.set_inline_style(node, look.property, &rest, false);
            if self.inline_declarations(node).is_empty() {
                self.document.borrow_mut().remove_attribute(node, "style");
            }
        }
        if let Some((name, _)) = look.attribute
            && self.has_tag(node, &["font"])
        {
            self.document.borrow_mut().remove_attribute(node, name);
        }
        let replaced = self.has_tag(node, look.clears);
        if !replaced && !self.has_tag(node, &["font", "span"]) {
            return Some(node);
        }
        let attributes = self
            .document
            .borrow()
            .element(node)
            .map(|element| element.attrs.clone())
            .unwrap_or_default();
        if attributes.is_empty() {
            return None;
        }
        if !replaced {
            return Some(node);
        }
        let span = self.new_element("span");
        for (name, value) in attributes {
            self.document.borrow_mut().set_attribute(span, &name, value);
        }
        Some(span)
    }

    fn strip_look(
        &mut self,
        host: NodeId,
        texts: &[NodeId],
        look: &Look,
    ) -> Result<(), ScriptError> {
        for &text in texts {
            loop {
                let ancestors = self
                    .document
                    .borrow()
                    .ancestors(text)
                    .take_while(|&node| node != host)
                    .collect::<Vec<_>>();
                let found = ancestors.into_iter().find(|&node| {
                    self.has_look(node, look)
                        && (self.has_tag(node, look.clears) || self.flow(node) == Flow::Inline)
                });
                let Some(found) = found else {
                    break;
                };
                let last = {
                    let document = self.document.borrow();
                    texts
                        .iter()
                        .copied()
                        .rfind(|&text| document.is_inclusive_ancestor(found, text))
                        .unwrap_or(text)
                };
                let parent = self.parent_of(found);
                let alone = self.isolate(text, last, parent)?;
                match self.without_look(alone, look) {
                    Some(kept) if kept == alone => {}
                    Some(kept) => {
                        let at = self.before(alone);
                        self.insert_at(at, kept)?;
                        self.move_children(alone, 0, kept)?;
                        self.remove_node(alone)?;
                    }
                    None => self.unwrap(alone)?,
                }
            }
        }
        Ok(())
    }

    fn write_look(&mut self, node: NodeId, look: &Look, with_css: bool) {
        match (look.element(with_css), &look.attribute) {
            ("font", Some((name, value))) => {
                self.document
                    .borrow_mut()
                    .set_attribute(node, name, value.clone());
            }
            ("span", _) => {
                let held = self
                    .declared(node, look.property)
                    .filter(|value| look.property == DECORATION && value != "none");
                let value = match held {
                    Some(held) => format!("{held} {}", look.value),
                    None => look.value.clone(),
                };
                self.set_inline_style(node, look.property, &value, false);
            }
            _ => {}
        }
    }

    // texts next to each other with what stands between them, as siblings one element can hold
    fn sibling_runs(&mut self, texts: &[NodeId]) -> Vec<Vec<NodeId>> {
        let mut runs = Vec::new();
        let mut rest = texts;
        while let Some((&first, later)) = rest.split_first() {
            rest = later;
            let mut run = vec![first];
            let mut between = Vec::new();
            let mut node = first;
            loop {
                let next = self.document.borrow().sibling(node, true);
                let Some(next) = next.filter(|&next| !self.stands_as_block(next)) else {
                    break;
                };
                node = next;
                let inside = {
                    let document = self.document.borrow();
                    std::iter::once(node)
                        .chain(document.descendants(node))
                        .filter(|&node| document.is_text(node) && document.node_length(node) > 0)
                        .collect::<Vec<_>>()
                };
                between.push(node);
                if inside.is_empty() {
                    continue;
                }
                if !rest.starts_with(&inside) {
                    break;
                }
                rest = &rest[inside.len()..];
                run.append(&mut between);
            }
            runs.push(run);
        }
        runs
    }

    fn put_look(&mut self, texts: &[NodeId], look: &Look) -> Result<(), ScriptError> {
        let with_css = self.editables.style_with_css;
        let name = look.element(with_css);
        for run in self.sibling_runs(texts) {
            let parent = self.parent_of(run[0]);
            let fills = self.document.borrow().children(parent) == run.as_slice();
            if fills && matches!(name, "font" | "span") && self.has_tag(parent, &[name]) {
                self.write_look(parent, look, with_css);
                self.join_alike(parent)?;
                continue;
            }
            let wrapper = self.new_element(name);
            self.write_look(wrapper, look, with_css);
            let at = self.before(run[0]);
            self.insert_at(at, wrapper)?;
            for node in run {
                self.insert_node(wrapper, node, None)?;
            }
            self.join_alike(wrapper)?;
        }
        Ok(())
    }

    // one element where two of the same kind would stand side by side
    fn join_alike(&mut self, node: NodeId) -> Result<(), ScriptError> {
        let previous = self.document.borrow().sibling(node, false);
        let mut node = node;
        if let Some(previous) = previous.filter(|&previous| self.is_alike(previous, node)) {
            self.move_children(node, 0, previous)?;
            self.remove_node(node)?;
            node = previous;
        }
        let next = self.document.borrow().sibling(node, true);
        if let Some(next) = next.filter(|&next| self.is_alike(node, next)) {
            self.move_children(next, 0, node)?;
            self.remove_node(next)?;
        }
        Ok(())
    }

    fn is_alike(&self, one: NodeId, other: NodeId) -> bool {
        let document = self.document.borrow();
        match (document.element(one), document.element(other)) {
            (Some(one), Some(other)) => one.name == other.name && one.attrs == other.attrs,
            _ => false,
        }
    }

    pub(super) fn toggle_format(
        &mut self,
        host: NodeId,
        texts: &[NodeId],
        format: &'static Format,
    ) -> Result<(), ScriptError> {
        let on = !texts
            .iter()
            .all(|&text| self.text_has_format(host, text, format));
        self.strip_look(host, texts, &format.look(true))?;
        if !on && format.off.is_none() {
            return Ok(());
        }
        let left = texts
            .iter()
            .copied()
            .filter(|&text| self.text_has_format(host, text, format) != on)
            .collect::<Vec<_>>();
        self.put_look(&left, &format.look(on))
    }

    pub(super) fn restyle(
        &mut self,
        host: NodeId,
        texts: &[NodeId],
        look: &Look,
    ) -> Result<(), ScriptError> {
        self.strip_look(host, texts, look)?;
        self.put_look(texts, look)
    }

    pub(super) fn clear_looks(
        &mut self,
        host: NodeId,
        texts: &[NodeId],
    ) -> Result<(), ScriptError> {
        for format in FORMATS {
            self.strip_look(host, texts, &format.look(true))?;
        }
        for property in ["color", "background-color", "font-family", "font-size"] {
            self.strip_look(host, texts, &Look::plain(property, String::new()))?;
        }
        for &text in texts {
            self.untag(host, text, &["font", "big", "small", "tt", "code", "mark"])?;
        }
        Ok(())
    }

    fn shows_format(&mut self, node: NodeId, format: &Format) -> Option<bool> {
        self.with_computed_styles(Some(node), |stylesheet, document, state| {
            stylesheet
                .computed_style(document, node, state)
                .map(|(style, _)| format.is_shown_by(&style))
        })
    }

    fn text_has_format(&mut self, host: NodeId, text: NodeId, format: &Format) -> bool {
        let mut node = self.parent_of(text);
        loop {
            match self.shows_format(node, format) {
                Some(true) => return true,
                Some(false) if format.is_inherited() => return false,
                Some(false) => {}
                None if self.has_tag(node, format.tags) => return true,
                None => {}
            }
            if node == host {
                return false;
            }
            node = self.parent_of(node);
        }
    }

    fn shell_element(&mut self, shell: &str) -> Result<Option<NodeId>, ScriptError> {
        let fragment = self.parse_fragment(shell)?;
        Ok(self.child_at(fragment, 0))
    }

    fn shells_have_format(
        &mut self,
        host: NodeId,
        caret: Boundary,
        shells: &[String],
        format: &Format,
    ) -> Result<bool, ScriptError> {
        for shell in shells.iter().rev() {
            let Some(node) = self.shell_element(shell)? else {
                continue;
            };
            if self.has_tag(node, format.tags) {
                return Ok(true);
            }
            if let Some(value) = self.declared(node, format.property) {
                let named = format.is_named_by(&value);
                if named || format.is_inherited() {
                    return Ok(named);
                }
            }
        }
        let block = self.block_of(host, caret.node);
        Ok(self.shows_format(block, format) == Some(true))
    }

    fn shells_without(
        &mut self,
        host: NodeId,
        caret: Boundary,
        look: &Look,
    ) -> Result<Vec<String>, ScriptError> {
        let mut shells = Vec::new();
        for shell in self.shells(host, caret)? {
            let Some(node) = self.shell_element(&shell)? else {
                continue;
            };
            let kept = if self.has_look(node, look) {
                self.without_look(node, look)
            } else {
                Some(node)
            };
            if let Some(node) = kept {
                shells.push(self.document.borrow().outer_html(node));
            }
        }
        Ok(shells)
    }

    fn add_shell(&mut self, shells: &mut Vec<String>, look: &Look) -> Result<(), ScriptError> {
        let with_css = self.editables.style_with_css;
        let name = look.element(with_css);
        let mut holder = None;
        if matches!(name, "font" | "span")
            && let Some(shell) = shells.last().cloned()
        {
            holder = self
                .shell_element(&shell)?
                .filter(|&node| self.has_tag(node, &[name]));
        }
        let node = match holder {
            Some(node) => {
                shells.pop();
                node
            }
            None => self.new_element(name),
        };
        self.write_look(node, look, with_css);
        shells.push(self.document.borrow().outer_html(node));
        Ok(())
    }

    // a format switched at a bare caret waits for what is typed next
    pub(super) fn toggle_typing_format(
        &mut self,
        host: NodeId,
        caret: Boundary,
        format: &'static Format,
    ) -> Result<(), ScriptError> {
        let shells = self.shells(host, caret)?;
        let on = !self.shells_have_format(host, caret, &shells, format)?;
        let mut shells = self.shells_without(host, caret, &format.look(true))?;
        if self.shells_have_format(host, caret, &shells, format)? != on
            && (on || format.off.is_some())
        {
            self.add_shell(&mut shells, &format.look(on))?;
        }
        self.editables.typing = Some(TypingStyle { at: caret, shells });
        Ok(())
    }

    pub(super) fn set_typing_look(
        &mut self,
        host: NodeId,
        caret: Boundary,
        look: &Look,
    ) -> Result<(), ScriptError> {
        let mut shells = self.shells_without(host, caret, look)?;
        self.add_shell(&mut shells, look)?;
        self.editables.typing = Some(TypingStyle { at: caret, shells });
        Ok(())
    }

    // whether all of the selected text has a format, and whether only some of it has
    fn format_spread(&mut self, format: &'static Format) -> Result<(bool, bool), ScriptError> {
        let Some((host, range)) = self.commanded_range() else {
            return Ok((false, false));
        };
        if range.start == range.end {
            let shells = self.shells(host, range.start)?;
            let on = self.shells_have_format(host, range.start, &shells, format)?;
            return Ok((on, false));
        }
        let range = self.trimmed(host, range);
        let texts = self.touched_texts(host, range);
        let count = texts
            .iter()
            .filter(|&&text| self.text_has_format(host, text, format))
            .count();
        let all = count > 0 && count == texts.len();
        Ok((all, count > 0 && !all))
    }

    pub(in crate::script) fn command_state(&mut self, command: &str) -> Result<bool, ScriptError> {
        Ok(match command {
            "stylewithcss" => self.editables.style_with_css,
            "insertorderedlist" | "insertunorderedlist" => self.lines_state(command),
            _ if blocks::aligned_by(command).is_some() => self.lines_state(command),
            _ => match format_named(command) {
                Some(format) => self.format_spread(format)?.0,
                None => false,
            },
        })
    }

    pub(in crate::script) fn command_is_mixed(
        &mut self,
        command: &str,
    ) -> Result<bool, ScriptError> {
        match format_named(command) {
            Some(format) => Ok(self.format_spread(format)?.1),
            None => Ok(false),
        }
    }

    pub(in crate::script) fn command_value(
        &mut self,
        command: &str,
    ) -> Result<String, ScriptError> {
        let property = match command {
            "defaultparagraphseparator" => return Ok(self.editables.paragraph().to_string()),
            "formatblock" => return Ok(self.selected_block_format()),
            "forecolor" => "color",
            "backcolor" => "background-color",
            "fontname" => "font-family",
            "fontsize" => "font-size",
            "stylewithcss" | "insertorderedlist" | "insertunorderedlist" => {
                return Ok(self.command_state(command)?.to_string());
            }
            _ if blocks::aligned_by(command).is_some() => {
                return Ok(self.selected_alignment().to_string());
            }
            _ if format_named(command).is_some() => {
                return Ok(self.command_state(command)?.to_string());
            }
            _ => return Ok(String::new()),
        };
        let Some((host, range)) = self.commanded_range() else {
            return Ok(String::new());
        };
        let start = if range.start == range.end {
            range.start.node
        } else {
            let range = self.trimmed(host, range);
            let touched = self.touched_texts(host, range);
            touched.first().copied().unwrap_or(range.start.node)
        };
        let element = if self.is_text(start) {
            self.parent_of(start)
        } else {
            start
        };
        let mut values = self.computed_values(element, None, false);
        let value = values.remove(property).unwrap_or_default();
        if command != "fontsize" {
            return Ok(value);
        }
        let Ok(pixels) = value.trim_end_matches("px").parse::<f32>() else {
            return Ok(String::new());
        };
        let mono = values
            .get("font-family")
            .is_some_and(|family| family == "monospace");
        let below = KEYWORD_FONT_SIZES[usize::from(mono)][1..]
            .windows(2)
            .take_while(|pair| pixels * 2.0 >= pair[0] + pair[1])
            .count();
        Ok((below + 1).to_string())
    }
}
