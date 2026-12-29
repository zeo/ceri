// custom elements: the registry, construction through HTMLElement, upgrades, and the
// connected, disconnected and attribute-changed reactions run after each DOM call

use super::operations::{is_callable, is_primitive};
use super::*;
use crate::dom::Mutation;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegistryMethod {
    Define,
    Get,
    GetName,
    WhenDefined,
    Upgrade,
}

struct Upgrade {
    node: NodeId,
    constructed: bool,
}

pub(super) struct Definition {
    // the document whose registry has it, and an empty name once that is gone
    root: NodeId,
    name: String,
    constructor: Value,
    observed: Vec<String>,
    connected: Value,
    disconnected: Value,
    attribute_changed: Value,
    construction_stack: Vec<Upgrade>,
    form_associated: bool,
    // formAssociatedCallback, formDisabledCallback and formResetCallback
    form_callbacks: [Value; 3],
    // disabledFeatures names internals, so attachInternals refuses
    internals_disabled: bool,
}

impl Definition {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        tracer.trace_value(&self.constructor);
        tracer.trace_value(&self.connected);
        tracer.trace_value(&self.disconnected);
        tracer.trace_value(&self.attribute_changed);
        for callback in &self.form_callbacks {
            tracer.trace_value(callback);
        }
    }
}

// names the HTML standard reserves even though they contain a hyphen
const RESERVED: &[&str] = &[
    "annotation-xml",
    "color-profile",
    "font-face",
    "font-face-src",
    "font-face-uri",
    "font-face-format",
    "font-face-name",
    "missing-glyph",
];

pub(crate) fn valid_custom_element_name(name: &str) -> bool {
    name.starts_with(|first: char| first.is_ascii_lowercase())
        && name.contains('-')
        && !name.chars().any(|character| character.is_ascii_uppercase())
        && !RESERVED.contains(&name)
}

impl ScriptRuntime {
    // the definition of a custom element that is being constructed or has been
    pub(super) fn custom_definition_of(&self, node: NodeId) -> Option<usize> {
        self.custom_states.get(&node).copied()
    }

    pub(super) fn internals_disabled(&self, definition: usize) -> bool {
        self.custom_definitions[definition].internals_disabled
    }

    #[inline]
    pub(super) fn has_custom_elements(&self) -> bool {
        self.custom_registered != 0
    }

    // forgets what a frame's document that is gone defined, whose code would keep its realm
    // alive. its elements stay what they are
    pub(super) fn forget_definitions(&mut self, root: NodeId) {
        self.when_defined.retain(|(of, _), _| *of != root);
        for definition in &mut self.custom_definitions {
            if definition.root == root && !definition.name.is_empty() {
                *definition = Definition {
                    root,
                    name: String::new(),
                    constructor: Value::Undefined,
                    observed: Vec::new(),
                    connected: Value::Undefined,
                    disconnected: Value::Undefined,
                    attribute_changed: Value::Undefined,
                    construction_stack: std::mem::take(&mut definition.construction_stack),
                    form_associated: definition.form_associated,
                    form_callbacks: [Value::Undefined, Value::Undefined, Value::Undefined],
                    internals_disabled: definition.internals_disabled,
                };
                self.custom_registered -= 1;
            }
        }
        if self.custom_registered == 0 {
            self.document.borrow_mut().record_element_changes(false);
        }
    }

    // the document whose registry names a node's element: the one it is in, or while it is in
    // none the one whose code runs
    fn registry_root(&self, node: NodeId) -> NodeId {
        let root = self.document.borrow().shadow_including_root(node);
        if self.is_document_root(root) {
            root
        } else {
            self.active_root()
        }
    }

    pub(super) fn active_root(&self) -> NodeId {
        self.frame_of_realm(self.active_realm)
            .and_then(|(owner, _)| self.frame_root(owner))
            .unwrap_or_else(|| self.document.borrow().root())
    }

    pub(super) fn is_document_root(&self, node: NodeId) -> bool {
        node == self.document.borrow().root() || self.frame_owner(node).is_some()
    }

