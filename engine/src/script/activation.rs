// what a click does once its listeners have run, and what a checkbox or radio button does ahead
// of them; and the form submissions a click leads to

use super::events::{EventRecord, HostEventFields, ListenerTarget};
use super::*;
use crate::navigation::OpenIn;

// a checkbox or radio button as it was before the click now on its way to the listeners
pub(super) struct Toggled {
    checked: bool,
    indeterminate: bool,
    // the radio button of the group that was on
    previous: Option<NodeId>,
}

impl ScriptRuntime {
    // a click of the pointer, which focuses what it lands on unless a press already has
    pub(super) fn click(&mut self, node: NodeId) -> Result<bool, ScriptError> {
        if self.is_disabled(node) {
            return Ok(false);
        }
        let focused = !self.take_press() && self.focus_node(node)?;
        let event = self.host_event("click", HostEventFields::default());
        let handled = self.dispatch(&event, ListenerTarget::Node(node))?;
        self.drain_microtasks()?;
        Ok(handled || focused)
    }

    // a click no pointer made: element.click(), which isn't trusted, or a key that presses the
    // focused control, which is
    pub(super) fn simulate_click(
        &mut self,
        node: NodeId,
        trusted: bool,
    ) -> Result<bool, ScriptError> {
        if self.is_disabled(node) {
            return Ok(false);
        }
        let event = self.new_event(
            "PointerEvent",
            "click".to_string(),
            true,
            true,
            true,
            trusted,
        );
        event.set_field("pointerId", Value::Number(-1.0));
        event.set_field("which", Value::Number(1.0));
        event.set_field("view", Value::Window);
        let handled = self.dispatch(&event, ListenerTarget::Node(node))?;
        self.drain_microtasks()?;
        Ok(handled)
    }

    pub(super) fn is_link(&self, node: NodeId) -> bool {
        self.with_element(node, |element| {
            element.name == "a" && element.attr("href").is_some()
        })
        .unwrap_or(false)
    }

    // the address of the link a node is in
    pub(crate) fn link_around(&self, node: NodeId) -> Option<String> {
        self.link_target(node).map(|(_, url)| url)
    }

    pub(super) fn link_target(&self, node: NodeId) -> Option<(NodeId, String)> {
        let (link, href) = {
            let document = self.document.borrow();
            std::iter::once(node)
                .chain(document.event_ancestors(node))
                .find_map(|node| {
                    let element = document.element(node).filter(|el| el.name == "a")?;
                    Some((node, element.attr("href")?.to_string()))
                })?
        };
        let url = self.resolve_node_url(link, &href);
        Some((link, url.map_or(href, |url| url.to_string())))
    }

    // a space pressed on a button, checkbox or radio button clicks it when it is let go
    pub(super) fn hold_space(&mut self, node: NodeId) {
        let pressable = self.is_button(node)
            || matches!(self.input_type(node).as_deref(), Some("checkbox" | "radio"));
        self.space_press = pressable.then_some(node);
    }

    fn is_button(&self, node: NodeId) -> bool {
        self.button_type(node).is_some()
            || matches!(self.input_type(node).as_deref(), Some("color" | "file"))
            || self.details_of_summary(node).is_some()
    }

    // what Enter, Space and the arrows do to a focused control that isn't a text field
    pub(super) fn press_control(&mut self, node: NodeId, key: &str) -> Result<bool, ScriptError> {
        #[cfg(feature = "media")]
        if self.is_media_element(node) && self.media_key(node, key)? {
            return Ok(true);
        }
        let kind = self.input_type(node);
        match key {
            "Enter" if self.is_link(node) || self.is_button(node) => {
                self.simulate_click(node, true)?
            }
            "Enter" if kind.is_some() => self.submit_implicitly(node)?,
            // the click comes once the key is let go
            " " => return Ok(self.space_press == Some(node)),
            "ArrowUp" | "ArrowLeft" | "ArrowDown" | "ArrowRight"
                if kind.as_deref() == Some("radio") =>
            {
                self.step_radio_group(node, matches!(key, "ArrowDown" | "ArrowRight"))?
            }
            _ => return Ok(false),
        };
        Ok(true)
    }

