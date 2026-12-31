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

pub(super) enum Reaction {
    Upgrade,
    Connect,
    Disconnect,
    Move,
    Attribute {
        name: String,
        old: Option<String>,
        new: Option<String>,
    },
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
    moved: Value,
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
        tracer.trace_value(&self.moved);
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
                    moved: Value::Undefined,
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
    // none the one whose code runs. documents without a page, and templates, have no registry
    pub(super) fn registry_root(&self, node: NodeId) -> Option<NodeId> {
        let document = self.document.borrow();
        let root = document.shadow_including_root(node);
        if self.is_document_root(root) {
            Some(root)
        } else if matches!(document.kind(root), Some(NodeKind::Document))
            || document.is_pageless(root)
        {
            None
        } else {
            Some(self.active_root())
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
        let moved = callback(self, "connectedMoveCallback")?;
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
            moved,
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
        let result = self.construct(constructor.clone(), Vec::new(), Some(constructor));
        let error = match result {
            Ok(value) => {
                if let Value::Element(handle) = value.resolve() {
                    let node = handle.id;
                    let doc = self.document.borrow();
                    if doc.element(node).is_some_and(|el| {
                        el.name == name
                            && el.namespace == crate::dom::Namespace::Html
                            && el.attrs.is_empty()
                    }) && doc.children(node).is_empty()
                        && doc.parent(node).is_none()
                        && self
                            .custom_definition_of(node)
                            .is_none_or(|id| self.custom_definitions[id].root == self.active_root())
                    {
                        return Ok(Some(Value::Element(handle)));
                    }
                }
                self.throw_value(dom_exception("NotSupportedError","A custom element constructor must return an empty, detached element with its name."))
            }
            Err(error) if self.interrupted => return Err(error),
            Err(error) => error,
        };
        self.report_exception(error);
        let node = self.document.borrow_mut().create_element(name);
        self.failed_custom.insert(node);
        let handle = self.node_handle(node);
        let prototype = self
            .intrinsics_of(self.wrapper_realm(node))
            .dom
            .prototype("HTMLUnknownElement");
        handle.object.borrow_mut().set_prototype(Some(prototype));
        Ok(Some(Value::Element(handle)))
    }

    pub(super) fn note_parsed_custom(&mut self, fragment: NodeId) {
        if !self.has_custom_elements() {
            return;
        }
        let elements = self.elements_within(fragment);
        let document = self.document.borrow();
        self.parsed_custom
            .extend(elements.into_iter().filter(|&node| {
                document
                    .element(node)
                    .is_some_and(|element| element.name.contains('-'))
            }));
    }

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
        if self.custom_states.contains_key(&node) || self.failed_custom.contains(&node) {
            return Ok(());
        }
        let name = match self.document.borrow().element(node) {
            Some(element)
                if element.namespace == crate::dom::Namespace::Html
                    && element.name.contains('-') =>
            {
                element.name.clone()
            }
            _ => return Ok(()),
        };
        let Some(index) = self
            .registry_root(node)
            .and_then(|root| self.definition_index(root, &name))
        else {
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
        let error = match constructed {
            Ok(value) if matches!(value.resolve(),Value::Element(handle) if handle.id==node) => {
                None
            }
            Ok(_) => {
                Some(self.type_error("A custom element upgrade must return the original element"))
            }
            Err(error) => Some(error),
        };
        if let Some(error) = error {
            self.custom_states.remove(&node);
            self.custom_reactions.remove(&node);
            self.failed_custom.insert(node);
            self.custom_version += 1;
            if self.interrupted {
                return Err(error);
            }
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
    fn enqueue_reaction(&mut self, order: &mut Vec<NodeId>, node: NodeId, action: Reaction) {
        order.push(node);
        self.custom_reactions
            .entry(node)
            .or_default()
            .push_back(action);
    }

    fn invoke_reactions(&mut self, order: Vec<NodeId>) -> Result<(), ScriptError> {
        // a nested dom call on the same node drains its existing callbacks first
        for node in order {
            while let Some(action) = self
                .custom_reactions
                .get_mut(&node)
                .and_then(VecDeque::pop_front)
            {
                match action {
                    Reaction::Upgrade => self.try_upgrade(node)?,
                    Reaction::Connect => {
                        self.lifecycle(node, |d| d.connected.clone(), Vec::new())?
                    }
                    Reaction::Disconnect => {
                        self.lifecycle(node, |d| d.disconnected.clone(), Vec::new())?
                    }
                    Reaction::Move => self.lifecycle(node, |d| d.moved.clone(), Vec::new())?,
                    Reaction::Attribute { name, old, new } => {
                        self.attribute_changed(node, &name, old, new)?
                    }
                }
            }
            self.custom_reactions.remove(&node);
        }
        Ok(())
    }

    pub(super) fn run_element_reactions(&mut self) -> Result<(), ScriptError> {
        self.run_ordered_reactions(Vec::new())
    }

    pub(super) fn run_ordered_reactions(
        &mut self,
        mut order: Vec<NodeId>,
    ) -> Result<(), ScriptError> {
        if self.is_content_script {
            return Ok(());
        }
        loop {
            let entries = self.document.borrow_mut().take_element_reactions();
            if entries.is_empty() {
                self.parsed_custom.clear();
                return Ok(());
            }

            for (entry, moved) in entries {
                match entry.mutation {
                    Mutation::ChildList { added, removed, .. } => {
                        let connected = self.is_document_root(
                            entry.ancestors.last().copied().unwrap_or(entry.target),
                        );
                        let replacing = !removed.is_empty();
                        let first = order.len();
                        let mut upgrades = Vec::new();
                        if !moved {
                            for node in removed {
                                self.report_form_removal(node)?;
                                if connected {
                                    for element in self.custom_subtree(node) {
                                        let definition = self.custom_states[&element];
                                        if !matches!(
                                            self.custom_definitions[definition].disconnected,
                                            Value::Undefined
                                        ) {
                                            self.enqueue_reaction(
                                                &mut order,
                                                element,
                                                Reaction::Disconnect,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        for node in added {
                            for element in self.elements_within(node) {
                                if let Some(&definition) = self.custom_states.get(&element) {
                                    if !connected {
                                        continue;
                                    }
                                    if moved {
                                        if !matches!(
                                            self.custom_definitions[definition].moved,
                                            Value::Undefined
                                        ) {
                                            self.enqueue_reaction(
                                                &mut order,
                                                element,
                                                Reaction::Move,
                                            );
                                            continue;
                                        }
                                        if !matches!(
                                            self.custom_definitions[definition].disconnected,
                                            Value::Undefined
                                        ) {
                                            self.enqueue_reaction(
                                                &mut order,
                                                element,
                                                Reaction::Disconnect,
                                            );
                                        }
                                    }
                                    if !matches!(
                                        self.custom_definitions[definition].connected,
                                        Value::Undefined
                                    ) {
                                        self.enqueue_reaction(
                                            &mut order,
                                            element,
                                            Reaction::Connect,
                                        );
                                    }
                                } else if (connected || self.parsed_custom.contains(&element))
                                    && !self.failed_custom.contains(&element)
                                    && self
                                        .document
                                        .borrow()
                                        .element(element)
                                        .is_some_and(|e| e.name.contains('-'))
                                {
                                    self.enqueue_reaction(
                                        if replacing { &mut upgrades } else { &mut order },
                                        element,
                                        Reaction::Upgrade,
                                    );
                                }
                            }
                        }
                        // fragment parsing queues upgrades before the replaced children disconnect
                        if !upgrades.is_empty() {
                            order.splice(first..first, upgrades);
                        }
                    }
                    Mutation::Attribute { name, old } => {
                        let node = entry.target;
                        if let Some(&definition) = self.custom_states.get(&node)
                            && self.custom_definitions[definition].observed.contains(&name)
                        {
                            let new = self
                                .document
                                .borrow()
                                .attribute(node, &name)
                                .map(str::to_string);
                            self.enqueue_reaction(
                                &mut order,
                                node,
                                Reaction::Attribute { name, old, new },
                            );
                        }
                    }
                    Mutation::CharacterData { .. } => {}
                }
            }
            if let Err(error) = self.invoke_reactions(std::mem::take(&mut order)) {
                self.custom_reactions.clear();
                return Err(error);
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