    // the elements of a subtree and of the shadow trees in it, each host before what it holds
    fn elements_within(&self, node: NodeId) -> Vec<NodeId> {
        let document = self.document.borrow();
        let mut elements = Vec::new();
        let mut pending = vec![node];
        while let Some(node) = pending.pop() {
            if !document.contains(node) {
                continue;
            }
            if document.element(node).is_some() {
                elements.push(node);
            }
            pending.extend(document.children(node).iter().rev());
            pending.extend(document.shadow_root(node));
        }
        elements
    }

    pub(super) fn transfer_definitions(&mut self, old: NodeId, new: NodeId) {
        for definition in &mut self.custom_definitions {
            if definition.root == old {
                definition.root = new;
            }
        }
        let waiting: Vec<_> = self
            .when_defined
            .extract_if(|(root, _), _| *root == old)
            .map(|((_, name), promise)| ((new, name), promise))
            .collect();
        self.when_defined.extend(waiting);
    }

    pub(super) fn has_form_associated(&self) -> bool {
        self.custom_definitions
            .iter()
            .any(|definition| definition.form_associated)
    }

    // calls formAssociatedCallback (0), formDisabledCallback (1) or formResetCallback (2)
    pub(super) fn form_callback(
        &mut self,
        node: NodeId,
        which: usize,
        arguments: Vec<Value>,
    ) -> Result<(), ScriptError> {
        self.lifecycle(
            node,
            |definition| definition.form_callbacks[which].clone(),
            arguments,
        )
    }

    pub(super) fn upgrading(&self, node: NodeId) -> bool {
        self.custom_definition_of(node).is_some_and(|index| {
            self.custom_definitions[index]
                .construction_stack
                .iter()
                .any(|upgrade| upgrade.node == node)
        })
    }

    pub(super) fn is_form_associated(&self, node: NodeId) -> bool {
        self.custom_definition_of(node)
            .is_some_and(|definition| self.custom_definitions[definition].form_associated)
    }

    // the document whose registry an object is
    fn registry_of(&self, object: &Value) -> Option<NodeId> {
        if values_equal(object, &self.custom_registry) {
            return Some(self.document.borrow().root());
        }
        let (_, frame) = (self.frame_windows.iter())
            .find(|(_, frame)| values_equal(object, &frame.custom_registry))?;
        Some(frame.document.as_ref()?.id)
    }

    fn definition_index(&self, root: NodeId, name: &str) -> Option<usize> {
        if name.is_empty() {
            return None;
        }
        self.custom_definitions
            .iter()
            .position(|definition| definition.root == root && definition.name == name)
    }

    fn definition_for_constructor(&self, constructor: &Value) -> Option<usize> {
        self.custom_definitions
            .iter()
            .position(|definition| values_equal(&definition.constructor, constructor))
    }