    pub(super) fn release_space(&mut self, node: NodeId) -> Result<bool, ScriptError> {
        let pressed = self.space_press.take() == Some(node);
        let on = self.input_type(node).as_deref() == Some("radio") && self.is_control_checked(node);
        if !pressed || on {
            return Ok(false);
        }
        self.simulate_click(node, true)?;
        Ok(true)
    }

    fn step_radio_group(&mut self, node: NodeId, forward: bool) -> Result<bool, ScriptError> {
        let group = self.radio_group(node);
        let Some(at) = group.iter().position(|&other| other == node) else {
            return Ok(false);
        };
        for step in 1..group.len() {
            let offset = if forward { step } else { group.len() - step };
            let next = group[(at + offset) % group.len()];
            if self.focus_node(next)? {
                self.reveal_focus()?;
                return self.simulate_click(next, true);
            }
        }
        Ok(false)
    }

    // Enter in a field submits its form through the first submit button, or without one when
    // the form has no other field to fill in
    pub(super) fn submit_implicitly(&mut self, field: NodeId) -> Result<bool, ScriptError> {
        let (form, controls) = {
            let document = self.document.borrow();
            let Some(form) = document.form_owner(field) else {
                return Ok(false);
            };
            (form, document.form_controls(form).unwrap_or_default())
        };
        if let Some(&button) = controls.iter().find(|&&node| self.is_submit_button(node)) {
            return self.simulate_click(button, true);
        }
        let is_field = |node: NodeId| self.input_type(node).is_some() && self.is_text_control(node);
        if !is_field(field) || controls.iter().filter(|&&node| is_field(node)).count() > 1 {
            return Ok(false);
        }
        self.request_submit(form, None)?;
        Ok(true)
    }

    // the element whose default action a click runs: the innermost one on its path that has
    // something to do, so a link around a plain button still follows
    pub(super) fn activation_target(
        &self,
        event: &EventRecord,
        target: ListenerTarget,
        path: &[ListenerTarget],
    ) -> Option<NodeId> {
        if !matches!(event.interface, "PointerEvent" | "MouseEvent")
            || event.event_type() != "click"
        {
            return None;
        }
        let ListenerTarget::Node(target) = target else {
            return None;
        };
        let reach = if event.bubbles() { path.len() } else { 1 };
        let document = self.document.borrow();
        path.iter().take(reach).find_map(|item| {
            let ListenerTarget::Node(node) = *item else {
                return None;
            };
            let element = document.element(node)?;
            match element.name.as_str() {
                "input"
                    if element.attr("type").is_some_and(|kind| {
                        ["checkbox", "file", "radio"]
                            .iter()
                            .any(|known| kind.eq_ignore_ascii_case(known))
                    }) =>
                {
                    true
                }
                "button" | "input" => {
                    !self.is_disabled(node)
                        && (self.popover_target(node).is_some()
                            || self.command_target(node).is_some()
                            || (document.form_owner(node).is_some()
                                && self.button_type(node).is_some_and(|kind| kind != "button")))
                }
                "label" => self.label_activation_control(node, target).is_some(),
                "a" => element.attr("href").is_some(),
                "summary" => {
                    self.details_of_summary(node).is_some()
                        && !self.interactive_between(target, node)
                }
                _ => false,
            }
            .then_some(node)
        })
    }

    // whether a control or link between a clicked node and the label or summary around it takes
    // the click for itself
    fn interactive_between(&self, target: NodeId, outer: NodeId) -> bool {
        let document = self.document.borrow();
        std::iter::once(target)
            .chain(document.ancestors(target))
            .take_while(|&node| node != outer)
            .any(|node| {
                document
                    .element(node)
                    .is_some_and(|element| match element.name.as_str() {
                        "a" => element.attr("href").is_some(),
                        name => {
                            matches!(name, "button" | "input" | "label" | "select" | "textarea")
                        }
                    })
            })
    }

