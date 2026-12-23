// Attr and NamedNodeMap, which read and write through to the element that holds the attributes

use super::interfaces::Access;
use super::object::{JsObject, ObjectClass, ObjectHandle, ObjectWeak, new_object};
use super::realm::{Builder, Native};
use super::*;

const XLINK: &str = "http://www.w3.org/1999/xlink";
const XML: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS: &str = "http://www.w3.org/2000/xmlns/";

pub(super) struct AttrRecord {
    name: String,
    namespace: Option<String>,
    owner: RefCell<Option<ElementHandle>>,
    // as last seen on the owner, which an attribute keeps once it is taken off
    value: RefCell<String>,
}

impl AttrRecord {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Some(owner) = self.owner.borrow().as_ref() {
            tracer.trace_element(owner);
        }
    }

    fn split_name(&self) -> (Option<&str>, &str) {
        match self.name.split_once(':') {
            Some((prefix, local)) if self.namespace.is_some() => (Some(prefix), local),
            _ => (None, &self.name),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AttributeMember {
    Get(&'static str),
    SetValue,
    Length,
    Map(&'static str),
}

pub(super) fn define_members(build: &Builder, attr: &ObjectHandle, map: &ObjectHandle) {
    for name in [
        "namespaceURI",
        "prefix",
        "localName",
        "name",
        "value",
        "ownerElement",
        "specified",
    ] {
        build.getter(
            attr,
            name,
            Native::Attribute(AttributeMember::Get(name)),
            (name == "value").then_some(Native::Attribute(AttributeMember::SetValue)),
        );
    }
    build.getter(
        map,
        "length",
        Native::Attribute(AttributeMember::Length),
        None,
    );
    for (name, length) in [
        ("getNamedItem", 1),
        ("getNamedItemNS", 2),
        ("item", 1),
        ("removeNamedItem", 1),
        ("removeNamedItemNS", 2),
        ("setNamedItem", 1),
        ("setNamedItemNS", 1),
    ] {
        build.method(
            map,
            name,
            Native::Attribute(AttributeMember::Map(name)),
            length,
        );
    }
    build.method(map, "@@iterator", Native::ArrayValues, 0);
}

fn text(value: &str) -> Value {
    Value::String(value.into())
}

fn optional_text(value: Option<&str>) -> Value {
    value.map_or(Value::Null, text)
}

fn record_of(value: &Value) -> Option<Rc<AttrRecord>> {
    let Value::Object(object) = value.resolve() else {
        return None;
    };
    match &object.borrow().class {
        ObjectClass::Attr(record) => Some(record.clone()),
        _ => None,
    }
}

impl ScriptRuntime {
    fn new_attr(&self, record: AttrRecord) -> ObjectHandle {
        new_object(JsObject::with_prototype(
            Some(self.intrinsics.hosts["Attr"].clone()),
            ObjectClass::Attr(Rc::new(record)),
        ))
    }

    fn remember_attribute_object(&self, node: NodeId, object: ObjectWeak) {
        let mut known = self.attribute_objects.borrow_mut();
        let objects = known.entry(node).or_default();
        objects.retain(ObjectWeak::is_alive);
        objects.push(object);
    }

    fn known_attr(&self, node: NodeId, name: &str) -> Option<(ObjectHandle, Rc<AttrRecord>)> {
        let known = self.attribute_objects.borrow();
        known.get(&node)?.iter().find_map(|object| {
            let object = object.upgrade()?;
            let record = record_of(&Value::Object(object.clone()))?;
            let holds = record.name.eq_ignore_ascii_case(name)
                && self
                    .attr_owner(&record)
                    .is_some_and(|owner| owner.id == node);
            holds.then_some((object, record))
        })
    }

    // the element that has the attribute, none once it was taken off
    fn attr_owner(&self, record: &AttrRecord) -> Option<ElementHandle> {
        let owner = record.owner.borrow().clone()?;
        let document = self.document.borrow();
        if let Some(value) = document.attribute(owner.id, &record.name) {
            value.clone_into(&mut record.value.borrow_mut());
            return Some(owner);
        }
        *record.owner.borrow_mut() = None;
        None
    }

    // called before an attribute goes, so the object script has for it keeps its value
    pub(super) fn release_attribute(&self, node: NodeId, name: &str) {
        if let Some((_, record)) = self.known_attr(node, name) {
            *record.owner.borrow_mut() = None;
        }
    }

    // the namespace the parser gives foreign attributes, which elements store by name alone
    fn attribute_namespace(&self, node: NodeId, name: &str) -> Option<&'static str> {
        let document = self.document.borrow();
        if document.element(node)?.namespace == crate::dom::Namespace::Html {
            return None;
        }
        match name.split_once(':') {
            Some(("xlink", _)) => Some(XLINK),
            Some(("xml", _)) => Some(XML),
            Some(("xmlns", _)) => Some(XMLNS),
            None if name == "xmlns" => Some(XMLNS),
            _ => None,
        }
    }

    pub(super) fn attribute_object(&self, node: NodeId, name: &str) -> Value {
        if let Some((object, _)) = self.known_attr(node, name) {
            return Value::Object(object);
        }
        let Some(value) = self
            .document
            .borrow()
            .attribute(node, name)
            .map(str::to_string)
        else {
            return Value::Null;
        };
        let object = self.new_attr(AttrRecord {
            name: name.to_string(),
            namespace: self.attribute_namespace(node, name).map(str::to_string),
            owner: RefCell::new(Some(self.node_handle(node))),
            value: RefCell::new(value),
        });
        self.remember_attribute_object(node, object.downgrade());
        Value::Object(object)
    }

    pub(super) fn attribute_at(&self, node: NodeId, index: usize) -> Option<Value> {
        let name = {
            let document = self.document.borrow();
            let (name, _) = document.element(node)?.attrs.iter().nth(index)?;
            name.clone()
        };
        Some(self.attribute_object(node, &name))
    }

    pub(super) fn attribute_names(&self, node: NodeId) -> Vec<String> {
        self.document
            .borrow()
            .element(node)
            .map(|element| element.attrs.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub(super) fn index_count(&self, object: &JsObject) -> usize {
        match &object.class {
            ObjectClass::NamedNodeMap(owner) => self
                .document
                .borrow()
                .element(owner.id)
                .map_or(0, |element| element.attrs.iter().count()),
            _ => super::operations::exotic_length(object),
        }
    }

    pub(super) fn attributes_object(&self, handle: &ElementHandle) -> Value {
        let known = self
            .attribute_objects
            .borrow()
            .get(&handle.id)
            .and_then(|objects| {
                objects
                    .iter()
                    .filter_map(ObjectWeak::upgrade)
                    .find(|object| matches!(object.borrow().class, ObjectClass::NamedNodeMap(_)))
            });
        Value::Object(known.unwrap_or_else(|| {
            let map = new_object(JsObject::with_prototype(
                Some(self.intrinsics.hosts["NamedNodeMap"].clone()),
                ObjectClass::NamedNodeMap(handle.clone()),
            ));
            self.remember_attribute_object(handle.id, map.downgrade());
            map
        }))
    }

    // what a map answers for a key it does not store: an index, or a name that neither the
    // map nor its prototypes have
    pub(super) fn map_attribute(&self, map: &ObjectHandle, key: &str) -> Option<Value> {
        let node = match &map.borrow().class {
            ObjectClass::NamedNodeMap(owner) => owner.id,
            _ => return None,
        };
        if let Some(index) = super::object::array_index(key) {
            return self.attribute_at(node, index as usize);
        }
        if !self
            .document
            .borrow()
            .element(node)?
            .attrs
            .keys()
            .any(|name| name == key)
        {
            return None;
        }
        let mut current = Some(map.clone());
        while let Some(object) = current {
            if object.borrow().contains_key(key) {
                return None;
            }
            current = object.borrow().prototype_or(&self.intrinsics);
        }
        Some(self.attribute_object(node, key))
    }

    // an attribute's stored name from the name a method was given, which html elements hold in
    // lowercase
    fn given_attribute_name(&self, node: NodeId, name: String) -> String {
        let html = self
            .document
            .borrow()
            .element(node)
            .is_none_or(|element| element.namespace == crate::dom::Namespace::Html);
        if html {
            name.to_ascii_lowercase()
        } else {
            name
        }
    }

    // attributes script set with a namespace of its own are stored by name alone, so those
    // match by their local name
    pub(super) fn find_attribute_ns(
        &mut self,
        node: NodeId,
        arguments: &[Value],
    ) -> Result<Option<String>, ScriptError> {
        let namespace = self.namespace_argument(arguments.first())?;
        let local = self.coerce_string(arguments.get(1).cloned().unwrap_or(Value::Undefined))?;
        Ok(self.attribute_names(node).into_iter().find(|name| {
            let tail = name.rsplit_once(':').map(|(_, tail)| tail);
            match self.attribute_namespace(node, name) {
                Some(known) => namespace.as_deref() == Some(known) && tail.unwrap_or(name) == local,
                None => *name == local || tail == Some(&local),
            }
        }))
    }

    fn namespace_argument(&mut self, value: Option<&Value>) -> Result<Option<String>, ScriptError> {
        Ok(match value {
            None | Some(Value::Null | Value::Undefined) => None,
            Some(value) => Some(self.coerce_string(value.clone())?).filter(|uri| !uri.is_empty()),
        })
    }

    pub(super) fn create_attribute(
        &mut self,
        method: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let failed = format!("Failed to execute '{method}' on 'Document'");
        let with_namespace = method == "createAttributeNS";
        let mut name = self.coerce_string(
            arguments
                .get(usize::from(with_namespace))
                .cloned()
                .unwrap_or(Value::Undefined),
        )?;
        let namespace = if with_namespace {
            self.namespace_argument(arguments.first())?
        } else {
            name.make_ascii_lowercase();
            None
        };
        if !valid_element_local_name(&name) {
            return Err(self.throw_value(dom_exception(
                "InvalidCharacterError",
                &format!(
                    "{failed}: The localName provided ('{name}') contains an invalid character."
                ),
            )));
        }
        if with_namespace {
            let prefix = name.split_once(':').map(|(prefix, _)| prefix);
            let is_xmlns = prefix.unwrap_or(&name) == "xmlns";
            let given = namespace.as_deref();
            if (prefix.is_some() && given.is_none())
                || (prefix == Some("xml") && given != Some(XML))
                || is_xmlns != (given == Some(XMLNS))
            {
                return Err(self.throw_value(dom_exception(
                    "NamespaceError",
                    &format!(
                        "{failed}: The namespace URI provided ('{}') is not valid for the qualified name provided ('{name}').",
                        given.unwrap_or_default()
                    ),
                )));
            }
        }
        Ok(Value::Object(self.new_attr(AttrRecord {
            name,
            namespace,
            owner: RefCell::new(None),
            value: RefCell::new(String::new()),
        })))
    }

    pub(super) fn attribute_node_member(
        &mut self,
        handle: &ElementHandle,
        method: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match method {
            "getAttributeNode" => {
                let name = self.coerce_string(first)?;
                let name = self.given_attribute_name(handle.id, name);
                Ok(self.attribute_object(handle.id, &name))
            }
            "getAttributeNodeNS" => Ok(self
                .find_attribute_ns(handle.id, arguments)?
                .map_or(Value::Null, |name| self.attribute_object(handle.id, &name))),
            "removeAttributeNode" => {
                let failed = "Failed to execute 'removeAttributeNode' on 'Element'";
                let Some(record) = record_of(&first) else {
                    return Err(
                        self.type_error(format!("{failed}: parameter 1 is not of type 'Attr'."))
                    );
                };
                if self
                    .attr_owner(&record)
                    .is_none_or(|owner| owner.id != handle.id)
                {
                    return Err(self.throw_value(dom_exception(
                        "NotFoundError",
                        &format!("{failed}: The node provided is owned by another element."),
                    )));
                }
                self.remove_element_attribute(handle, &record.name);
                Ok(first)
            }
            _ => self.put_attribute(
                handle,
                first,
                &format!("Failed to execute '{method}' on 'Element'"),
            ),
        }
    }

    fn put_attribute(
        &mut self,
        handle: &ElementHandle,
        attr: Value,
        failed: &str,
    ) -> Result<Value, ScriptError> {
        let (Value::Object(object), Some(record)) = (attr.resolve(), record_of(&attr)) else {
            return Err(self.type_error(format!("{failed}: parameter 1 is not of type 'Attr'.")));
        };
        if let Some(owner) = self.attr_owner(&record) {
            if owner.id == handle.id {
                return Ok(attr);
            }
            return Err(self.throw_value(dom_exception(
                "InUseAttributeError",
                &format!("{failed}: The node provided is an attribute node that is already an attribute of another Element; attribute nodes must be explicitly cloned."),
            )));
        }
        let old = self.attribute_object(handle.id, &record.name);
        self.release_attribute(handle.id, &record.name);
        let value = record.value.borrow().clone();
        self.set_element_attribute(handle, &record.name, value);
        *record.owner.borrow_mut() = Some(handle.clone());
        self.remember_attribute_object(handle.id, object.downgrade());
        Ok(old)
    }

    fn set_attr_value(&mut self, record: &AttrRecord, value: String) {
        match self.attr_owner(record) {
            Some(owner) => {
                self.set_element_attribute(&owner, &record.name, value);
            }
            None => *record.value.borrow_mut() = value,
        }
    }

    pub(super) fn call_attribute(
        &mut self,
        member: AttributeMember,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        if let AttributeMember::Get(_) | AttributeMember::SetValue = member {
            let Some(record) = record_of(this) else {
                return Err(self.type_error("Illegal invocation"));
            };
            let AttributeMember::Get(name) = member else {
                let value =
                    self.coerce_string(arguments.first().cloned().unwrap_or(Value::Undefined))?;
                self.set_attr_value(&record, value);
                if !self.custom_definitions.is_empty() {
                    self.run_element_reactions()?;
                }
                return Ok(Value::Undefined);
            };
            let owner = self.attr_owner(&record);
            let (prefix, local) = record.split_name();
            return Ok(match name {
                "namespaceURI" => optional_text(record.namespace.as_deref()),
                "prefix" => optional_text(prefix),
                "localName" => text(local),
                "name" => text(&record.name),
                "value" => text(&record.value.borrow()),
                "ownerElement" => owner.map_or(Value::Null, Value::Element),
                _ => Value::Bool(true),
            });
        }
        let owner = match this.resolve() {
            Value::Object(map) => match &map.borrow().class {
                ObjectClass::NamedNodeMap(owner) => Some(owner.clone()),
                _ => None,
            },
            _ => None,
        };
        let Some(owner) = owner else {
            return Err(self.type_error("Illegal invocation"));
        };
        let AttributeMember::Map(name) = member else {
            return Ok(Value::Number(self.attribute_names(owner.id).len() as f64));
        };
        let failed = format!("Failed to execute '{name}' on 'NamedNodeMap'");
        let needed = 1 + usize::from(matches!(name, "getNamedItemNS" | "removeNamedItemNS"));
        if arguments.len() < needed {
            return Err(self.type_error(format!(
                "{failed}: {needed} argument{} required, but only {} present.",
                if needed == 1 { "" } else { "s" },
                arguments.len()
            )));
        }
        let first = arguments[0].clone();
        match name {
            "item" => {
                let index = self.coerce_uint32(first)?;
                Ok(self
                    .attribute_at(owner.id, index as usize)
                    .unwrap_or(Value::Null))
            }
            "setNamedItem" | "setNamedItemNS" => {
                let old = self.put_attribute(&owner, first, &failed)?;
                if !self.custom_definitions.is_empty() {
                    self.run_element_reactions()?;
                }
                Ok(old)
            }
            _ => {
                let (asked, found) = if needed == 2 {
                    let local = self.coerce_string(arguments[1].clone())?;
                    let namespace = self.namespace_argument(Some(&first))?.unwrap_or_default();
                    let found =
                        self.find_attribute_ns(owner.id, &[text(&namespace), text(&local)])?;
                    (format!("{namespace}::{local}"), found)
                } else {
                    let asked = self.coerce_string(first)?;
                    let name = self.given_attribute_name(owner.id, asked.clone());
                    (asked, Some(name))
                };
                let attr = found.map_or(Value::Null, |name| self.attribute_object(owner.id, &name));
                if name.starts_with("get") {
                    return Ok(attr);
                }
                let Some(record) = record_of(&attr) else {
                    return Err(self.throw_value(dom_exception(
                        "NotFoundError",
                        &format!("{failed}: No item with name '{asked}' was found."),
                    )));
                };
                self.remove_element_attribute(&owner, &record.name);
                if !self.custom_definitions.is_empty() {
                    self.run_element_reactions()?;
                }
                Ok(attr)
            }
        }
    }

    // a member Attr has from Node, or none when the value is no attribute
    pub(super) fn call_attr_node(
        &mut self,
        name: &str,
        access: Access,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Option<Value>, ScriptError> {
        let Some(record) = record_of(this) else {
            return Ok(None);
        };
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let owner = self.attr_owner(&record);
        Ok(Some(match (name, access) {
            ("nodeType", Access::Get) => Value::Number(2.0),
            ("nodeName", Access::Get) => text(&record.name),
            ("nodeValue" | "textContent", Access::Get) => text(&record.value.borrow()),
            ("nodeValue" | "textContent", Access::Set) => {
                let value = match first {
                    Value::Null | Value::Undefined => String::new(),
                    value => self.coerce_string(value)?,
                };
                self.set_attr_value(&record, value);
                Value::Undefined
            }
            (
                "parentNode" | "parentElement" | "firstChild" | "lastChild" | "previousSibling"
                | "nextSibling",
                Access::Get,
            ) => Value::Null,
            ("childNodes", Access::Get) => self.node_list(Vec::new()),
            ("isConnected", Access::Get) | ("hasChildNodes", Access::Call) => Value::Bool(false),
            ("ownerDocument", Access::Get) => match owner {
                Some(owner) => self.get_property(&Value::Element(owner), "ownerDocument")?,
                None => Value::Document,
            },
            ("baseURI", Access::Get) => self.get_property(&Value::Document, "baseURI")?,
            ("getRootNode", Access::Call) => this.clone(),
            ("normalize", Access::Call) => Value::Undefined,
            ("cloneNode", Access::Call) => self.clone_attr(this).unwrap_or(Value::Null),
            ("contains" | "isSameNode", Access::Call) => {
                Value::Bool(record_of(&first).is_some_and(|other| Rc::ptr_eq(&other, &record)))
            }
            ("isEqualNode", Access::Call) => Value::Bool(record_of(&first).is_some_and(|other| {
                self.attr_owner(&other);
                record.split_name().1 == other.split_name().1
                    && record.namespace == other.namespace
                    && *record.value.borrow() == *other.value.borrow()
            })),
            ("compareDocumentPosition", Access::Call) => {
                return self.compare_attributes(this, &first).map(Some);
            }
            ("lookupNamespaceURI" | "lookupPrefix" | "isDefaultNamespace", Access::Call) => {
                match owner {
                    Some(owner) => {
                        let owner = Value::Element(owner);
                        let method = self.get_property(&owner, name)?;
                        self.call_function(method, owner, arguments.to_vec())?
                    }
                    None if name == "isDefaultNamespace" => {
                        Value::Bool(self.namespace_argument(Some(&first))?.is_none())
                    }
                    None => Value::Null,
                }
            }
            ("appendChild" | "insertBefore", Access::Call) => {
                return Err(self.throw_value(dom_exception(
                    "HierarchyRequestError",
                    &format!("Failed to execute '{name}' on 'Node': This node type does not support this method."),
                )));
            }
            ("removeChild" | "replaceChild", Access::Call) => {
                return Err(self.throw_value(dom_exception(
                    if name == "removeChild" { "NotFoundError" } else { "HierarchyRequestError" },
                    &format!("Failed to execute '{name}' on 'Node': This node type does not support this method."),
                )));
            }
            _ => return Err(self.type_error("Illegal invocation")),
        }))
    }

    pub(super) fn attr_name(value: &Value) -> Option<String> {
        record_of(value).map(|record| record.name.clone())
    }

    pub(super) fn clone_attr(&self, attr: &Value) -> Option<Value> {
        let record = record_of(attr)?;
        self.attr_owner(&record);
        Some(Value::Object(self.new_attr(AttrRecord {
            name: record.name.clone(),
            namespace: record.namespace.clone(),
            owner: RefCell::new(None),
            value: RefCell::new(record.value.borrow().clone()),
        })))
    }

    // compareDocumentPosition where either side is an attribute, placed by its element
    pub(super) fn compare_attributes(
        &mut self,
        node: &Value,
        other: &Value,
    ) -> Result<Value, ScriptError> {
        const PRECEDING: u16 = 2;
        const FOLLOWING: u16 = 4;
        let place = |runtime: &Self, value: &Value| match record_of(value) {
            Some(record) => (
                runtime.attr_owner(&record).map(|owner| owner.id),
                Some(record),
            ),
            None => (runtime.node_object_id(value), None),
        };
        let (from, from_attr) = place(self, node);
        let (to, to_attr) = place(self, other);
        if to.is_none() && to_attr.is_none() {
            return Err(self.type_error(
                "Failed to execute 'compareDocumentPosition' on 'Node': parameter 1 is not of type 'Node'.",
            ));
        }
        if let (Some(left), Some(right)) = (&from_attr, &to_attr)
            && Rc::ptr_eq(left, right)
        {
            return Ok(Value::Number(0.0));
        }
        let (Some(from), Some(to)) = (from, to) else {
            // unattached, so the order only has to be the same each time
            let order = if from_attr.map(|record| Rc::as_ptr(&record))
                < to_attr.map(|record| Rc::as_ptr(&record))
            {
                FOLLOWING
            } else {
                PRECEDING
            };
            return Ok(Value::Number(f64::from(1 | 32 | order)));
        };
        let position = super::interfaces::document_position(&self.document.borrow(), from, to);
        Ok(Value::Number(f64::from(match (from_attr, to_attr) {
            (Some(left), Some(right)) if from == to => {
                let names = self.attribute_names(from);
                let at = |record: &AttrRecord| names.iter().position(|name| *name == record.name);
                32 | if at(&left) < at(&right) {
                    FOLLOWING
                } else {
                    PRECEDING
                }
            }
            (Some(_), None) if from == to => 8 | PRECEDING,
            (None, Some(_)) if from == to => 16 | FOLLOWING,
            (Some(_), _) if position & 16 != 0 => FOLLOWING,
            (_, Some(_)) if position & 8 != 0 => PRECEDING,
            _ => position,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(body: &str, script: &str) -> String {
        let document = crate::dom::Document::parse(&format!("<body>{body}</body>"))
            .expect("the page should parse");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .execute(&format!(
                r#"const p = document.querySelector("p"), map = p.attributes;
                const fails = run => {{ try {{ run(); return "none"; }} catch (error) {{ return error.name; }} }};
                console.log([{script}].map(String).join("|"));"#
            ))
            .expect("the script should run");
        runtime.logs().join("\n")
    }

    const PAGE: &str = r#"<p id="a" class="b" data-x="1"></p><svg xlink:href="q"></svg>"#;

    #[test]
    fn attributes_are_live_and_keep_their_identity() {
        assert_eq!(
            told(
                PAGE,
                r#"p.attributes === map, map[0] === p.getAttributeNode("id"), map[0] === map.id,
                (map.id.value = "z", p.id), (map.id.nodeValue = "y", p.id),
                (p.setAttribute("title", "t"), map.length), map.title.value,
                (() => { const held = map.title; p.title = "u"; p.removeAttribute("title");
                    p.setAttribute("title", "v");
                    return [held.value, held.ownerElement, held === map.title]; })(),
                (() => { p.hidden = true; const held = map.hidden; p.hidden = false;
                    return held.ownerElement; })(),
                document.evaluate("//p/@id", document, null, 9, null).singleNodeValue === map.id"#,
            ),
            "true|true|true|z|y|4|t|u,,false|null|true"
        );
    }

    #[test]
    fn a_map_lists_indices_then_names_and_cannot_be_written() {
        assert_eq!(
            told(
                PAGE,
                r#"Object.keys(map), Object.getOwnPropertyNames(map), "id" in map, "zz" in map,
                Object.hasOwn(map, "length"), Object.getOwnPropertyDescriptor(map, "id").enumerable,
                [...map].map(attr => attr.name), (map[0] = 5, map[0].name),
                fails(() => { "use strict"; map[0] = 5; }),
                (p.setAttribute("item", "x"), typeof map.item), (map.note = 2, p.attributes.note),
                fails(() => new Attr()), fails(() => NamedNodeMap.prototype.length)"#,
            ),
            "0,1,2|0,1,2,id,class,data-x|true|false|false|false|id,class,data-x|id|TypeError|function|2|TypeError|TypeError"
        );
    }

    #[test]
    fn attributes_move_only_once_they_are_free() {
        assert_eq!(
            told(
                PAGE,
                r#"(() => { const one = document.createAttribute("LANG"), two = one.cloneNode();
                    one.value = "en"; two.value = "fr";
                    return [map.setNamedItem(one), p.getAttribute("lang"), map.setNamedItem(two) === one,
                        one.ownerElement, one.value, p.getAttribute("lang")]; })(),
                fails(() => document.body.setAttributeNode(map.id)),
                fails(() => map.setNamedItem({})), fails(() => map.removeNamedItem("nope")),
                map.removeNamedItem("LANG").value, p.hasAttribute("lang"),
                fails(() => p.removeAttributeNode(document.createAttribute("id")))"#,
            ),
            ",en,true,,en,fr|InUseAttributeError|TypeError|NotFoundError|fr|false|NotFoundError"
        );
    }

    #[test]
    fn attributes_are_nodes_with_a_namespace() {
        assert_eq!(
            told(
                PAGE,
                r#"(() => { const other = document.implementation.createHTMLDocument(""), it = other.body;
                    it.id = "x"; return it.attributes.id.ownerDocument === other; })(),
                map.id instanceof Node, map.id.nodeType, map.id.parentNode, map.id.childNodes.length,
                map.id.compareDocumentPosition(map.class), map.id.compareDocumentPosition(p),
                p.compareDocumentPosition(map.id), fails(() => map.id.appendChild(p)),
                fails(() => p.appendChild(map.id)),
                (() => { const link = document.querySelector("svg").attributes[0];
                    return [link.name, link.prefix, link.localName, link.namespaceURI]; })(),
                document.querySelector("svg").getAttributeNS(null, "href"),
                document.querySelector("svg").getAttributeNS("http://www.w3.org/1999/xlink", "href"),
                fails(() => document.createAttributeNS(null, "a:b"))"#,
            ),
            "true|true|2|null|0|36|10|20|HierarchyRequestError|HierarchyRequestError|xlink:href,xlink,href,http://www.w3.org/1999/xlink|null|q|NamespaceError"
        );
    }
}