    pub(super) fn call_registry(
        &mut self,
        method: RegistryMethod,
        this: &Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let Some(registry) = self.registry_of(this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match method {
            RegistryMethod::Define => {
                let name = self.coerce_string(first)?;
                let constructor = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                self.define_custom_element(registry, name, constructor)?;
                Ok(Value::Undefined)
            }
            RegistryMethod::Get => {
                let name = self.coerce_string(first)?;
                Ok(self
                    .definition_index(registry, &name)
                    .map_or(Value::Undefined, |index| {
                        self.custom_definitions[index].constructor.clone()
                    }))
            }
            RegistryMethod::GetName => Ok(self
                .definition_for_constructor(&first)
                .map_or(Value::Null, |index| {
                    Value::String(self.custom_definitions[index].name.clone().into())
                })),
            RegistryMethod::WhenDefined => {
                let name = self.coerce_string(first)?;
                if !valid_custom_element_name(&name) {
                    return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                        "SyntaxError",
                        &format!("\"{name}\" is not a valid custom element name"),
                    ))));
                }
                if let Some(index) = self.definition_index(registry, &name) {
                    let constructor = self.custom_definitions[index].constructor.clone();
                    return Ok(Value::Promise(self.fulfilled_promise(constructor)));
                }
                let promise = self
                    .when_defined
                    .entry((registry, name))
                    .or_insert_with(Self::pending_promise)
                    .clone();
                Ok(Value::Promise(promise))
            }
            RegistryMethod::Upgrade => {
                let root = match first.resolve() {
                    Value::Element(handle) => handle.id,
                    Value::Document => self.document_node(),
                    _ => {
                        return Err(self.type_error(
                            "Failed to execute 'upgrade' on 'CustomElementRegistry': parameter 1 is not of type 'Node'.",
                        ));
                    }
                };
                self.upgrade_tree(root)?;
                Ok(Value::Undefined)
            }
        }
    }

    fn define_custom_element(
        &mut self,
        root: NodeId,
        name: String,
        constructor: Value,
    ) -> Result<(), ScriptError> {
        if !is_callable(&constructor) {
            return Err(self.type_error(
                "Failed to execute 'define' on 'CustomElementRegistry': The provided value is not a constructor.",
            ));
        }
        if !valid_custom_element_name(&name) {
            return Err(self.throw_value(dom_exception(
                "SyntaxError",
                &format!("Failed to execute 'define' on 'CustomElementRegistry': \"{name}\" is not a valid custom element name"),
            )));
        }
        if self.definition_index(root, &name).is_some() {
            return Err(self.throw_value(dom_exception(
                "NotSupportedError",
                &format!("Failed to execute 'define' on 'CustomElementRegistry': the name \"{name}\" has already been used with this registry"),
            )));
        }
        if self.definition_for_constructor(&constructor).is_some() {
            return Err(self.throw_value(dom_exception(
                "NotSupportedError",
                "Failed to execute 'define' on 'CustomElementRegistry': this constructor has already been used with this registry",
            )));
        }
        let prototype = self.get_property(&constructor, "prototype")?;
        if is_primitive(&prototype) {
            return Err(
                self.type_error("The prototype of a custom element constructor must be an object")
            );
        }
        let callback = |runtime: &mut Self, name: &str| -> Result<Value, ScriptError> {
            let value = runtime.get_property(&prototype, name)?;
            if matches!(value, Value::Undefined) || is_callable(&value) {
                Ok(value)
            } else {
                Err(runtime.type_error(format!("The '{name}' callback is not a function")))
            }
        };
        let connected = callback(self, "connectedCallback")?;
        let disconnected = callback(self, "disconnectedCallback")?;
        let attribute_changed = callback(self, "attributeChangedCallback")?;
        let mut observed = Vec::new();
        if !matches!(attribute_changed, Value::Undefined) {
            let list = self.get_property(&constructor, "observedAttributes")?;
            if !matches!(list, Value::Undefined) {
                let mut names = Vec::new();
                self.for_each_iterated(list, |runtime, value| {
                    names.push(runtime.coerce_string(value)?);
                    Ok(())
                })?;
                observed = names;
            }
        }
        let mut internals_disabled = false;
        let disabled = self.get_property(&constructor, "disabledFeatures")?;
        if !matches!(disabled, Value::Undefined) {
            self.for_each_iterated(disabled, |runtime, value| {
                internals_disabled |= runtime.coerce_string(value)? == "internals";
                Ok(())
            })?;
        }
        let form_associated = self.get_property(&constructor, "formAssociated")?.truthy();
        let form_callbacks = if form_associated {
            [
                callback(self, "formAssociatedCallback")?,
                callback(self, "formDisabledCallback")?,
                callback(self, "formResetCallback")?,
            ]
        } else {
            [Value::Undefined, Value::Undefined, Value::Undefined]
        };
        self.custom_registered += 1;
        self.custom_definitions.push(Definition {
            root,
            name: name.clone(),
            constructor: constructor.clone(),
            observed,
            connected,
            disconnected,
            attribute_changed,
            construction_stack: Vec::new(),
            form_associated,
            form_callbacks,
            internals_disabled,
        });
        self.document.borrow_mut().record_element_changes(true);
        let candidates = {
            let elements = self.elements_within(root);
            let document = self.document.borrow();
            (elements.into_iter())
                .filter(|&node| {
                    document
                        .element(node)
                        .is_some_and(|element| element.name == name)
                })
                .collect::<Vec<_>>()
        };
        for node in candidates {
            self.try_upgrade(node)?;
        }
        self.report_form_associated()?;
        if let Some(promise) = self.when_defined.remove(&(root, name)) {
            self.resolve_promise(&promise, constructor)?;
        }
        Ok(())
    }

    // the HTMLElement constructor as a custom element's super(): the element being upgraded,
    // or a new element named by the definition
    pub(super) fn construct_custom_element(
        &mut self,
        interface: &str,
        new_target: &Value,
    ) -> Result<Value, ScriptError> {
        let Some(index) = self.definition_for_constructor(new_target) else {
            return Err(self.type_error(format!(
                "Failed to construct '{interface}': Illegal constructor"
            )));
        };
        let prototype = self.prototype_from_constructor(new_target)?;
        let node = match self.custom_definitions[index].construction_stack.last_mut() {
            Some(upgrade) if !upgrade.constructed => {
                upgrade.constructed = true;
                upgrade.node
            }
            Some(_) => {
                return Err(self.throw_value(dom_exception(
                    "InvalidStateError",
                    "This element has already been constructed.",
                )));
            }
            None => {
                let name = self.custom_definitions[index].name.clone();
                self.document.borrow_mut().create_element(&name)
            }
        };
        self.node_handle(node)
            .object
            .borrow_mut()
            .set_prototype(Some(prototype));
        self.custom_states.insert(node, index);
        self.custom_version += 1;
        Ok(self.node_value(node))
    }

    // document.createElement for a defined name runs the constructor right away
    pub(super) fn create_custom_element(
        &mut self,
        name: &str,
    ) -> Result<Option<Value>, ScriptError> {
        let Some(index) = self.definition_index(self.active_root(), name) else {
            return Ok(None);
        };
        let constructor = self.custom_definitions[index].constructor.clone();
        let element = self.construct(constructor.clone(), Vec::new(), Some(constructor))?;
        match element.resolve() {
            Value::Element(handle)
                if self
                    .document
                    .borrow()
                    .element(handle.id)
                    .is_some_and(|element| element.name == name) =>
            {
                Ok(Some(Value::Element(handle)))
            }
            _ => Err(self.throw_value(dom_exception(
                "NotSupportedError",
                "The result of constructing a custom element must be a new element with its name.",
            ))),
        }
    }

    // upgrades a node and everything below it in tree order, leaving template contents alone
    pub(super) fn upgrade_tree(&mut self, root: NodeId) -> Result<(), ScriptError> {
        if !self.has_custom_elements() {
            return Ok(());
        }
        for node in self.elements_within(root) {
            self.try_upgrade(node)?;
        }
        Ok(())
    }

    // upgrades an element whose name has a definition and that is not custom yet
    fn try_upgrade(&mut self, node: NodeId) -> Result<(), ScriptError> {
        if self.custom_states.contains_key(&node) {
            return Ok(());
        }
        let name = match self.document.borrow().element(node) {
            Some(element) if element.name.contains('-') => element.name.clone(),
            _ => return Ok(()),
        };
        let Some(index) = self.definition_index(self.registry_root(node), &name) else {
            return Ok(());
        };
        let constructor = self.custom_definitions[index].constructor.clone();
        self.custom_definitions[index]
            .construction_stack
            .push(Upgrade {
                node,
                constructed: false,
            });
        let constructed = self.construct(constructor.clone(), Vec::new(), Some(constructor));
        self.custom_definitions[index].construction_stack.pop();
        if let Err(error) = constructed {
            self.custom_states.remove(&node);
            self.custom_version += 1;
            self.report_exception(error);
            return Ok(());
        }
        self.custom_states.insert(node, index);
        self.custom_version += 1;
        // record the owner before callbacks can change the tree or trigger more reactions
        let association = self.custom_definitions[index]
            .form_associated
            .then(|| self.record_form_state(node));
        let attributes = self
            .document
            .borrow()
            .element(node)
            .map(|element| {
                element
                    .attrs
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for (attribute, value) in attributes {
            self.attribute_changed(node, &attribute, None, Some(value))?;
        }
        if self.connected_to_document(node) {
            self.lifecycle(node, |definition| definition.connected.clone(), Vec::new())?;
        }
        if let Some(state) = association {
            self.notify_form_changes(node, (None, false), state)?;
        }
        Ok(())
    }

    fn attribute_changed(
        &mut self,
        node: NodeId,
        name: &str,
        old: Option<String>,
        new: Option<String>,
    ) -> Result<(), ScriptError> {
        let Some(&index) = self.custom_states.get(&node) else {
            return Ok(());
        };
        if !self.custom_definitions[index]
            .observed
            .iter()
            .any(|observed| observed == name)
        {
            return Ok(());
        }
        let text =
            |value: Option<String>| value.map_or(Value::Null, |value| Value::String(value.into()));
        let arguments = vec![
            Value::String(name.into()),
            text(old),
            text(new),
            Value::Null,
        ];
        self.lifecycle(
            node,
            |definition| definition.attribute_changed.clone(),
            arguments,
        )
    }

    fn lifecycle(
        &mut self,
        node: NodeId,
        callback: impl Fn(&Definition) -> Value,
        arguments: Vec<Value>,
    ) -> Result<(), ScriptError> {
        let Some(&index) = self.custom_states.get(&node) else {
            return Ok(());
        };
        let callback = callback(&self.custom_definitions[index]);
        if matches!(callback, Value::Undefined) || self.upgrading(node) {
            return Ok(());
        }
        let element = self.node_value(node);
        match self.call_function(callback, element, arguments) {
            Ok(_) => Ok(()),
            Err(error) if self.interrupted => Err(error),
            Err(error) => {
                self.report_exception(error);
                Ok(())
            }
        }
    }

    // the custom element reactions for every change since the last DOM call returned
    pub(super) fn run_element_reactions(&mut self) -> Result<(), ScriptError> {
        if self.is_content_script {
            return Ok(());
        }
        loop {
            let entries = self.document.borrow_mut().take_element_changes();
            if entries.is_empty() {
                return Ok(());
            }
            for entry in entries {
                match entry.mutation {
                    Mutation::ChildList { added, removed, .. } => {
                        let was_connected = (std::iter::once(&entry.target))
                            .chain(&entry.ancestors)
                            .any(|&node| self.is_document_root(node));
                        for node in removed {
                            self.report_form_removal(node)?;
                            if !was_connected || self.connected_to_document(node) {
                                continue;
                            }
                            for element in self.custom_subtree(node) {
                                self.lifecycle(
                                    element,
                                    |definition| definition.disconnected.clone(),
                                    Vec::new(),
                                )?;
                            }
                        }
                        for node in added {
                            for element in self.elements_within(node) {
                                if self.custom_states.contains_key(&element) {
                                    if self.connected_to_document(element) {
                                        self.lifecycle(
                                            element,
                                            |definition| definition.connected.clone(),
                                            Vec::new(),
                                        )?;
                                    }
                                } else {
                                    self.try_upgrade(element)?;
                                }
                            }
                        }
                    }
                    Mutation::Attribute { name, old } => {
                        let new = self
                            .document
                            .borrow()
                            .attribute(entry.target, &name)
                            .map(str::to_string);
                        self.attribute_changed(entry.target, &name, old, new)?;
                    }
                    Mutation::CharacterData { .. } => {}
                }
            }
            self.report_form_associated()?;
        }
    }

    pub(super) fn custom_subtree(&self, node: NodeId) -> Vec<NodeId> {
        let mut elements = self.elements_within(node);
        elements.retain(|node| self.custom_states.contains_key(node));
        elements
    }
}