    pub(super) fn input_type(&self, node: NodeId) -> Option<String> {
        self.with_element(node, |element| {
            (element.name == "input").then(|| {
                element
                    .attr("type")
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default()
            })
        })
        .flatten()
    }

    // a checkbox or radio button changes before the click's listeners look at it
    pub(super) fn pre_activate(&mut self, node: NodeId) -> Option<Toggled> {
        let radio = match self.input_type(node)?.as_str() {
            "checkbox" => false,
            "radio" => true,
            _ => return None,
        };
        let toggled = Toggled {
            checked: self.is_control_checked(node),
            indeterminate: !radio && self.indeterminate.remove(&node),
            previous: self
                .radio_group(node)
                .into_iter()
                .find(|&other| other != node && self.is_control_checked(other)),
        };
        let handle = self.node_handle(node);
        self.set_element_checked(&handle, radio || !toggled.checked);
        Some(toggled)
    }

    pub(super) fn undo_pre_activation(&mut self, node: NodeId, toggled: &Toggled) {
        if toggled.indeterminate {
            self.indeterminate.insert(node);
        }
        let handle = self.node_handle(node);
        self.set_element_checked(&handle, toggled.checked);
        if let Some(previous) = toggled.previous {
            let handle = self.node_handle(previous);
            self.set_element_checked(&handle, true);
        }
    }

    // the default action of a click at `target` that no listener prevented
    pub(super) fn activate(
        &mut self,
        node: NodeId,
        target: NodeId,
        toggled: Option<&Toggled>,
        event: &EventRecord,
    ) -> Result<bool, ScriptError> {
        let trusted = event.is_trusted();
        if let Some(toggled) = toggled {
            // a radio button that was on already has nothing to report
            let radio = self.input_type(node).as_deref() == Some("radio");
            if self.document.borrow().is_connected(node)
                && !(radio && toggled.checked == self.is_control_checked(node))
            {
                self.fire_value_input(node)?;
                self.dispatch_event(node, "change")?;
            }
            return Ok(false);
        }
        if let Some(control) = self.label_activation_control(node, target) {
            let focused = self.focus_node(control)?;
            let clicked = if trusted {
                self.click(control)?
            } else {
                self.simulate_click(control, false)?
            };
            return Ok(clicked || focused);
        }
        if self.is_disabled(node) {
            return Ok(false);
        }
        if self.input_type(node).as_deref() == Some("file") {
            if trusted || self.transiently_active() {
                self.open_file_picker(node)?;
            } else {
                self.report("File chooser dialog can only be shown with a user activation.");
            }
            return Ok(false);
        }
        if let Some(details) = self.details_of_summary(node) {
            self.toggle_details(details);
            return Ok(false);
        }
        self.invoke_target(node)?;
        let form = self.document.borrow().form_owner(node);
        if let Some(form) = form {
            if self.is_submit_button(node) {
                self.navigation.by_user = trusted;
                let submitted = self.request_submit(form, Some(node));
                self.navigation.by_user = false;
                submitted?;
            } else if self.button_type(node).as_deref() == Some("reset") {
                self.reset_form(form)?;
            }
        }
        let link = self
            .with_element(node, |element| {
                (element.name == "a").then(|| {
                    let target = element.attr("target").unwrap_or_default().to_string();
                    let download = element.attr("download").map(str::to_string);
                    Some((element.attr("href")?.to_string(), target, download))
                })
            })
            .flatten()
            .flatten();
        // a link inside editable text is text to edit
        if !self.is_leaving()
            && self.editing_host(node).is_none()
            && let Some((mut reference, target, download)) = link
        {
            let sandbox = self.sandbox_around(node);
            let held = |key| matches!(event.field(key), Some(Value::Bool(true)));
            let place = match (held("ctrlKey"), held("shiftKey")) {
                _ if !(trusted && self.web_mode) => None,
                (true, false) => Some(OpenIn::BackgroundTab),
                (true, true) => Some(OpenIn::Tab),
                (false, true) => Some(OpenIn::Window),
                (false, false) => None,
            };
            // a frame handles its own fragments, while a page's base can move even a fragment
            let custom_base = match self.frame_of_node(node) {
                Some(_) => !reference.trim_start().starts_with('#'),
                None => self.web_mode && self.document.borrow().has_base_element(),
            };
            if place.is_some() || custom_base {
                let Some(url) = self.resolve_node_url(node, &reference) else {
                    return Ok(false);
                };
                reference = url.to_string();
            }
            let saved = (download.as_deref())
                .filter(|_| self.web_mode)
                .and_then(|name| self.saved_by_link(node, &reference, name));
            if let Some(save) = saved {
                if self.unless_sandboxed(sandbox.downloads, "a download", "allow-downloads") {
                    self.queue_navigation(NavigationRequest::Save(save));
                }
            } else if let Some(place) = place {
                self.open_apart(reference, place, self.frame_of_node(node));
            } else if let Some(link) = self.target_link(node, &target) {
                let url = (self.resolve_node_url(node, &reference))
                    .map_or(reference, |url| url.to_string());
                self.navigate_link(&link, &url, self.frame_around(node))?;
            } else if self.opens_apart(&target) {
                let url = (self.resolve_node_url(node, &reference))
                    .map_or(reference, |url| url.to_string());
                self.open_target(node, url, &target)?;
            } else if let Some(owner) = self.target_frame(node, &target) {
                if !self.may_leave_frame(node, Some(owner)) {
                    return Ok(false);
                }
                self.navigate_frame_address(owner, &reference, Some(node))?;
            } else if self.may_leave_frame(node, None) {
                self.navigation.next.source = Some(node);
                self.navigation.next.download = download;
                self.navigation.by_user = trusted;
                let requested = self.request_location_navigation(reference, false);
                self.navigation.by_user = false;
                self.navigation.next = Default::default();
                requested?;
            }
        }
        Ok(false)
    }

