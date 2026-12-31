// dialog elements: show, showModal and close, the top layer modal dialogs are drawn in, and the
// cancel escape asks for before a modal dialog closes; and popovers, which share that layer

use super::close_watchers::Closable;
use super::interfaces::Access;
use super::realm::Native;
use super::*;

#[derive(Default)]
pub(super) struct DialogState {
    return_value: String,
    // where focus goes back to when the dialog closes
    previous_focus: Option<NodeId>,
}

impl ScriptRuntime {
    pub(super) fn dialog_member(
        &mut self,
        handle: &ElementHandle,
        name: &str,
        access: Access,
        first: Value,
    ) -> Result<Value, ScriptError> {
        let node = handle.id;
        match (name, access) {
            ("returnValue", Access::Get) => Ok(Value::String(
                self.dialogs
                    .get(&node)
                    .map(|dialog| dialog.return_value.clone())
                    .unwrap_or_default()
                    .into(),
            )),
            ("returnValue", _) => {
                let value = self.coerce_string(first)?;
                self.dialogs.entry(node).or_default().return_value = value;
                Ok(Value::Undefined)
            }
            ("showModal", _) => self.show_dialog(node, true),
            ("show", _) => self.show_dialog(node, false),
            ("close", _) => {
                let result = match first {
                    Value::Undefined => None,
                    value => Some(self.coerce_string(value)?),
                };
                self.close_dialog(node, result, None)?;
                Ok(Value::Undefined)
            }
            ("closedBy", Access::Get) => Ok(Value::String(self.closed_by(node).into())),
            ("closedBy", _) => {
                let value = self.coerce_string(first)?;
                self.set_element_attribute(handle, "closedby", value);
                Ok(Value::Undefined)
            }
            _ => {
                let result = match first {
                    Value::Undefined => None,
                    value => Some(self.coerce_string(value)?),
                };
                self.request_close(Closable::Element(node), result, None, false)?;
                Ok(Value::Undefined)
            }
        }
    }

