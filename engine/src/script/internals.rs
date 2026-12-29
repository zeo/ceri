// ElementInternals and CustomStateSet: what attachInternals gives a custom element, the custom
// states :state() matches, and the value, validity and labels of a form-associated one

use super::object::{JsObject, ObjectClass, ObjectHandle, ObjectWeak, Property, Slot, new_object};
use super::realm::{Builder, Native};
use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum InternalsMember {
    Get(&'static str),
    Set(&'static str),
    Call(&'static str),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum StatesMember {
    Size,
    Add,
    Delete,
    Has,
    Clear,
    ForEach,
    Values,
    Entries,
}

// what a form takes from a form-associated custom element when it is submitted
#[derive(Clone)]
pub(super) enum FormValue {
    Text(String),
    File(FileHandle),
    Entries(Vec<(String, FormDataEntry)>),
}

#[derive(Default)]
pub(super) struct Internals {
    pub(super) states: Vec<String>,
    states_object: Option<ObjectWeak>,
    pub(super) value: Option<FormValue>,
    pub(super) flags: ConstraintFlags,
    pub(super) message: String,
    aria: HashMap<&'static str, String>,
}

// members that only a form-associated custom element answers
const FORM_MEMBERS: &[&str] = &[
    "form",
    "willValidate",
    "validity",
    "validationMessage",
    "labels",
    "setFormValue",
    "setValidity",
    "checkValidity",
    "reportValidity",
];

const VALIDITY_FLAGS: &[&str] = &[
    "valueMissing",
    "typeMismatch",
    "patternMismatch",
    "tooLong",
    "tooShort",
    "rangeUnderflow",
    "rangeOverflow",
    "stepMismatch",
    "badInput",
    "customError",
];

pub(super) fn define_members(build: &Builder, internals: &ObjectHandle, states: &ObjectHandle) {
    let accessor = |prototype: &ObjectHandle, name: &'static str, writable: bool| {
        let get = build.function(
            Native::Internals(InternalsMember::Get(name)),
            &format!("get {name}"),
            0,
        );
        let set = writable.then(|| {
            Value::Object(build.function(
                Native::Internals(InternalsMember::Set(name)),
                &format!("set {name}"),
                1,
            ))
        });
        prototype.borrow_mut().define(
            name.to_string(),
            Property {
                slot: Slot::accessor(Some(Value::Object(get)), set),
                enumerable: true,
                writable: false,
                configurable: true,
            },
        );
    };
    for name in [
        "shadowRoot",
        "states",
        "form",
        "willValidate",
        "validity",
        "validationMessage",
        "labels",
    ] {
        accessor(internals, name, false);
    }
    for name in super::interfaces::aria_properties() {
        accessor(internals, name, true);
    }
    for (name, length) in [
        ("setFormValue", 1),
        ("setValidity", 0),
        ("checkValidity", 0),
        ("reportValidity", 0),
    ] {
        let function = build.function(Native::Internals(InternalsMember::Call(name)), name, length);
        internals.borrow_mut().define(
            name.to_string(),
            Property {
                enumerable: true,
                ..Property::data(Value::Object(function))
            },
        );
    }
    let size = build.function(Native::States(StatesMember::Size), "get size", 0);
    states.borrow_mut().define(
        "size".to_string(),
        Property {
            slot: Slot::accessor(Some(Value::Object(size)), None),
            enumerable: true,
            writable: false,
            configurable: true,
        },
    );
    for (name, member, length) in [
        ("add", StatesMember::Add, 1),
        ("delete", StatesMember::Delete, 1),
        ("has", StatesMember::Has, 1),
        ("clear", StatesMember::Clear, 0),
        ("forEach", StatesMember::ForEach, 1),
        ("entries", StatesMember::Entries, 0),
    ] {
        let function = build.function(Native::States(member), name, length);
        states.borrow_mut().define(
            name.to_string(),
            Property {
                enumerable: true,
                ..Property::data(Value::Object(function))
            },
        );
    }
    // a set's keys are its values, and iterating it gives them
    let values = Value::Object(build.function(Native::States(StatesMember::Values), "values", 0));
    for name in ["values", "keys"] {
        states.borrow_mut().define(
            name.to_string(),
            Property {
                enumerable: true,
                ..Property::data(values.clone())
            },
        );
    }
    states
        .borrow_mut()
        .define(symbol_key!(iterator).to_string(), Property::hidden(values));
}

fn target(this: &Value, states: bool) -> Option<ElementHandle> {
    let Value::Object(object) = this else {
        return None;
    };
    match (&object.borrow().class, states) {
        (ObjectClass::Internals(handle), false) | (ObjectClass::CustomStates(handle), true) => {
            handle.upgrade()
        }
        _ => None,
    }
}

impl ScriptRuntime {
    pub(super) fn attach_internals(
        &mut self,
        handle: &ElementHandle,
    ) -> Result<Value, ScriptError> {
        let failure = |runtime: &mut Self, reason: &str| {
            Err(runtime.throw_value(dom_exception(
                "NotSupportedError",
                &format!("Failed to execute 'attachInternals' on 'HTMLElement': {reason}"),
            )))
        };
        let node = handle.id;
        let Some(definition) = self.custom_definition_of(node) else {
            return failure(
                self,
                "Unable to attach ElementInternals to non-custom elements.",
            );
        };
        if self.internals_disabled(definition) {
            return failure(
                self,
                "ElementInternals is disabled by disabledFeature static field.",
            );
        }
        if self.internals.contains_key(&node) {
            return failure(
                self,
                "ElementInternals for the specified element was already attached.",
            );
        }
        self.internals.insert(node, Internals::default());
        Ok(Value::Object(new_object(JsObject::with_prototype(
            Some(self.intrinsics.hosts["ElementInternals"].clone()),
            ObjectClass::Internals(Rc::downgrade(handle)),
        ))))
    }

    // the form a form-associated custom element, fieldset, object or output belongs to: the
    // one its form attribute names, or else the nearest form around it
    pub(super) fn listed_form_owner(&self, node: NodeId) -> Option<NodeId> {
        if self.upgrading(node) {
            return None;
        }
        let document = self.document.borrow();
        let element = document.element(node)?;
        if let Some(id) = element.attr("form") {
            if !document.is_connected(node) {
                return None;
            }
            let form = document.find_element_by_id(id)?;
            return document
                .element(form)
                .is_some_and(|element| element.name == "form")
                .then_some(form);
        }
        document.form_ancestor(node)
    }

    pub(super) fn custom_form_owner(&self, node: NodeId) -> Option<NodeId> {
        self.is_form_associated(node)
            .then(|| self.listed_form_owner(node))
            .flatten()
    }

    // a form's submittable controls with the form-associated custom elements it owns, in tree
    // order; `listed` adds its fieldsets, objects and outputs, as form.elements lists them,
    // and leaves out its image buttons
    pub(super) fn form_listed(&self, form: NodeId, listed: bool) -> Option<Vec<NodeId>> {
        let controls = self.document.borrow().form_controls(form)?;
        if !listed && !self.has_form_associated() {
            return Some(controls);
        }
        let document = self.document.borrow();
        let image_button = |node: NodeId| {
            document.element(node).is_some_and(|element| {
                element.name == "input"
                    && element
                        .attr("type")
                        .is_some_and(|kind| kind.eq_ignore_ascii_case("image"))
            })
        };
        let controls = controls
            .into_iter()
            .filter(|&node| !listed || !image_button(node))
            .collect::<HashSet<_>>();
        let extra = |node: NodeId| {
            (self.is_form_associated(node)
                || listed
                    && document.element(node).is_some_and(|element| {
                        matches!(element.name.as_str(), "fieldset" | "object" | "output")
                    }))
                && self.listed_form_owner(node) == Some(form)
        };
        Some(
            document
                .descendants(document.tree_root(form))
                .filter(|&node| controls.contains(&node) || extra(node))
                .collect(),
        )
    }

    // form-associated custom elements, those in the document first
    fn form_associated_elements(&self) -> Vec<NodeId> {
        let document = self.document.borrow();
        let mut nodes = self
            .custom_states
            .keys()
            .copied()
            .filter(|&node| self.is_form_associated(node) && !self.upgrading(node))
            .collect::<Vec<_>>();
        nodes.sort_by_key(|&node| (!document.is_connected(node), node));
        nodes
    }

    // the form owner or disabled state of a form-associated custom element that moved since
    // it was last told, to its formAssociatedCallback and formDisabledCallback
    pub(super) fn report_form_associated(&mut self) -> Result<(), ScriptError> {
        if !self.has_form_associated() {
            return Ok(());
        }
        for node in self.form_associated_elements() {
            let before = self.form_reported.get(&node).copied().unwrap_or_default();
            let now = self.record_form_state(node);
            self.notify_form_changes(node, before, now)?;
        }
        Ok(())
    }

    pub(super) fn record_form_state(&mut self, node: NodeId) -> (Option<NodeId>, bool) {
        let state = (self.listed_form_owner(node), self.is_disabled(node));
        self.form_reported.insert(node, state);
        state
    }

    pub(super) fn notify_form_changes(
        &mut self,
        node: NodeId,
        before: (Option<NodeId>, bool),
        now: (Option<NodeId>, bool),
    ) -> Result<(), ScriptError> {
        if now.0 != before.0 {
            let form = now.0.map_or(Value::Null, |form| self.node_value(form));
            self.form_callback(node, 0, vec![form])?;
        }
        if now.1 != before.1 {
            self.form_callback(node, 1, vec![Value::Bool(now.1)])?;
        }
        Ok(())
    }

    // a removal takes the form owner from every form-associated custom element it carried away
    // from its form, even one put back elsewhere before its reactions run
    pub(super) fn report_form_removal(&mut self, removed: NodeId) -> Result<(), ScriptError> {
        if !self.has_form_associated() {
            return Ok(());
        }
        let lost = {
            let document = self.document.borrow();
            self.custom_subtree(removed)
                .into_iter()
                .filter(|&node| {
                    self.form_reported
                        .get(&node)
                        .and_then(|reported| reported.0)
                        .is_some_and(|form| {
                            form != removed
                                && !document.ancestors(form).any(|above| above == removed)
                                && document.attribute(node, "form").is_none()
                        })
                })
                .collect::<Vec<_>>()
        };
        for node in lost {
            if let Some(reported) = self.form_reported.get_mut(&node) {
                reported.0 = None;
            }
            self.form_callback(node, 0, vec![Value::Null])?;
        }
        Ok(())
    }

    // what :disabled, :valid and :invalid read of form-associated custom elements
    pub(super) fn add_form_associated_state(&self, state: &mut crate::css::StyleState) {
        let mut validity = BTreeMap::new();
        for node in self.form_associated_elements() {
            if self.is_disabled(node) {
                if !state.disabled.contains(&node) {
                    state.disabled.make_mut().insert(node);
                }
            } else if self.is_validation_candidate(node) {
                validity.insert(node, self.constraint_flags(node).valid());
            }
        }
        if !validity.is_empty() {
            state.custom_validity = crate::css::Shared::new(validity);
        }
    }

    // the custom states of every element that has any, for :state()
    pub(super) fn custom_state_map(&self) -> BTreeMap<NodeId, Vec<String>> {
        self.internals
            .iter()
            .filter(|(_, internals)| !internals.states.is_empty())
            .map(|(&node, internals)| (node, internals.states.clone()))
            .collect()
    }

    pub(super) fn call_internals(
        &mut self,
        member: InternalsMember,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let Some(handle) = target(this, false) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let node = handle.id;
        let (InternalsMember::Get(name) | InternalsMember::Set(name) | InternalsMember::Call(name)) =
            member;
        if FORM_MEMBERS.contains(&name) && !self.is_form_associated(node) {
            let action = match member {
                InternalsMember::Get(_) => format!("read the '{name}' property from"),
                _ => format!("execute '{name}' on"),
            };
            return Err(self.throw_value(dom_exception(
                "NotSupportedError",
                &format!(
                    "Failed to {action} 'ElementInternals': The target element is not a form-associated custom element."
                ),
            )));
        }
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match member {
            InternalsMember::Get("shadowRoot") => {
                let root = self.document.borrow().shadow_root(node);
                Ok(root.map_or(Value::Null, |root| self.node_value(root)))
            }
            InternalsMember::Get("states") => {
                let known = self.internals.get(&node).and_then(|internals| {
                    internals
                        .states_object
                        .as_ref()
                        .and_then(ObjectWeak::upgrade)
                });
                if let Some(object) = known {
                    return Ok(Value::Object(object));
                }
                let object = new_object(JsObject::with_prototype(
                    Some(self.intrinsics.hosts["CustomStateSet"].clone()),
                    ObjectClass::CustomStates(Rc::downgrade(&handle)),
                ));
                if let Some(internals) = self.internals.get_mut(&node) {
                    internals.states_object = Some(object.downgrade());
                }
                Ok(Value::Object(object))
            }
            InternalsMember::Get("form") => {
                let form = self.custom_form_owner(node);
                Ok(form.map_or(Value::Null, |form| self.node_value(form)))
            }
            InternalsMember::Get("willValidate") => {
                Ok(Value::Bool(self.is_validation_candidate(node)))
            }
            InternalsMember::Get("validity") => Ok(Value::Validity(handle)),
            InternalsMember::Get("validationMessage") => {
                Ok(Value::String(self.validation_message(node).into()))
            }
            InternalsMember::Get("labels") => Ok(self.node_list(self.labels_of(node))),
            InternalsMember::Get(name) => Ok(self
                .internals
                .get(&node)
                .and_then(|internals| internals.aria.get(name))
                .map_or(Value::Null, |value| Value::String(value.as_str().into()))),
            InternalsMember::Set(name) => {
                let value = match first.resolve() {
                    Value::Null | Value::Undefined => None,
                    value => Some(self.coerce_string(value)?),
                };
                if let Some(internals) = self.internals.get_mut(&node) {
                    match value {
                        Some(value) => {
                            internals.aria.insert(name, value);
                        }
                        None => {
                            internals.aria.remove(name);
                        }
                    }
                }
                Ok(Value::Undefined)
            }
            InternalsMember::Call("setFormValue") => {
                if arguments.is_empty() {
                    return Err(self.type_error(
                        "Failed to execute 'setFormValue' on 'ElementInternals': 1 argument required, but only 0 present.",
                    ));
                }
                let value = match first.resolve() {
                    Value::Null => None,
                    Value::FormData(data) => Some(FormValue::Entries(data.borrow().pairs.clone())),
                    Value::File(file) => Some(FormValue::File(file)),
                    value => Some(FormValue::Text(self.coerce_string(value)?)),
                };
                if let Some(internals) = self.internals.get_mut(&node) {
                    internals.value = value;
                }
                Ok(Value::Undefined)
            }
            InternalsMember::Call("setValidity") => {
                let mut flags = ConstraintFlags::default();
                if !matches!(first.resolve(), Value::Null | Value::Undefined) {
                    for &flag in VALIDITY_FLAGS {
                        let set = self.get_property(&first, flag)?.truthy();
                        let slot = match flag {
                            "valueMissing" => &mut flags.value_missing,
                            "typeMismatch" => &mut flags.type_mismatch,
                            "patternMismatch" => &mut flags.pattern_mismatch,
                            "tooLong" => &mut flags.too_long,
                            "tooShort" => &mut flags.too_short,
                            "rangeUnderflow" => &mut flags.range_underflow,
                            "rangeOverflow" => &mut flags.range_overflow,
                            "stepMismatch" => &mut flags.step_mismatch,
                            "badInput" => &mut flags.bad_input,
                            _ => &mut flags.custom_error,
                        };
                        *slot = set;
                    }
                }
                let message = match arguments.get(1).map(Value::resolve) {
                    None | Some(Value::Undefined) => String::new(),
                    Some(value) => self.coerce_string(value)?,
                };
                if !flags.valid() && message.is_empty() {
                    return Err(self.type_error(
                        "Failed to execute 'setValidity' on 'ElementInternals': The second argument should not be empty if one or more flags in the first argument are true.",
                    ));
                }
                if let Some(internals) = self.internals.get_mut(&node) {
                    internals.message = if flags.valid() {
                        String::new()
                    } else {
                        message
                    };
                    internals.flags = flags;
                }
                Ok(Value::Undefined)
            }
            InternalsMember::Call(_) => Ok(Value::Bool(self.check_validity(node)?)),
        }
    }

    pub(super) fn call_states(
        &mut self,
        member: StatesMember,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let Some(handle) = target(this, true) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let node = handle.id;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let name = match member {
            StatesMember::Add | StatesMember::Delete | StatesMember::Has => {
                Some(self.coerce_string(first.clone())?)
            }
            _ => None,
        };
        let states = self
            .internals
            .get(&node)
            .map(|internals| internals.states.clone())
            .unwrap_or_default();
        let edit = |runtime: &mut Self, change: &dyn Fn(&mut Vec<String>)| {
            if let Some(internals) = runtime.internals.get_mut(&node) {
                change(&mut internals.states);
            }
        };
        match member {
            StatesMember::Size => Ok(Value::Number(states.len() as f64)),
            StatesMember::Has => Ok(Value::Bool(states.contains(&name.unwrap_or_default()))),
            StatesMember::Add => {
                let name = name.unwrap_or_default();
                edit(self, &|states| {
                    if !states.contains(&name) {
                        states.push(name.clone());
                    }
                });
                Ok(this.clone())
            }
            StatesMember::Delete => {
                let name = name.unwrap_or_default();
                let present = states.contains(&name);
                edit(self, &|states| states.retain(|state| *state != name));
                Ok(Value::Bool(present))
            }
            StatesMember::Clear => {
                edit(self, &Vec::clear);
                Ok(Value::Undefined)
            }
            StatesMember::ForEach => {
                if !super::operations::is_callable(&first) {
                    return Err(self.type_error(
                        "Failed to execute 'forEach' on 'CustomStateSet': The callback provided as parameter 1 is not a function.",
                    ));
                }
                let this_argument = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                for state in states {
                    let value = Value::String(state.into());
                    self.call_function(
                        first.clone(),
                        this_argument.clone(),
                        vec![value.clone(), value, this.clone()],
                    )?;
                }
                Ok(Value::Undefined)
            }
            StatesMember::Values => Ok(iterator_value(
                states
                    .into_iter()
                    .map(|state| Value::String(state.into()))
                    .collect(),
            )),
            StatesMember::Entries => Ok(iterator_value(
                states
                    .into_iter()
                    .map(|state| {
                        let value = Value::String(state.into());
                        Self::new_array(vec![value.clone(), value])
                    })
                    .collect(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::geometry::LayoutInputs;
    use super::*;
    use crate::css::Stylesheet;

    fn run(markup: &str, script: &str) -> String {
        let document = Rc::new(RefCell::new(Document::parse(markup).unwrap()));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(Stylesheet::parse("").unwrap()),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        runtime
            .evaluate_script(script)
            .expect("script should succeed")
    }

    #[test]
    fn custom_states_restyle_the_host_and_answer_selectors() {
        let read = run(
            r#"<x-t id="t"></x-t>"#,
            r#"class T extends HTMLElement {
                constructor() {
                    super();
                    this.inner = this.attachInternals();
                    this.attachShadow({ mode: "closed" }).innerHTML =
                        "<style>:host { display: block; height: 4px } :host(:state(on)) { height: 30px }</style>";
                }
            }
            customElements.define("x-t", T);
            const t = document.getElementById("t");
            const states = t.inner.states;
            const seen = [t.offsetHeight];
            states.add("on");
            seen.push(t.offsetHeight, t.matches(":state(on)"), states.has("on"), states.size);
            states.delete("on");
            seen.push(t.offsetHeight, t.matches(":state(on)"), t.inner.shadowRoot !== null);
            seen.push(Object.prototype.toString.call(t.inner), Object.prototype.toString.call(states));
            let again;
            try { t.attachInternals(); } catch (error) { again = error.name; }
            let plain;
            try { document.createElement("div").attachInternals(); } catch (error) { plain = error.name; }
            seen.push(again, plain);
            seen.join(" ")"#,
        );
        assert_eq!(
            read,
            "4 30 true true 1 4 false true [object ElementInternals] [object CustomStateSet] NotSupportedError NotSupportedError"
        );
    }

    #[test]
    fn form_associated_elements_submit_validate_and_list_with_their_form() {
        let read = run(
            r#"<form id="f"><x-f id="a" name="a"></x-f><fieldset id="fs"><x-f id="b" name="b"></x-f></fieldset><input name="n" value="v"></form>"#,
            r#"class F extends HTMLElement {
                static formAssociated = true;
                constructor() { super(); this.inner = this.attachInternals(); }
            }
            class P extends HTMLElement {
                constructor() { super(); this.inner = this.attachInternals(); }
            }
            customElements.define("x-f", F);
            customElements.define("x-p", P);
            const form = document.getElementById("f");
            const a = document.getElementById("a"), b = document.getElementById("b");
            const entries = () => [...new FormData(form)].join("|");
            a.inner.setFormValue("one");
            b.inner.setFormValue("two");
            const seen = [entries(), form.elements.length, a.inner.form === form];
            document.getElementById("fs").disabled = true;
            seen.push(entries(), b.inner.willValidate);
            document.getElementById("fs").disabled = false;
            const data = new FormData();
            data.append("k", "v");
            a.inner.setFormValue(data);
            seen.push(entries());
            let invalid = 0;
            a.addEventListener("invalid", () => invalid++);
            a.inner.setValidity({ customError: true }, "bad");
            seen.push(a.inner.validity.valid, a.inner.validationMessage, a.inner.checkValidity(), form.checkValidity(), invalid);
            let empty;
            try { a.inner.setValidity({ valueMissing: true }); } catch (error) { empty = error.name; }
            a.inner.setValidity({});
            seen.push(empty, a.inner.validity.valid);
            let plain;
            try { new P().inner.form; } catch (error) { plain = error.name; }
            seen.push(plain);
            seen.join(" ")"#,
        );
        assert_eq!(
            read,
            "a,one|b,two|n,v 4 true a,one|n,v false k,v|b,two|n,v false bad false false 2 TypeError true NotSupportedError"
        );
    }
}

#[cfg(test)]
mod callback_tests {
    use super::*;

    #[test]
    fn upgrading_a_form_control_waits_for_the_constructor_before_association() {
        let document = Document::parse(
            r#"<form id="f"><fieldset disabled><x-price value="42"></x-price></fieldset></form>"#,
        )
        .unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        let read = runtime
            .evaluate_script(
                r#"const log = [];
                const other = document.createElement("form");
                other.id = "g";
                other.innerHTML = "<x-price value='1'></x-price>";
                customElements.define("x-price", class extends HTMLElement {
                    static formAssociated = true;
                    static observedAttributes = ["value"];
                    constructor() {
                        super();
                        this.inner = this.attachInternals();
                        const input = document.createElement("input");
                        input.required = true;
                        log.push(this.inner.form === null);
                        this.ready = true;
                    }
                    attributeChangedCallback(name, old, value) {
                        this.title = value;
                        log.push("value " + value);
                    }
                    connectedCallback() {
                        this.title = this.inner.form.id;
                        log.push("connected " + this.title);
                    }
                    formAssociatedCallback(form) { log.push("form " + form.id + " " + this.ready); }
                    formDisabledCallback(disabled) { log.push("disabled " + disabled); }
                });
                customElements.upgrade(other);
                log.join("|")"#,
            )
            .expect("script should succeed");
        assert_eq!(
            read,
            "true|value 42|connected f|form f true|disabled true|true|value 1|form g true"
        );
    }

    #[test]
    fn form_associated_elements_hear_of_their_form_disabling_and_reset() {
        let document = Document::parse(
            r#"<form id="f"><fieldset id="fs"><x-c id="a"></x-c></fieldset></form><form id="g"></form>"#,
        )
        .unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        let read = runtime
            .evaluate_script(
                r#"const log = [];
                customElements.define("x-c", class extends HTMLElement {
                    static formAssociated = true;
                    constructor() { super(); this.inner = this.attachInternals(); }
                    formAssociatedCallback(form) { log.push("form " + (form && form.id)); }
                    formDisabledCallback(disabled) { log.push("disabled " + disabled); }
                    formResetCallback() { log.push("reset"); }
                });
                const a = document.getElementById("a");
                const seen = [log.splice(0).join()];
                document.getElementById("fs").disabled = true;
                seen.push(log.splice(0).join(), a.matches(":disabled"));
                document.getElementById("fs").disabled = false;
                a.inner.setValidity({ customError: true }, "no");
                seen.push(log.splice(0).join(), a.matches(":invalid"), document.getElementById("f").matches(":invalid"));
                a.inner.setValidity({});
                seen.push(a.matches(":valid"));
                document.getElementById("f").reset();
                seen.push(log.splice(0).join());
                document.getElementById("g").append(a);
                seen.push(log.splice(0).join());
                a.remove();
                seen.push(log.splice(0).join());
                seen.join(" | ")"#,
            )
            .expect("script should succeed");
        assert_eq!(
            read,
            "form f | disabled true | true | disabled false | true | true | true | reset | form null,form g | form null"
        );
    }
}

#[cfg(test)]
mod lifetime_tests {
    use super::*;

    #[test]
    fn internals_free_with_their_detached_element_and_keep_it_while_held() {
        let document = Document::parse("<html><body></body></html>").unwrap();
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                customElements.define("x-k", class extends HTMLElement {
                    constructor() { super(); this.inner = this.attachInternals(); this.inner.states.add("a"); }
                });
                for (let i = 0; i < 3; i++) document.createElement("x-k");
                globalThis.kept = document.createElement("x-k");
                globalThis.orphaned = document.createElement("x-k").inner.states;
                "#,
            )
            .unwrap();
        for _ in 0..2 {
            runtime.collect_garbage();
            runtime.collect_detached_nodes();
        }
        assert_eq!(runtime.internals.len(), 1);
        runtime
            .execute(
                r#"
                let gone;
                try { orphaned.add("b"); } catch (error) { gone = error.name; }
                kept.inner.states.add("b");
                document.body.title = [gone, [...kept.inner.states].join()].join(" ");
                "#,
            )
            .unwrap();
        let body = document.borrow().body().unwrap();
        assert_eq!(
            document.borrow().attribute(body, "title").unwrap(),
            "TypeError a,b"
        );
    }
}