    fn label_activation_control(&self, label: NodeId, target: NodeId) -> Option<NodeId> {
        let document = self.document.borrow();
        let control = document.label_control(label)?;
        (!document.is_inclusive_ancestor(control, target)
            && !self.interactive_between(target, label))
        .then_some(control)
    }

    // the radio buttons that share a name and a form, or a name outside of any form
    pub(super) fn radio_group(&self, node: NodeId) -> Vec<NodeId> {
        let document = self.document.borrow();
        if let Some(group) = document.radio_group(node) {
            return group;
        }
        let name_of = |node: NodeId| {
            let element = document.element(node)?;
            let radio = element.name == "input"
                && element
                    .attr("type")
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("radio"));
            element
                .attr("name")
                .filter(|name| radio && !name.is_empty())
        };
        let Some(name) = name_of(node) else {
            return Vec::new();
        };
        document
            .descendants(document.tree_root(node))
            .filter(|&other| name_of(other) == Some(name) && document.form_owner(other).is_none())
            .collect()
    }

    // the input event of a control that holds something other than typed text
    pub(super) fn fire_value_input(&mut self, node: NodeId) -> Result<(), ScriptError> {
        let event = self.new_event("Event", "input".to_string(), true, false, true, true);
        self.dispatch(&event, ListenerTarget::Node(node))?;
        Ok(())
    }

    // the type of a button, or of an input that is one
    pub(super) fn button_type(&self, node: NodeId) -> Option<String> {
        self.with_element(node, |element| {
            let kind = element.attr("type").map(str::to_ascii_lowercase);
            match element.name.as_str() {
                "button" => Some(crate::css::button_type(element).to_string()),
                "input" => kind.filter(|kind| {
                    matches!(kind.as_str(), "button" | "image" | "reset" | "submit")
                }),
                _ => None,
            }
        })
        .flatten()
    }

    pub(super) fn is_submit_button(&self, node: NodeId) -> bool {
        matches!(self.button_type(node).as_deref(), Some("image" | "submit"))
    }

    // the submit button requestSubmit and FormData take, which has to belong to the form
    pub(super) fn submitter_argument(
        &mut self,
        form: NodeId,
        value: &Value,
    ) -> Result<NodeId, ScriptError> {
        let Value::Element(handle) = value else {
            return Err(self.type_error("The submitter is not of type 'HTMLElement'."));
        };
        if !self.is_submit_button(handle.id) {
            return Err(self.type_error("The specified element is not a submit button."));
        }
        if self.document.borrow().form_owner(handle.id) != Some(form) {
            return Err(self.throw_value(dom_exception(
                "NotFoundError",
                "The specified element is not owned by this form element.",
            )));
        }
        Ok(handle.id)
    }

    pub(super) fn request_submit(
        &mut self,
        form: NodeId,
        submitter: Option<NodeId>,
    ) -> Result<(), ScriptError> {
        if !self.may_submit(form) {
            return Ok(());
        }
        let bypass_validation = {
            let document = self.document.borrow();
            document.attribute(form, "novalidate").is_some()
                || submitter
                    .is_some_and(|node| document.attribute(node, "formnovalidate").is_some())
        };
        if !bypass_validation && !self.check_validity(form)? {
            return Ok(());
        }
        let event = self.host_event("submit", HostEventFields::default());
        let button = submitter.map_or(Value::Null, |node| self.node_value(node));
        event.set_field("submitter", button);
        self.dispatch(&event, ListenerTarget::Node(form))?;
        self.drain_microtasks()?;
        if !event.canceled() {
            self.submit_form(form, submitter)?;
        }
        Ok(())
    }

    // a form with method=dialog closes the dialog around it, with the button's value as result
    pub(super) fn submit_to_dialog(
        &mut self,
        form: NodeId,
        submitter: Option<NodeId>,
    ) -> Result<(), ScriptError> {
        let (dialog, result) = {
            let document = self.document.borrow();
            let dialog = document.ancestors(form).find(|&node| {
                document
                    .element(node)
                    .is_some_and(|element| element.name == "dialog")
            });
            let result = submitter
                .and_then(|node| document.attribute(node, "value"))
                .map(str::to_string);
            (dialog, result)
        };
        match dialog {
            Some(dialog) => self.close_dialog(dialog, result, submitter),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(html: &str, script: &str) -> String {
        let document = Rc::new(RefCell::new(
            Document::parse(html).expect("html should parse"),
        ));
        let mut runtime = ScriptRuntime::new(document.clone());
        let helpers = r#"
            const host = document.getElementById("host");
            const log = [];
            const make = (html) => { host.innerHTML = html; return host.firstElementChild; };
            const all = (selector) => [...host.querySelectorAll(selector)];
        "#;
        runtime
            .execute(&format!(
                "{helpers}{script}\nhost.textContent = log.join(' ');"
            ))
            .expect("the script should run");
        let document = document.borrow();
        let host = document.find_element_by_id("host").expect("a host element");
        document.element_text_content(host).unwrap_or_default()
    }

    #[test]
    fn a_checkbox_changes_before_its_click_listeners_run() {
        let log = run(
            "<div id=host></div>",
            r#"
            const box = make("<input type=checkbox>");
            for (const type of ["click", "input", "change"])
                box.addEventListener(type, (e) => log.push(type, box.checked, e.constructor.name, e.isTrusted));
            box.click();
            box.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true }));
            box.dispatchEvent(new Event("click", { bubbles: true, cancelable: true }));
            log.push("|");
            box.indeterminate = true;
            box.addEventListener("click", (e) => e.preventDefault(), { once: true });
            box.click();
            log.push(box.checked, box.indeterminate);
            "#,
        );
        assert_eq!(
            log,
            "click true PointerEvent false input true Event true change true Event true \
             click false MouseEvent false input false Event true change false Event true \
             click false Event false | click true PointerEvent false false true"
        );
    }

    #[test]
    fn a_radio_button_turns_off_the_rest_of_its_group_without_a_form() {
        let log = run(
            "<div id=host></div>",
            r#"
            make("<input type=radio name=a checked><input type=radio name=a><form><input type=radio name=a checked></form>");
            const radios = all("input");
            const states = () => log.push(radios.map((radio) => Number(radio.checked)).join(""));
            radios[1].addEventListener("click", (e) => { states(); if (log.length < 2) e.preventDefault(); });
            radios[1].addEventListener("change", () => log.push("change"));
            radios[1].click();
            states();
            radios[1].click();
            radios[1].click();
            radios[0].checked = true;
            states();
            "#,
        );
        assert_eq!(log, "011 101 011 change 011 101");
    }

    #[test]
    fn a_click_runs_the_innermost_default_action_there_is() {
        let log = run(
            "<div id=host></div>",
            r#"
            const form = make("<form><button name=go value=1><b>go</b></button><button type=button><i>no</i></button><input name=field value=2></form>");
            form.addEventListener("submit", (e) => {
                e.preventDefault();
                log.push("submit", e.submitter?.name, [...new FormData(form, e.submitter)].join(";"));
            });
            all("b")[0].click();
            all("i")[0].click();
            all("b")[0].dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true }));
            form.requestSubmit();
            try { form.requestSubmit(all("i")[0]); } catch (error) { log.push(error.name); }
            make("<form id=far></form>");
            host.insertAdjacentHTML("beforeend", "<button form=far>go</button>");
            host.addEventListener("submit", (e) => { e.preventDefault(); log.push(e.target.id); }, { once: true });
            all("button")[0].click();
            make("<label><input type=checkbox><button type=button>a</button><span>b</span></label>");
            all("button")[0].click();
            log.push(all("input")[0].checked);
            all("span")[0].click();
            log.push(all("input")[0].checked);
            make("<details><summary><button type=button>a</button><span>b</span></summary></details>");
            all("button")[0].click();
            log.push(host.firstChild.open);
            all("span")[0].click();
            log.push(host.firstChild.open);
            "#,
        );
        assert_eq!(
            log,
            "submit go go,1;field,2 submit go go,1;field,2 submit  field,2 TypeError far \
             false true false true"
        );
    }

    #[test]
    fn a_form_in_a_dialog_closes_it_with_the_button_that_submitted() {
        let log = run(
            "<div id=host></div>",
            r#"
            const dialog = make("<dialog><form method=dialog><button value=yes>ok</button></form></dialog>");
            dialog.showModal();
            all("button")[0].click();
            log.push(dialog.open, dialog.returnValue);
            "#,
        );
        assert_eq!(log, "false yes");
    }

    #[test]
    fn microtasks_wait_for_the_script_that_queued_them() {
        let log = run(
            "<div id=host></div>",
            r#"
            const form = make("<form><button type=button>a</button><input></form>");
            const note = (name) => () => { log.push(name); queueMicrotask(() => log.push("micro")); };
            all("button")[0].addEventListener("click", note("click"));
            all("input")[0].addEventListener("focus", note("focus"));
            form.addEventListener("reset", note("reset"));
            all("button")[0].click();
            all("input")[0].focus();
            form.reset();
            log.push("after");
            "#,
        );
        assert_eq!(log, "click focus reset after");
    }

    #[test]
    fn an_input_type_is_one_a_browser_knows() {
        let log = run(
            "<div id=host></div>",
            r#"
            for (const html of ["<input>", "<input type>", "<input type=wat>", "<input type=EMAIL>", "<output>", "<fieldset>", "<ol type=a>"])
                log.push(make(html).type);
            "#,
        );
        assert_eq!(log, "text text text email output fieldset a");
    }
}