    // what closes a dialog besides script: any, closerequest or none
    pub(super) fn closed_by(&self, node: NodeId) -> &'static str {
        let value = self
            .document
            .borrow()
            .attribute(node, "closedby")
            .map(str::to_ascii_lowercase);
        match value.as_deref() {
            Some("any") => "any",
            Some("closerequest") => "closerequest",
            Some("none") => "none",
            _ if self.is_modal(node) => "closerequest",
            _ => "none",
        }
    }

    // whether a dialog of the page or of a frame is open as a modal one
    pub(super) fn is_modal(&self, node: NodeId) -> bool {
        self.top_layer.contains(&node)
            && !self.popovers.contains(&node)
            && self.dialog_open(node)
            && self.stands_in_a_page(node)
    }

    // the connected open modal dialogs, bottom first
    pub(super) fn modal_dialogs(&self) -> Vec<NodeId> {
        let document = self.document.borrow();
        self.top_layer
            .iter()
            .copied()
            .filter(|&node| {
                document.is_connected(node)
                    && document.attribute(node, "open").is_some()
                    && !self.popovers.contains(&node)
            })
            .collect()
    }

    // the document element already fills the viewport at the root of layout
    pub(super) fn top_layer_elements(&self) -> Vec<NodeId> {
        let document = self.document.borrow();
        let mut layer: Vec<_> = self
            .top_layer
            .iter()
            .copied()
            .filter(|&node| {
                document.is_connected(node)
                    && (self.popovers.contains(&node) || document.attribute(node, "open").is_some())
            })
            .collect();
        if let Some(node) = self.fullscreen_element
            && document.is_connected(node)
            && Some(node) != document.document_element()
        {
            layer.push(node);
        }
        layer
    }

    // the popover attribute's state: auto, manual or hint, none without the attribute
    fn popover_kind(&self, node: NodeId) -> Option<&'static str> {
        let value = self
            .document
            .borrow()
            .attribute(node, "popover")?
            .to_ascii_lowercase();
        Some(match value.as_str() {
            "" | "auto" => "auto",
            "hint" => "hint",
            _ => "manual",
        })
    }

    // auto and hint popovers close each other and close on escape or a press outside
    fn light_dismissable(&self, node: NodeId) -> bool {
        self.popover_kind(node).is_some_and(|kind| kind != "manual")
    }

    pub(super) fn topmost_auto_popover(&self) -> Option<NodeId> {
        self.popovers
            .iter()
            .rev()
            .copied()
            .find(|&node| self.light_dismissable(node))
    }

    pub(super) fn popover_member(
        &mut self,
        handle: &ElementHandle,
        name: &str,
        access: Access,
        first: Value,
    ) -> Result<Value, ScriptError> {
        let node = handle.id;
        Ok(match (name, access) {
            ("popover", Access::Get) => self
                .popover_kind(node)
                .map_or(Value::Null, |kind| Value::String(kind.into())),
            ("popover", _) => {
                if matches!(first, Value::Null) {
                    self.remove_element_attribute(handle, "popover");
                } else {
                    let value = self.coerce_string(first)?;
                    self.set_element_attribute(handle, "popover", value);
                }
                Value::Undefined
            }
            ("popoverTargetAction", Access::Get) => {
                Value::String(self.popover_target_action(node).into())
            }
            ("popoverTargetAction", _) => {
                let value = self.coerce_string(first)?;
                self.set_element_attribute(handle, "popovertargetaction", value);
                Value::Undefined
            }
            ("showPopover", _) => {
                let source = self.popover_source(&first)?;
                self.show_popover(node, source)?;
                Value::Undefined
            }
            ("hidePopover", _) => {
                self.check_popover(node)?;
                self.hide_popover(node, None)?;
                Value::Undefined
            }
            _ => {
                // togglePopover takes a boolean or { force, source }
                let source = self.popover_source(&first)?;
                let force = match first {
                    Value::Undefined => None,
                    options if !super::operations::is_primitive(&options) => {
                        match self.get_property(&options, "force")? {
                            Value::Undefined => None,
                            force => Some(force.truthy()),
                        }
                    }
                    force => Some(force.truthy()),
                };
                let showing = self.popovers.contains(&node);
                match force.unwrap_or(!showing) {
                    true if !showing => self.show_popover(node, source)?,
                    false if showing => self.hide_popover(node, None)?,
                    _ => self.check_popover(node)?,
                }
                Value::Bool(self.popovers.contains(&node))
            }
        })
    }

    fn popover_source(&mut self, options: &Value) -> Result<Option<NodeId>, ScriptError> {
        if super::operations::is_primitive(options) {
            return Ok(None);
        }
        match self.get_property(options, "source")? {
            Value::Undefined => Ok(None),
            Value::Element(source) => Ok(Some(source.id)),
            _ => Err(self.type_error(
                "Failed to read the 'source' property from 'ShowPopoverOptions': Failed to convert value to 'HTMLElement'.",
            )),
        }
    }

    fn popover_target_action(&self, node: NodeId) -> &'static str {
        match self
            .document
            .borrow()
            .attribute(node, "popovertargetaction")
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("show") => "show",
            Some("hide") => "hide",
            _ => "toggle",
        }
    }

    fn check_popover(&mut self, node: NodeId) -> Result<(), ScriptError> {
        if self.popover_kind(node).is_none() {
            return Err(self.throw_value(dom_exception(
                "NotSupportedError",
                "Not supported on elements that do not have a valid value for the 'popover' attribute.",
            )));
        }
        Ok(())
    }

    fn before_toggle(
        &mut self,
        node: NodeId,
        opening: bool,
        source: Option<NodeId>,
    ) -> Result<bool, ScriptError> {
        let (old, new) = if opening {
            ("closed", "open")
        } else {
            ("open", "closed")
        };
        // only opening can be refused
        let event = self.new_event(
            "ToggleEvent",
            "beforetoggle".to_string(),
            false,
            opening,
            source.is_some(),
            true,
        );
        event.set_field("oldState", Value::String(old.into()));
        event.set_field("newState", Value::String(new.into()));
        if let Some(source) = source {
            event.set_field("source", self.node_value(source));
        }
        self.dispatch(&event, events::ListenerTarget::Node(node))?;
        Ok(!event.canceled())
    }

    fn show_popover(&mut self, node: NodeId, source: Option<NodeId>) -> Result<(), ScriptError> {
        self.check_popover(node)?;
        if self.popovers.contains(&node) {
            return Ok(());
        }
        if !self.stands_in_a_page(node) {
            return Err(self.throw_value(dom_exception(
                "InvalidStateError",
                "Invalid on disconnected popover elements.",
            )));
        }
        if self.is_modal(node) {
            return Err(self.throw_value(dom_exception(
                "InvalidStateError",
                "Invalid on popover elements that are open modal dialogs.",
            )));
        }
        if !self.before_toggle(node, true, source)? {
            return Ok(());
        }
        // a listener may have shown it, removed it or taken the attribute away
        if self.popovers.contains(&node)
            || self.popover_kind(node).is_none()
            || !self.stands_in_a_page(node)
        {
            return Ok(());
        }
        if self.light_dismissable(node) {
            // auto popovers that do not hold this one close first, newest first
            let closing = self
                .popovers
                .iter()
                .rev()
                .copied()
                .filter(|&open| {
                    self.light_dismissable(open)
                        && !self.document.borrow().is_inclusive_ancestor(open, node)
                })
                .collect::<Vec<_>>();
            for open in closing {
                self.hide_popover(open, None)?;
            }
        }
        self.popovers.push(node);
        self.top_layer.retain(|&entry| entry != node);
        self.top_layer.push(node);
        if self.light_dismissable(node) {
            self.watch_for_close(Closable::Element(node));
        }
        self.queue_toggle(node, false, source);
        Ok(())
    }

    pub(super) fn hide_popover(
        &mut self,
        node: NodeId,
        source: Option<NodeId>,
    ) -> Result<(), ScriptError> {
        let Some(index) = self.popovers.iter().position(|&open| open == node) else {
            return Ok(());
        };
        // an auto popover takes the auto popovers shown above it down first
        if self.light_dismissable(node) {
            let above = self.popovers[index + 1..]
                .iter()
                .rev()
                .copied()
                .filter(|&open| self.light_dismissable(open))
                .collect::<Vec<_>>();
            for open in above {
                self.hide_popover(open, None)?;
            }
        }
        self.before_toggle(node, false, source)?;
        self.popovers.retain(|&open| open != node);
        self.top_layer.retain(|&entry| entry != node);
        self.closers.remove(Closable::Element(node));
        self.queue_toggle(node, true, source);
        Ok(())
    }

    // one toggle event per popover, dialog or details, from the state its first change left to the one
    // it is in when the event fires; a later change moves the event behind it, as browsers
    // coalesce them
    pub(super) fn queue_toggle(&mut self, node: NodeId, was_open: bool, source: Option<NodeId>) {
        let toggle = self.toggles.entry(node).or_insert((was_open, 0, None));
        toggle.1 += 1;
        toggle.2 = source;
        self.schedule_native_task(Native::Toggle(node));
    }

    // the parser adding open to a details queues its toggle event like any other change
    pub(crate) fn queue_parsed_details_toggles(&mut self) {
        let open = {
            let document = self.document.borrow();
            document
                .descendants(self.document_node())
                .filter(|&node| self.is_details(node) && document.attribute(node, "open").is_some())
                .collect::<Vec<_>>()
        };
        for node in open {
            self.queue_toggle(node, false, None);
        }
    }

    fn is_dialog(&self, node: NodeId) -> bool {
        self.document.borrow().element(node).is_some_and(|element| {
            element.name == "dialog" && element.namespace == crate::dom::Namespace::Html
        })
    }

    pub(super) fn is_details(&self, node: NodeId) -> bool {
        self.document.borrow().element(node).is_some_and(|element| {
            element.name == "details" && element.namespace == crate::dom::Namespace::Html
        })
    }

    // the details element a summary opens and closes: only the first summary in it does
    pub(super) fn details_of_summary(&self, node: NodeId) -> Option<NodeId> {
        let document = self.document.borrow();
        let is_summary = |node: NodeId| {
            document.element(node).is_some_and(|element| {
                element.name == "summary" && element.namespace == crate::dom::Namespace::Html
            })
        };
        if !is_summary(node) {
            return None;
        }
        let parent = document.parent(node)?;
        let first = document
            .element_children(parent)
            .find(|&child| is_summary(child));
        (first == Some(node) && self.is_details(parent)).then_some(parent)
    }

    pub(super) fn hidden_until_found(&self, node: NodeId) -> bool {
        self.document.borrow().element(node).is_some_and(|element| {
            element.namespace == crate::dom::Namespace::Html
                && element
                    .attr("hidden")
                    .is_some_and(|s| s.eq_ignore_ascii_case("until-found"))
        })
    }

    pub(super) fn reveal_ancestors(&mut self, target: NodeId) -> Result<(), ScriptError> {
        enum Reveal {
            Hidden(NodeId),
            Details(NodeId),
        }
        let mut path = Vec::new();
        {
            let document = self.document.borrow();
            for node in std::iter::once(target).chain(document.event_ancestors(target)) {
                if self.hidden_until_found(node) {
                    path.push(Reveal::Hidden(node));
                }
                if let Some(parent) = document.parent(node)
                    && self.is_details(parent)
                    && document.attribute(parent, "open").is_none()
                    && self.details_of_summary(node).is_none()
                {
                    path.push(Reveal::Details(parent));
                }
            }
        }
        // a beforematch listener may detach the target or take over opening a panel
        for item in path {
            match item {
                Reveal::Hidden(node) => {
                    let ready =
                        |rt: &Self| rt.connected_to_document(node) && rt.hidden_until_found(node);
                    if !ready(self) {
                        break;
                    }
                    self.dispatch_event(node, "beforematch")?;
                    if !ready(self) {
                        break;
                    }
                    let handle = self.node_handle(node);
                    self.remove_element_attribute(&handle, "hidden");
                }
                Reveal::Details(node) => {
                    if !self.connected_to_document(node)
                        || self.document.borrow().attribute(node, "open").is_some()
                    {
                        break;
                    }
                    self.toggle_details(node);
                }
            }
        }
        Ok(())
    }

    pub(super) fn toggle_details(&mut self, details: NodeId) {
        let handle = self.node_handle(details);
        if self.document.borrow().attribute(details, "open").is_some() {
            self.remove_element_attribute(&handle, "open");
        } else {
            self.set_element_attribute(&handle, "open", String::new());
        }
    }

    pub(super) fn deliver_toggle(&mut self, node: NodeId) -> Result<Value, ScriptError> {
        let Some(pending) = self.toggles.get_mut(&node) else {
            return Ok(Value::Undefined);
        };
        pending.1 -= 1;
        if pending.1 > 0 {
            return Ok(Value::Undefined);
        }
        let Some((was_open, _, source)) = self.toggles.remove(&node) else {
            return Ok(Value::Undefined);
        };
        let state = |open: bool| if open { "open" } else { "closed" };
        let event = self.new_event(
            "ToggleEvent",
            "toggle".to_string(),
            false,
            false,
            source.is_some(),
            true,
        );
        event.set_field("oldState", Value::String(state(was_open).into()));
        let open = self.popovers.contains(&node)
            || ((self.is_details(node) || self.is_dialog(node)) && self.dialog_open(node));
        event.set_field("newState", Value::String(state(open).into()));
        if let Some(source) = source {
            event.set_field("source", self.node_value(source));
        }
        self.dispatch(&event, events::ListenerTarget::Node(node))?;
        Ok(Value::Undefined)
    }

    // whether a button's click is free to act on another element, which in a form only the
    // button type leaves it
    fn acts_on_others(&self, node: NodeId) -> bool {
        let Some(kind) = self.button_type(node) else {
            return false;
        };
        let document = self.document.borrow();
        if document.form_owner(node).is_none() {
            return true;
        }
        match document.element(node) {
            Some(element) if element.name == "button" => element
                .attr("type")
                .is_some_and(|kind| kind.eq_ignore_ascii_case("button")),
            _ => matches!(kind.as_str(), "button" | "reset"),
        }
    }

    // the popover a button names in popovertarget
    pub(super) fn popover_target(&self, node: NodeId) -> Option<NodeId> {
        self.referenced_element(node, "popovertarget")
            .filter(|&target| self.popover_kind(target).is_some() && self.acts_on_others(node))
    }

    // the element a button names in commandfor
    pub(super) fn command_target(&self, node: NodeId) -> Option<NodeId> {
        let is_button = self
            .document
            .borrow()
            .element(node)
            .is_some_and(|element| element.name == "button");
        self.referenced_element(node, "commandfor")
            .filter(|_| is_button && self.acts_on_others(node))
    }

    // the command a button gives that element, empty when it is none a browser knows
    pub(super) fn button_command(&self, node: NodeId) -> String {
        let value = self
            .document
            .borrow()
            .attribute(node, "command")
            .unwrap_or_default()
            .to_string();
        if value.starts_with("--") {
            return value;
        }
        let known = value.to_ascii_lowercase();
        match known.as_str() {
            "show-modal" | "close" | "request-close" | "toggle-popover" | "show-popover"
            | "hide-popover" => known,
            _ => String::new(),
        }
    }

    fn invoke_command(&mut self, node: NodeId, target: NodeId) -> Result<(), ScriptError> {
        let command = self.button_command(node);
        let for_dialog = matches!(command.as_str(), "show-modal" | "close" | "request-close");
        if command.is_empty() || (for_dialog && !self.is_dialog(target)) {
            return Ok(());
        }
        let event = self.new_event(
            "CommandEvent",
            "command".to_string(),
            false,
            true,
            true,
            true,
        );
        event.set_field("command", Value::String(command.as_str().into()));
        event.set_field("source", self.node_value(node));
        self.dispatch(&event, events::ListenerTarget::Node(target))?;
        if event.canceled() || !self.stands_in_a_page(target) {
            return Ok(());
        }
        let result = self
            .document
            .borrow()
            .attribute(node, "value")
            .map(str::to_string);
        let source = Some(node);
        let showing = self.popovers.contains(&target);
        let can_show = !showing && self.popover_kind(target).is_some() && !self.is_modal(target);
        match command.as_str() {
            "show-modal" if !showing && !self.dialog_open(target) => {
                self.open_dialog(target, true, source)
            }
            "close" => self.close_dialog(target, result, source),
            "request-close" => self
                .request_close(Closable::Element(target), result, source, false)
                .map(|_| ()),
            "show-popover" | "toggle-popover" if can_show => self.show_popover(target, source),
            "hide-popover" | "toggle-popover" if showing => self.hide_popover(target, source),
            _ => Ok(()),
        }
    }

    // what a click on a button does to the element it names, a command before a popover
    pub(super) fn invoke_target(&mut self, node: NodeId) -> Result<(), ScriptError> {
        if let Some(target) = self.command_target(node) {
            return self.invoke_command(node, target);
        }
        let Some(target) = self.popover_target(node) else {
            return Ok(());
        };
        let showing = self.popovers.contains(&target);
        match self.popover_target_action(node) {
            "show" if !showing => self.show_popover(target, Some(node)),
            "hide" if showing => self.hide_popover(target, Some(node)),
            "toggle" if showing => self.hide_popover(target, Some(node)),
            "toggle" => self.show_popover(target, Some(node)),
            _ => Ok(()),
        }
    }

    // a press outside the auto popovers closes the ones above the popover it landed in, where
    // a button that opens a popover counts as inside it
    pub(crate) fn light_dismiss_popovers(&mut self, target: NodeId) -> Result<(), ScriptError> {
        let _heap = super::heap::enter(self.heap_id);
        if self.topmost_auto_popover().is_none() {
            return Ok(());
        }
        let ancestry = {
            let document = self.document.borrow();
            std::iter::once(target)
                .chain(document.ancestors(target))
                .collect::<Vec<_>>()
        };
        let holder = ancestry.iter().find_map(|&node| {
            if self.popovers.contains(&node) && self.light_dismissable(node) {
                return Some(node);
            }
            self.popover_target(node)
                .filter(|popover| self.popovers.contains(popover))
        });
        let floor = holder
            .and_then(|holder| self.popovers.iter().position(|&open| open == holder))
            .map_or(0, |index| index + 1);
        let closing = self.popovers[floor..]
            .iter()
            .copied()
            .find(|&open| self.light_dismissable(open) && self.share_document(open, target));
        if let Some(lowest) = closing {
            self.hide_popover(lowest, None)?;
            self.drain_microtasks()?;
        }
        Ok(())
    }

    // a press in an iframe is outside nothing in the page around it
    fn share_document(&self, a: NodeId, b: NodeId) -> bool {
        let document = self.document.borrow();
        document.shadow_including_root(a) == document.shadow_including_root(b)
    }

    // a press and a release outside the newest dialog ask one with closedby=any to close
    pub(crate) fn light_dismiss_dialog(
        &mut self,
        target: NodeId,
        released: bool,
    ) -> Result<(), ScriptError> {
        let _heap = super::heap::enter(self.heap_id);
        // the backdrop of a modal dialog is hit as the dialog, but is outside it
        let on_backdrop = self.is_modal(target)
            && self.bounding_box(target).is_some_and(|rect| {
                let (x, y) = (self.pointer.x, self.pointer.y);
                x < rect.x || y < rect.y || x >= rect.x + rect.width || y >= rect.y + rect.height
            });
        let holder = {
            let document = self.document.borrow();
            std::iter::once(target)
                .chain(document.ancestors(target))
                .find(|&node| self.is_dialog(node) && self.dialog_open(node))
                .filter(|_| !on_backdrop)
        };
        if !released {
            self.pressed_dialog = holder;
            return Ok(());
        }
        if self.pressed_dialog.take() != holder {
            return Ok(());
        }
        if let Some(dialog) = self.topmost_dialog()
            && holder != Some(dialog)
            && self.share_document(dialog, target)
            && self.closed_by(dialog) == "any"
        {
            self.request_close(Closable::Element(dialog), None, None, false)?;
            self.drain_microtasks()?;
        }
        Ok(())
    }

    pub(super) fn dialog_open(&self, node: NodeId) -> bool {
        self.document.borrow().attribute(node, "open").is_some()
    }

    fn show_dialog(&mut self, node: NodeId, modal: bool) -> Result<Value, ScriptError> {
        let is_modal = self.is_modal(node);
        if self.dialog_open(node) {
            if is_modal == modal {
                return Ok(Value::Undefined);
            }
            let message = match modal {
                true => {
                    "The element already has an 'open' attribute, and therefore cannot be opened modally."
                }
                false => {
                    "The dialog is already open as a modal dialog, and therefore cannot be opened as a non-modal dialog."
                }
            };
            return Err(self.throw_value(dom_exception("InvalidStateError", message)));
        }
        if modal && !self.stands_in_a_page(node) {
            return Err(self.throw_value(dom_exception(
                "InvalidStateError",
                "The element is not in a Document.",
            )));
        }
        self.open_dialog(node, modal, None)?;
        Ok(Value::Undefined)
    }

    fn open_dialog(
        &mut self,
        node: NodeId,
        modal: bool,
        source: Option<NodeId>,
    ) -> Result<(), ScriptError> {
        if !self.before_toggle(node, true, source)? {
            return Ok(());
        }
        // a listener may have opened it, removed it or shown it as a popover
        if self.dialog_open(node)
            || self.popovers.contains(&node)
            || (modal && !self.stands_in_a_page(node))
        {
            return Ok(());
        }
        self.queue_toggle(node, false, source);
        let handle = self.node_handle(node);
        self.set_element_attribute(&handle, "open", String::new());
        if modal {
            self.top_layer.retain(|&entry| entry != node);
            self.top_layer.push(node);
        }
        self.watch_for_close(Closable::Element(node));
        self.dialogs.entry(node).or_default().previous_focus = self.focused_element;
        self.focus_dialog(node)
    }

    // the dialog's autofocus descendant, else its first focusable one, else the dialog itself
    fn focus_dialog(&mut self, dialog: NodeId) -> Result<(), ScriptError> {
        let descendants = {
            let document = self.document.borrow();
            match document.attribute(dialog, "autofocus") {
                Some(_) => Vec::new(),
                None => {
                    let mut shown = Vec::new();
                    let mut pending = document.flat_children(dialog).to_vec();
                    pending.reverse();
                    while let Some(node) = pending.pop() {
                        pending.extend(document.flat_children(node).iter().rev());
                        if self.is_focusable(node) {
                            shown.push(node);
                        }
                    }
                    shown.sort_by_key(|&node| document.attribute(node, "autofocus").is_none());
                    shown
                }
            }
        };
        let target = descendants
            .into_iter()
            .find(|&node| self.is_shown(node))
            .unwrap_or(dialog);
        self.move_focus(target)?;
        Ok(())
    }

    pub(super) fn close_dialog(
        &mut self,
        node: NodeId,
        result: Option<String>,
        source: Option<NodeId>,
    ) -> Result<(), ScriptError> {
        if !self.dialog_open(node) {
            return Ok(());
        }
        self.before_toggle(node, false, source)?;
        if !self.dialog_open(node) {
            return Ok(());
        }
        self.queue_toggle(node, true, source);
        self.closers.remove(Closable::Element(node));
        let handle = self.node_handle(node);
        self.remove_element_attribute(&handle, "open");
        let was_modal = self.top_layer.contains(&node);
        self.top_layer.retain(|&entry| entry != node);
        let dialog = self.dialogs.entry(node).or_default();
        if let Some(result) = result {
            dialog.return_value = result;
        }
        let previous = dialog.previous_focus.take();
        let focus_inside = self
            .focused_element
            .is_some_and(|focused| self.document.borrow().is_inclusive_ancestor(node, focused));
        if was_modal || focus_inside {
            let restored = match previous {
                Some(previous) if self.stands_in_a_page(previous) => self.focus_node(previous)?,
                _ => false,
            };
            // a closed dialog isn't rendered, so focus inside it falls back to the body
            if !restored && focus_inside {
                self.blur_focused()?;
            }
        }
        self.schedule_native_task(Native::DialogClose(node));
        Ok(())
    }

    pub(super) fn deliver_dialog_close(&mut self, node: NodeId) -> Result<Value, ScriptError> {
        let event = self.new_event("Event", "close".to_string(), false, false, false, true);
        self.dispatch(&event, events::ListenerTarget::Node(node))?;
        Ok(Value::Undefined)
    }
}
