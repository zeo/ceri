// the parts of the html element interfaces that answer for the tree around an element, or for
// numbers, keywords and element references an attribute holds

use super::interfaces::{Access, Kind, input_type};
use super::*;

const LARGEST: u32 = i32::MAX as u32;

#[derive(Default)]
pub(super) struct HtmlDom {
    // what an output resets to once a script has set its value
    output_defaults: HashMap<NodeId, String>,
    // the elements a script set on a property such as popoverTargetElement, which hold while
    // the attribute stays the empty string that setting them left
    references: HashMap<(NodeId, &'static str), Vec<NodeId>>,
    // scripts made by createElement, which count as async until a script says otherwise
    async_scripts: HashSet<NodeId>,
}

impl HtmlDom {
    pub(super) fn forget(&mut self, gone: impl Fn(NodeId) -> bool) {
        self.output_defaults.retain(|&node, _| !gone(node));
        self.references.retain(|&(node, _), named| {
            named.retain(|&named| !gone(named));
            !gone(node) && !named.is_empty()
        });
        self.async_scripts.retain(|&node| !gone(node));
    }
}

// the integer an attribute's value starts with, past white space
fn leading_integer(value: &str) -> Option<i64> {
    let value = value.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (sign, digits) = match value.strip_prefix('-') {
        Some(digits) => (-1, digits),
        None => (1, value.strip_prefix('+').unwrap_or(value)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    (end > 0).then(|| sign * digits[..end].parse::<i64>().unwrap_or(i64::MAX))
}

fn named(document: &crate::dom::Document, node: NodeId, names: &[&str]) -> bool {
    document
        .element(node)
        .is_some_and(|element| names.contains(&element.name.as_str()))
}

fn children_named(
    document: &crate::dom::Document,
    parent: NodeId,
    names: &'static [&'static str],
) -> impl Iterator<Item = NodeId> {
    document
        .element_children(parent)
        .filter(move |&child| named(document, child, names))
}

// a table's rows with those of its heads first and those of its feet last, or a section's
fn table_rows(document: &crate::dom::Document, owner: NodeId) -> Vec<NodeId> {
    if !named(document, owner, &["table"]) {
        return children_named(document, owner, &["tr"]).collect();
    }
    let mut rows = Vec::new();
    for names in [&["thead"][..], &["tbody", "tr"], &["tfoot"]] {
        for child in children_named(document, owner, names) {
            if named(document, child, &["tr"]) {
                rows.push(child);
            } else {
                rows.extend(children_named(document, child, &["tr"]));
            }
        }
    }
    rows
}

// the elements of the collection a table, section or row answers a member with
pub(super) fn table_collection(
    document: &crate::dom::Document,
    owner: NodeId,
    member: &str,
) -> Vec<NodeId> {
    match member {
        "rows" => table_rows(document, owner),
        "tBodies" => children_named(document, owner, &["tbody"]).collect(),
        _ => children_named(document, owner, &["td", "th"]).collect(),
    }
}

fn position(nodes: &[NodeId], node: NodeId) -> Value {
    Value::Number(
        nodes
            .iter()
            .position(|&candidate| candidate == node)
            .map_or(-1.0, |index| index as f64),
    )
}

fn find_in_tree(document: &crate::dom::Document, from: NodeId, id: &str) -> Option<NodeId> {
    let root = document.tree_root(from);
    document
        .descendants(root)
        .find(|&node| !id.is_empty() && document.attribute(node, "id") == Some(id))
}

impl ScriptRuntime {
    pub(super) fn note_created(&mut self, node: NodeId) {
        let is_script = self
            .document
            .borrow()
            .element(node)
            .is_some_and(|element| element.name == "script");
        if is_script {
            self.html_dom.async_scripts.insert(node);
        }
    }

    fn attribute_number(&self, node: NodeId, name: &str) -> Option<f64> {
        self.document
            .borrow()
            .attribute(node, name)
            .and_then(|value| value.trim().parse::<f64>().ok())
            .filter(|value| value.is_finite())
    }

    fn progress_max(&self, node: NodeId) -> f64 {
        self.attribute_number(node, "max")
            .filter(|&max| max > 0.0)
            .unwrap_or(1.0)
    }

    // a number of a meter, held to the bounds the others set
    fn meter_number(&self, node: NodeId, name: &str) -> f64 {
        let read = |name: &str| self.attribute_number(node, name);
        let min = read("min").unwrap_or(0.0);
        let max = read("max").unwrap_or(1.0).max(min);
        let low = read("low").unwrap_or(min).clamp(min, max);
        match name {
            "min" => min,
            "max" => max,
            "low" => low,
            "high" => read("high").unwrap_or(max).clamp(low, max),
            "optimum" => read("optimum")
                .unwrap_or(min + (max - min) / 2.0)
                .clamp(min, max),
            _ => read("value").unwrap_or(0.0).clamp(min, max),
        }
    }

    // where an index points among as many places, with -1 for the last
    fn place(&mut self, index: i32, places: usize) -> Result<usize, ScriptError> {
        let at = if index == -1 {
            places.checked_sub(1)
        } else {
            usize::try_from(index).ok().filter(|&index| index < places)
        };
        at.ok_or_else(|| {
            self.throw_value(dom_exception(
                "IndexSizeError",
                &format!("The index provided ({index}) is outside the range of the collection."),
            ))
        })
    }

    fn insert_new(
        &mut self,
        parent: NodeId,
        name: &str,
        before: Option<NodeId>,
    ) -> Result<NodeId, ScriptError> {
        let node = self.document.borrow_mut().create_element(name);
        self.insert_node(parent, node, before)?;
        Ok(node)
    }

    fn insert_row(&mut self, owner: NodeId, index: i32) -> Result<NodeId, ScriptError> {
        let rows = table_rows(&self.document.borrow(), owner);
        let at = self.place(index, rows.len() + 1)?;
        let before = rows.get(at).copied();
        if !named(&self.document.borrow(), owner, &["table"]) {
            return self.insert_new(owner, "tr", before);
        }
        let beside = before.or(rows.last().copied());
        let parent = beside.and_then(|row| self.document.borrow().parent(row));
        let last_body = children_named(&self.document.borrow(), owner, &["tbody"]).last();
        let parent = match parent.or(last_body) {
            Some(parent) => parent,
            None => self.insert_new(owner, "tbody", None)?,
        };
        self.insert_new(parent, "tr", before)
    }

    fn table_part(
        &mut self,
        table: NodeId,
        name: &str,
        access: Access,
        given: &Value,
    ) -> Result<Value, ScriptError> {
        let part: &'static [&'static str] = match name {
            "caption" | "createCaption" | "deleteCaption" => &["caption"],
            "tHead" | "createTHead" | "deleteTHead" => &["thead"],
            _ => &["tfoot"],
        };
        let existing = children_named(&self.document.borrow(), table, part).next();
        let creates = name.starts_with("create");
        if let Some(existing) = existing
            && (creates || access == Access::Get)
        {
            return Ok(self.node_value(existing));
        }
        if access == Access::Get {
            return Ok(Value::Null);
        }
        let replacement = match given.resolve() {
            _ if access == Access::Call => None,
            Value::Null | Value::Undefined => None,
            Value::Element(given) if named(&self.document.borrow(), given.id, part) => {
                Some(given.id)
            }
            Value::Element(given)
                if part != ["caption"]
                    && named(
                        &self.document.borrow(),
                        given.id,
                        &["thead", "tbody", "tfoot"],
                    ) =>
            {
                return Err(self.throw_value(dom_exception(
                    "HierarchyRequestError",
                    &format!("Not a {} element.", part[0]),
                )));
            }
            _ => {
                return Err(self.type_error(format!(
                    "Failed to set the '{name}' property on 'HTMLTableElement': Failed to convert value to an element of its type."
                )));
            }
        };
        if replacement.is_some() && replacement == existing {
            return Ok(Value::Undefined);
        }
        if let Some(existing) = existing {
            self.remove_node(existing)?;
        }
        if !creates && replacement.is_none() {
            return Ok(Value::Undefined);
        }
        let before = {
            let document = self.document.borrow();
            match part[0] {
                "caption" => document.children(table).first().copied(),
                "thead" => document
                    .element_children(table)
                    .find(|&child| !named(&document, child, &["caption", "colgroup"])),
                _ => None,
            }
        };
        match replacement {
            Some(node) => {
                self.insert_node(table, node, before)?;
                Ok(Value::Undefined)
            }
            None => {
                let node = self.insert_new(table, part[0], before)?;
                Ok(self.node_value(node))
            }
        }
    }

    // the control a label names, by its for attribute or as the first one inside it
    fn labeled_control(&self, label: NodeId) -> Option<NodeId> {
        let document = self.document.borrow();
        match document.attribute(label, "for") {
            Some(id) => find_in_tree(&document, label, id)
                .filter(|&control| self.is_labelable(&document, control)),
            None => document
                .descendants(label)
                .find(|&node| self.is_labelable(&document, node)),
        }
    }

    pub(super) fn is_labelable(&self, document: &crate::dom::Document, node: NodeId) -> bool {
        document
            .element(node)
            .is_some_and(|element| match element.name.as_str() {
                "button" | "meter" | "output" | "progress" | "select" | "textarea" => true,
                "input" => input_type(element.attr("type")) != "hidden",
                _ => false,
            })
            || self.is_form_associated(node)
    }

    // the elements a reference attribute stands for, None while it is absent
    fn referenced(&self, node: NodeId, attribute: &'static str) -> Option<Vec<NodeId>> {
        let document = self.document.borrow();
        let value = document.attribute(node, attribute)?;
        let set = self.html_dom.references.get(&(node, attribute));
        let Some(set) = set.filter(|_| value.is_empty()) else {
            return Some(
                value
                    .split_ascii_whitespace()
                    .filter_map(|id| find_in_tree(&document, node, id))
                    .collect(),
            );
        };
        // an element counts only from its own tree or one inside a shadow of that tree
        let mut root = document.tree_root(node);
        let mut roots = vec![root];
        while let Some((host, _)) = document.shadow_host(root) {
            root = document.tree_root(host);
            roots.push(root);
        }
        Some(
            set.iter()
                .copied()
                .filter(|&named| roots.contains(&document.tree_root(named)))
                .collect(),
        )
    }

    pub(super) fn referenced_element(
        &self,
        node: NodeId,
        attribute: &'static str,
    ) -> Option<NodeId> {
        self.referenced(node, attribute)?.first().copied()
    }

    fn set_references(
        &mut self,
        handle: &ElementHandle,
        attribute: &'static str,
        value: Value,
        list: bool,
    ) -> Result<(), ScriptError> {
        let key = (handle.id, attribute);
        if matches!(value, Value::Null | Value::Undefined) {
            self.html_dom.references.remove(&key);
            self.remove_element_attribute(handle, attribute);
            return Ok(());
        }
        let values = if list {
            self.iterate_to_vec(value)?
        } else {
            vec![value]
        };
        let mut nodes = Vec::with_capacity(values.len());
        for value in values {
            match value.resolve() {
                Value::Element(given) if self.document.borrow().element(given.id).is_some() => {
                    nodes.push(given.id);
                }
                _ => return Err(self.type_error("Failed to convert value to 'Element'.")),
            }
        }
        self.set_element_attribute(handle, attribute, String::new());
        self.html_dom.references.insert(key, nodes);
        Ok(())
    }

    pub(super) fn reset_output(&mut self, node: NodeId) -> Result<(), ScriptError> {
        if let Some(text) = self.html_dom.output_defaults.remove(&node) {
            self.replace_element_text_content_at(node, text)?;
        }
        Ok(())
    }

    fn attribute_node(&self, node: NodeId, name: &str) -> Value {
        let value = self
            .document
            .borrow()
            .attribute(node, name)
            .map(str::to_string);
        value.map_or(Value::Null, |value| {
            self.attr_object(name, &value, self.node_value(node))
        })
    }

    // the name an attribute method was given, which html elements hold in lowercase
    fn attribute_name(&mut self, name: &str, arguments: &[Value]) -> Result<String, ScriptError> {
        let index = usize::from(name.ends_with("NS"));
        let asked = arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let mut asked = self.coerce_string(asked)?;
        if index == 0 {
            asked.make_ascii_lowercase();
        }
        Ok(asked)
    }

    fn set_or_remove_attribute_node(
        &mut self,
        handle: &ElementHandle,
        attr: Value,
        removes: bool,
    ) -> Result<Value, ScriptError> {
        if !matches!(attr, Value::Object(_))
            || !matches!(self.get_property(&attr, "nodeType")?, Value::Number(2.0))
        {
            return Err(self.type_error("parameter 1 is not of type 'Attr'."));
        }
        let name = self.get_property(&attr, "name")?;
        let name = self.coerce_string(name)?;
        let owner = match self.get_property(&attr, "ownerElement")?.resolve() {
            Value::Element(owner) => Some(owner.id),
            _ => None,
        };
        let old = self.attribute_node(handle.id, &name);
        if removes {
            if owner != Some(handle.id) || matches!(old, Value::Null) {
                return Err(self.throw_value(dom_exception(
                    "NotFoundError",
                    "The node provided is owned by another element.",
                )));
            }
            self.remove_element_attribute(handle, &name);
            self.set_property(&attr, "ownerElement", Value::Null, true)?;
            return Ok(attr);
        }
        if owner.is_some_and(|owner| owner != handle.id) {
            return Err(self.throw_value(dom_exception(
                "InUseAttributeError",
                "The node provided is an attribute node that is already an attribute of another Element; attribute nodes must be explicitly cloned.",
            )));
        }
        let value = self.get_property(&attr, "value")?;
        let value = self.coerce_string(value)?;
        self.set_element_attribute(handle, &name, value);
        let owner = self.node_value(handle.id);
        self.set_property(&attr, "ownerElement", owner, true)?;
        Ok(old)
    }

    // the members whose kind reads and writes an attribute by a rule of its own
    pub(super) fn reflected_member(
        &mut self,
        kind: Kind,
        handle: &ElementHandle,
        access: Access,
        first: Value,
    ) -> Result<Value, ScriptError> {
        let node = handle.id;
        let read = |attribute: &str| {
            self.document
                .borrow()
                .attribute(node, attribute)
                .map(str::to_string)
        };
        if access == Access::Get {
            return Ok(match kind {
                Kind::Count(attribute, default, min, max) => {
                    let count = read(attribute)
                        .and_then(|value| leading_integer(&value))
                        .and_then(|count| u32::try_from(count).ok())
                        .filter(|&count| max < LARGEST || count <= max)
                        .map_or(default, |count| count.clamp(min, max));
                    Value::Number(f64::from(count))
                }
                Kind::Integer(attribute, default) => {
                    let number = read(attribute)
                        .and_then(|value| leading_integer(&value))
                        .and_then(|number| i32::try_from(number).ok());
                    Value::Number(f64::from(number.unwrap_or(default)))
                }
                Kind::Enumerated(attribute, keywords, missing, invalid) => {
                    let known = read(attribute).map_or(missing, |value| {
                        keywords
                            .iter()
                            .find(|keyword| value.eq_ignore_ascii_case(keyword))
                            .copied()
                            .unwrap_or(invalid)
                    });
                    Value::String(known.into())
                }
                Kind::Reference(attribute) => self
                    .referenced_element(node, attribute)
                    .map_or(Value::Null, |named| self.node_value(named)),
                Kind::References(attribute) => match self.referenced(node, attribute) {
                    Some(nodes) => {
                        Self::new_array(nodes.into_iter().map(|n| self.node_value(n)).collect())
                    }
                    None => Value::Null,
                },
                _ => unreachable!("only the kinds that reflect by a rule come here"),
            });
        }
        let (attribute, value) = match kind {
            Kind::Count(attribute, default, ..) => {
                let count = self.coerce_uint32(first)?;
                let count = if count > LARGEST { default } else { count };
                (attribute, count.to_string())
            }
            Kind::Integer(attribute, _) => {
                let number = operations::to_int32_number(self.coerce_number(first)?);
                (attribute, number.to_string())
            }
            Kind::Enumerated(attribute, ..) => (attribute, self.coerce_string(first)?),
            Kind::Reference(attribute) | Kind::References(attribute) => {
                let list = matches!(kind, Kind::References(_));
                self.set_references(handle, attribute, first, list)?;
                return Ok(Value::Undefined);
            }
            _ => unreachable!("only the kinds that reflect by a rule come here"),
        };
        self.set_element_attribute(handle, attribute, value);
        Ok(Value::Undefined)
    }

    pub(super) fn html_member(
        &mut self,
        name: &'static str,
        handle: &ElementHandle,
        access: Access,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let node = handle.id;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        if access == Access::Set {
            self.set_html_member(name, handle, first)?;
            return Ok(Value::Undefined);
        }
        let is = |names: &[&str]| self.element_named_one_of(handle, names);
        Ok(match name {
            "rows" | "tBodies" | "cells" => {
                Value::NodeList(NodeListData::live(LiveQuery::Table(node, name)))
            }
            "areas" => Value::NodeList(NodeListData::live(LiveQuery::TagName(node, "area".into()))),
            "insertRow" | "insertCell" => {
                let index = match first {
                    Value::Undefined => -1,
                    index => operations::to_int32_number(self.coerce_number(index)?),
                };
                let made = if name == "insertRow" {
                    self.insert_row(node, index)?
                } else {
                    let cells = table_collection(&self.document.borrow(), node, "cells");
                    let at = self.place(index, cells.len() + 1)?;
                    self.insert_new(node, "td", cells.get(at).copied())?
                };
                self.node_value(made)
            }
            "deleteRow" | "deleteCell" => {
                if arguments.is_empty() {
                    return Err(self.type_error("1 argument required, but only 0 present."));
                }
                let index = operations::to_int32_number(self.coerce_number(first)?);
                let member = if name == "deleteRow" { "rows" } else { "cells" };
                let nodes = table_collection(&self.document.borrow(), node, member);
                if index != -1 || !nodes.is_empty() {
                    let at = self.place(index, nodes.len())?;
                    self.remove_node(nodes[at])?;
                }
                Value::Undefined
            }
            "createTBody" => {
                let before = {
                    let document = self.document.borrow();
                    children_named(&document, node, &["tbody"])
                        .last()
                        .and_then(|body| document.sibling(body, true))
                };
                let body = self.insert_new(node, "tbody", before)?;
                self.node_value(body)
            }
            "caption" | "tHead" | "tFoot" | "createCaption" | "createTHead" | "createTFoot"
            | "deleteCaption" | "deleteTHead" | "deleteTFoot" => {
                self.table_part(node, name, access, &first)?
            }
            "rowIndex" | "sectionRowIndex" | "cellIndex" => {
                let document = self.document.borrow();
                let parent = document.parent(node);
                let within = |names| parent.filter(|&parent| named(&document, parent, names));
                const SECTIONS: &[&str] = &["tbody", "thead", "tfoot"];
                let (owner, member) = match name {
                    "cellIndex" => (within(&["tr"]), "cells"),
                    "sectionRowIndex" => (within(SECTIONS).or(within(&["table"])), "rows"),
                    _ => {
                        let above = within(SECTIONS)
                            .and_then(|section| document.parent(section))
                            .filter(|&table| named(&document, table, &["table"]));
                        (within(&["table"]).or(above), "rows")
                    }
                };
                owner.map_or(Value::Number(-1.0), |owner| {
                    position(&table_collection(&document, owner, member), node)
                })
            }
            "prefix" => Value::Null,
            "position" => {
                let max = self.progress_max(node);
                let value = self.attribute_number(node, "value");
                Value::Number(value.map_or(-1.0, |value| value.clamp(0.0, max) / max))
            }
            "value" | "defaultValue" if is(&["output"]) => {
                let set = self.html_dom.output_defaults.get(&node);
                Value::String(match set.filter(|_| name == "defaultValue") {
                    Some(set) => set.as_str().into(),
                    None => self.document.borrow().text_content(node).into(),
                })
            }
            "max" if is(&["progress"]) => Value::Number(self.progress_max(node)),
            "value" if is(&["progress"]) => {
                let value = self.attribute_number(node, "value").unwrap_or(0.0);
                Value::Number(value.clamp(0.0, self.progress_max(node)))
            }
            "value" | "min" | "max" | "low" | "high" | "optimum" => {
                Value::Number(self.meter_number(node, name))
            }
            "htmlFor" => TokenAttr::For.list_value(handle.clone()),
            "sizes" => TokenAttr::Sizes.list_value(handle.clone()),
            "control" => self.optional_node(self.labeled_control(node)),
            "form" => {
                // a label answers for its control and a legend for its fieldset
                let owner = if is(&["label"]) {
                    self.labeled_control(node)
                } else {
                    let document = self.document.borrow();
                    document
                        .parent(node)
                        .filter(|&parent| named(&document, parent, &["fieldset"]))
                };
                self.optional_node(owner.and_then(|owner| self.form_of(owner)))
            }
            "list" => {
                let document = self.document.borrow();
                let list = document
                    .attribute(node, "list")
                    .filter(|_| {
                        !matches!(
                            input_type(document.attribute(node, "type")),
                            "hidden"
                                | "password"
                                | "checkbox"
                                | "radio"
                                | "file"
                                | "submit"
                                | "image"
                                | "reset"
                                | "button"
                        )
                    })
                    .and_then(|id| find_in_tree(&document, node, id))
                    .filter(|&list| named(&document, list, &["datalist"]));
                self.optional_node(list)
            }
            "action" | "formAction" => {
                let value = self
                    .document
                    .borrow()
                    .attribute(node, &name.to_ascii_lowercase())
                    .unwrap_or_default()
                    .to_string();
                // an empty action submits to the document itself, whatever its base
                Value::String(if value.is_empty() {
                    self.location.borrow().to_string().into()
                } else {
                    self.resolve_document_url(&value)
                        .map_or(value, |url| url.to_string())
                        .into()
                })
            }
            "async" => Value::Bool(
                self.html_dom.async_scripts.contains(&node)
                    || self.document.borrow().attribute(node, "async").is_some(),
            ),
            "x" | "y" => {
                let rect = self
                    .element_geometry(node, "getBoundingClientRect")?
                    .unwrap_or(Value::Undefined);
                let at = self.get_property(&rect, name)?;
                let at = self.coerce_number(at)?;
                let (x, y) = self.document_scroll_offset();
                Value::Number((at + f64::from(if name == "x" { x } else { y })).round())
            }
            "namedItem" => {
                let asked = self.coerce_string(first)?;
                let options = self.options_of(node);
                let document = self.document.borrow();
                self.optional_node(options.into_iter().find(|&option| {
                    !asked.is_empty()
                        && ["id", "name"]
                            .iter()
                            .any(|name| document.attribute(option, name) == Some(&asked))
                }))
            }
            "autocapitalize" => {
                let document = self.document.borrow();
                let value = document.attribute(node, name).map(str::to_ascii_lowercase);
                Value::String(
                    match value.as_deref() {
                        None | Some("") => "",
                        Some("none" | "off") => "none",
                        Some("words") => "words",
                        Some("characters") => "characters",
                        Some(_) => "sentences",
                    }
                    .into(),
                )
            }
            "autocorrect" => Value::Bool(
                !self
                    .document
                    .borrow()
                    .attribute(node, name)
                    .is_some_and(|value| value.eq_ignore_ascii_case("off")),
            ),
            "writingSuggestions" => {
                let document = self.document.borrow();
                let off = std::iter::once(node)
                    .chain(document.ancestors(node))
                    .find_map(|node| document.attribute(node, "writingsuggestions"))
                    .is_some_and(|value| value.eq_ignore_ascii_case("false"));
                Value::String(if off { "false" } else { "true" }.into())
            }
            "moveBefore" => {
                let moved = self.node_argument(arguments, 0, name)?;
                let before = match arguments.get(1) {
                    None => {
                        return Err(self.type_error("2 arguments required, but only 1 present."));
                    }
                    Some(Value::Null | Value::Undefined) => None,
                    Some(_) => Some(self.node_argument(arguments, 1, name)?),
                };
                let movable = {
                    let document = self.document.borrow();
                    document.parent(moved).is_some()
                        && document.tree_root(moved) == document.tree_root(node)
                };
                if !movable {
                    return Err(self.throw_value(dom_exception(
                        "HierarchyRequestError",
                        "State-preserving atomic move cannot be performed on nodes participating in an invalid hierarchy.",
                    )));
                }
                self.insert_node(node, moved, before)?;
                Value::Undefined
            }
            "createAttribute" | "createAttributeNS" => {
                let asked = self.attribute_name(name, arguments)?;
                if !valid_element_local_name(&asked) {
                    return Err(self.throw_value(dom_exception(
                        "InvalidCharacterError",
                        &format!(
                            "The localName provided ('{asked}') contains an invalid character."
                        ),
                    )));
                }
                self.attr_object(&asked, "", Value::Null)
            }
            "getAttributeNode" | "getAttributeNodeNS" => {
                let asked = self.attribute_name(name, arguments)?;
                self.attribute_node(node, &asked)
            }
            _ => self.set_or_remove_attribute_node(handle, first, name == "removeAttributeNode")?,
        })
    }

    fn set_html_member(
        &mut self,
        name: &'static str,
        handle: &ElementHandle,
        value: Value,
    ) -> Result<(), ScriptError> {
        let node = handle.id;
        match name {
            "caption" | "tHead" | "tFoot" => {
                self.table_part(node, name, Access::Set, &value)?;
            }
            "value" | "defaultValue" if self.element_named_one_of(handle, &["output"]) => {
                let value = self.coerce_string(value)?;
                if name == "value" {
                    let text = self.document.borrow().text_content(node);
                    self.html_dom.output_defaults.entry(node).or_insert(text);
                } else if let Some(set) = self.html_dom.output_defaults.get_mut(&node) {
                    *set = value;
                    return Ok(());
                }
                self.replace_element_text_content_at(node, value)?;
            }
            "value" | "min" | "max" | "low" | "high" | "optimum" => {
                let number = self.coerce_number(value)?;
                if !number.is_finite() {
                    return Err(self.type_error(format!(
                        "Failed to set the '{name}' property: The provided double value is non-finite."
                    )));
                }
                if name != "max"
                    || number > 0.0
                    || !self.element_named_one_of(handle, &["progress"])
                {
                    let number = operations::number_to_string(number);
                    self.set_element_attribute(handle, name, number);
                }
            }
            "async" => {
                self.html_dom.async_scripts.remove(&node);
                if value.truthy() {
                    self.set_element_attribute(handle, name, String::new());
                } else {
                    self.remove_element_attribute(handle, name);
                }
            }
            "autocorrect" => {
                let value = if value.truthy() { "on" } else { "off" };
                self.set_element_attribute(handle, name, value.to_string());
            }
            _ => {
                let value = self.coerce_string(value)?;
                let attribute = match name {
                    "htmlFor" => "for".to_string(),
                    _ => name.to_ascii_lowercase(),
                };
                self.set_element_attribute(handle, &attribute, value);
            }
        }
        Ok(())
    }

    // the form a control, fieldset, object, output or custom element belongs to
    pub(super) fn form_of(&self, node: NodeId) -> Option<NodeId> {
        let document = self.document.borrow();
        document.form_owner(node).or_else(|| {
            let listed = named(&document, node, &["fieldset", "object", "output"]);
            (listed || self.is_form_associated(node))
                .then(|| self.listed_form_owner(node))
                .flatten()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(body: &str, script: &str) -> String {
        let page = format!("<html><body>{body}<p id=seen></p></body></html>");
        let document = crate::dom::Document::parse(&page).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        let script = format!(
            r#"const $ = id => document.getElementById(id);
            const fails = run => {{ try {{ run(); return "none"; }} catch (error) {{ return error.name; }} }};
            $("seen").textContent = [{script}].map(String).join("|");"#
        );
        runtime.execute(&script).expect("script should run");
        let status = document.borrow().find_element_by_id("seen").unwrap();
        let document = document.borrow();
        document.element_text_content(status).unwrap_or_default()
    }

    #[test]
    fn a_table_lists_and_edits_its_rows_and_cells() {
        assert_eq!(
            seen(
                "<table id=t><thead><tr><th scope=ROW>h</thead><tbody><tr><td colspan=3>1<td \
                 rowspan=0>2<tr><td colspan=2000>3</tbody><tfoot><tr><td>f</tfoot></table>",
                r#"
                $("t").rows.length, $("t").rows[1].rowIndex, $("t").rows[2].sectionRowIndex,
                $("t").rows[1].cells[1].cellIndex, $("t").rows[1].cells[0].colSpan,
                $("t").rows[1].cells[1].rowSpan, $("t").rows[2].cells[0].colSpan,
                $("t").rows[0].cells[0].scope, document.createElement("td").cellIndex,
                $("t").insertRow().parentNode.localName, $("t").insertRow(0).parentNode.localName,
                fails(() => $("t").insertRow(99)), $("t").rows[0].insertCell(0).cellIndex,
                $("t").rows.length, $("t").deleteRow(-1), $("t").deleteRow(0), $("t").rows.length,
                $("t").deleteTHead(), $("t").tHead, $("t").createTBody() === $("t").tBodies[1],
                $("t").createTHead().nextSibling.localName, $("t").createCaption() === $("t").firstChild,
                fails(() => $("t").tFoot = document.createElement("thead")),
                fails(() => $("t").tFoot = document.createElement("div"))
                "#,
            ),
            "4|1|1|1|3|0|1000|row|-1|tfoot|thead|IndexSizeError|0|6|undefined|undefined|4|\
             undefined|null|true|tbody|true|HierarchyRequestError|TypeError"
        );
    }

    #[test]
    fn form_elements_answer_for_their_forms_labels_and_numbers() {
        assert_eq!(
            seen(
                "<form id=f autocomplete=OFF><input id=i list=dl formmethod=weird type=text>\
                 <output id=o for='a b'>def</output><fieldset><legend id=lg>L</legend></fieldset>\
                 </form><datalist id=dl></datalist><label id=l for=i>x</label><label id=l2><b>\
                 <input id=inn></b></label><meter id=m min=2 max=10 value=50 low=1 high=20></meter>\
                 <progress id=p value=3 max=6></progress><progress id=p2></progress>",
                r#"
                $("f").autocomplete, $("i").list.id, $("i").formMethod, $("lg").form.id,
                $("l").control.id, $("l").form.id, $("l2").control.id, $("l2").form,
                $("o").htmlFor.length, $("o").value = "new", $("o").defaultValue, $("f").reset(),
                $("o").value, $("o").form.id, $("o").willValidate,
                $("m").value, $("m").low, $("m").high, $("m").optimum,
                fails(() => $("m").value = "x"), $("p").position, $("p2").position,
                $("p").max = -1, $("p").max
                "#,
            ),
            "off|dl|get|f|i|f|inn|null|2|new|def|undefined|def|f|false|10|2|10|6|TypeError|0.5|\
             -1|-1|6"
        );
    }

    #[test]
    fn attributes_that_name_elements_reflect_them() {
        assert_eq!(
            seen(
                "<div id=d aria-controls='x zz y'></div><i id=x></i><i id=y></i>\
                 <button id=b popovertarget=x>b</button>",
                r#"
                $("d").ariaControlsElements.map(e => e.id), $("b").popoverTargetElement.id,
                ($("d").ariaControlsElements = [$("y")], $("d").getAttribute("aria-controls")),
                $("d").ariaControlsElements.map(e => e.id),
                ($("d").setAttribute("aria-controls", "x"), $("d").ariaControlsElements[0].id),
                ($("d").ariaControlsElements = null, $("d").hasAttribute("aria-controls")),
                fails(() => $("b").popoverTargetElement = {})
                "#,
            ),
            "x,y|x||y|x|false|TypeError"
        );
    }

    #[test]
    fn attribute_nodes_move_between_elements_once_removed() {
        assert_eq!(
            seen(
                "<div id=d></div><b id=b></b><script id=s type=x></script>",
                r#"
                (globalThis.at = document.createAttribute("Foo"), at.name),
                (at.value = "v", $("d").setAttributeNode(at)), $("d").getAttribute("foo"),
                at.ownerElement.id, fails(() => $("b").setAttributeNode(at)),
                $("d").removeAttributeNode(at).name, $("d").hasAttribute("foo"),
                fails(() => $("d").removeAttributeNode(at)), $("d").getAttributeNode("ID").value,
                document.createElement("script").async, $("s").async,
                $("d").moveBefore($("b"), null), $("b").parentNode.id,
                fails(() => $("d").moveBefore($("d"), null))
                "#,
            ),
            "foo|null|v|d|InUseAttributeError|foo|false|NotFoundError|d|true|false|undefined|d|\
             HierarchyRequestError"
        );
    }
}
