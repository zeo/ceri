// the parts of the html element interfaces that answer for the tree around an element, or for
// numbers, keywords and element references an attribute holds

use super::interfaces::{Access, Kind, input_type};
use super::*;
use crate::dom::NodeKind;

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
    // the forms whose entries are being listed
    pub(super) listing: HashSet<NodeId>,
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

    // a script that code made runs once its file is here, whatever others wait for
    pub(super) fn runs_when_loaded(&self, node: NodeId) -> bool {
        self.async_scripts.contains(&node)
    }
}

// the integer an attribute's value starts with, past white space
pub(crate) fn leading_integer(value: &str) -> Option<i64> {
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
        if matches!(name, "name" | "publicId" | "systemId") {
            let part = match self.document.borrow().kind(node) {
                Some(NodeKind::Doctype(doctype)) => Some(match name {
                    "name" => doctype.name.clone(),
                    "publicId" => doctype.public.clone(),
                    _ => doctype.system.clone(),
                }),
                _ => None,
            };
            return match part {
                Some(part) => Ok(Value::String(part.into())),
                None => Err(self.type_error("Illegal invocation")),
            };
        }
        Ok(match name {
            "rows" | "tBodies" | "cells" => {
                Value::NodeList(self.kept_list(LiveQuery::Table(node, name)))
            }
            "toString" => self.get_property(&Value::Element(handle.clone()), "href")?,
            "getSelection" => Value::Selection(self.selection.clone()),
            "getAnimations" => {
                let subtree = plain_object([("subtree".to_string(), Value::Bool(true))]);
                self.animations_of(Some(node), Some(&subtree))?
            }
            "showPicker" => self.show_input_picker(node)?,
            "areas" => Value::NodeList(self.kept_list(LiveQuery::TagName(node, "area".into()))),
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
            "prefix" => self.with_xml(|view| {
                view.prefix(node)
                    .map_or(Value::Null, |prefix| Value::String(prefix.into()))
            }),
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
            "controlsList" => TokenAttr::ControlsList.list_value(handle.clone()),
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
                    self.node_address(node).into()
                } else {
                    self.resolve_node_url(node, &value)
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
                let old_parent = self.document.borrow().parent(moved);
                let result = self.document.borrow_mut().move_before(node, moved, before);
                let inserted = result.map_err(|error| self.dom_error(error))?;
                self.after_insert(node, moved, old_parent, &inserted)?;
                Value::Undefined
            }
            "options" => Value::NodeList(self.kept_list(LiveQuery::TagName(node, "option".into()))),
            "text" => Value::String(self.document.borrow().text_content(node).into()),
            // relics that do nothing in any browser
            "captureEvents" | "clear" | "releaseEvents" => Value::Undefined,
            // a page inside one of another site keeps to the storage it has there
            "hasStorageAccess" => {
                let first_party = matches!(self.top_window(), Value::Window);
                Value::Promise(self.promise_resolve(Value::Bool(first_party))?)
            }
            "requestStorageAccess" => Value::Promise(match self.top_window() {
                Value::Window => self.promise_resolve(Value::Undefined)?,
                _ => self.rejected_promise_value(dom_exception(
                    "NotAllowedError",
                    "requestStorageAccess: Permission denied.",
                )),
            }),
            "createAttribute" | "createAttributeNS" => self.create_attribute(name, arguments)?,
            _ => self.attribute_node_member(handle, name, arguments)?,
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
            "text" => {
                let text = self.coerce_string(value)?;
                self.replace_element_text_content_at(node, text)?;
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
pub(super) mod tests {
    use super::*;

    pub(in crate::script) fn seen(body: &str, script: &str) -> String {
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
    fn a_link_reads_as_its_address() {
        assert_eq!(
            seen(
                "<a id=a href='https://b.test/x?y#z'>l</a><map><area id=r href='https://b.test/q'></map>",
                r#"$("a"), $("a") + "!", `${$("r")}`, "." + document.createElement("a")"#,
            ),
            "https://b.test/x?y#z|https://b.test/x?y#z!|https://b.test/q|."
        );
    }

    #[test]
    fn a_shadow_root_finds_the_nodes_inside_it() {
        assert_eq!(
            seen(
                "<div id=h></div>",
                r#"(() => {
                    const root = $("h").attachShadow({ mode: "open" });
                    root.innerHTML = "<b>x</b>";
                    const moving = root.firstChild.animate([{ opacity: 0 }, { opacity: 1 }], 1000);
                    return [root.getAnimations()[0] === moving, $("h").getAnimations().length,
                        root.fullscreenElement, String(root.getSelection() === getSelection())];
                })()"#,
            ),
            "true,0,,true"
        );
    }

    #[test]
    fn an_input_shows_its_picker_only_for_a_person() {
        assert_eq!(
            seen(
                "<input id=i type=date><input id=d disabled><input id=r readonly>\
                 <input id=f type=file readonly>",
                r#"fails(() => $("i").showPicker()), fails(() => $("d").showPicker()),
                fails(() => $("r").showPicker()), fails(() => $("f").showPicker())"#,
            ),
            "NotAllowedError|InvalidStateError|InvalidStateError|NotAllowedError"
        );
    }

    #[test]
    fn script_kinds_window_bars_and_mouse_ends_are_told() {
        assert_eq!(
            seen(
                "<a id=a>l</a><i id=i></i>",
                r#"["module", "importmap", "Module"].map(HTMLScriptElement.supports),
                menubar, toolbar.visible, menubar instanceof BarProp,
                ...["mouseover", "mouseout"].map(kind => {
                    const event = new MouseEvent(kind, { relatedTarget: $("a") });
                    $("i").dispatchEvent(event);
                    return [event.fromElement.id, event.toElement.id];
                })"#,
            ),
            "true,true,false|[object BarProp]|true|true|a,i|i,a"
        );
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

    #[test]
    fn a_document_keeps_its_doctype_as_its_first_node() {
        assert_eq!(
            seen(
                "<div id=d></div>",
                r#"
                (globalThis.i = document.implementation, globalThis.h = i.createHTMLDocument("x")).doctype.nodeType,
                h.firstChild === h.doctype, h.childNodes.length, h.doctype instanceof Node, h.doctype.parentNode === h,
                h.doctype.name, h.doctype.publicId, h.doctype.nodeValue, h.doctype.nextSibling.nodeName,
                (globalThis.p = new DOMParser().parseFromString("<!DOCTYPE HTML PUBLIC '-//W3C//DTD HTML 4.01//EN' \"http://a/b\"><p>x", "text/html")).doctype.publicId,
                p.doctype.systemId, p.doctype.cloneNode().isEqualNode(p.doctype),
                new DOMParser().parseFromString("<p>x", "text/html").doctype,
                (globalThis.t = i.createDocumentType("a:b", "c", "d")).nodeName, t.parentNode, t.ownerDocument === document,
                i.createDocument(null, "r", t).firstChild === t, new XMLSerializer().serializeToString(t),
                (h.doctype.remove(), h.doctype), h.insertBefore(i.createDocumentType("q", "", ""), h.firstChild).name,
                fails(() => h.appendChild(i.createDocumentType("q", "", ""))), fails(() => $("d").appendChild(t)),
                fails(() => i.createDocument(null, "r", {}))
                "#,
            ),
            "10|true|2|true|true|html||null|HTML|-//W3C//DTD HTML 4.01//EN|http://a/b|true|null|a:b|null|true|true|<!DOCTYPE a:b PUBLIC \"c\" \"d\">|null|q|HierarchyRequestError|HierarchyRequestError|TypeError"
        );
    }

    #[test]
    fn a_document_holds_one_element_and_no_text() {
        assert_eq!(
            seen(
                "",
                r#"
                fails(() => document.appendChild(document.createElement("b"))),
                fails(() => document.appendChild(document.createTextNode("b"))),
                fails(() => document.insertBefore(document.createElement("b"), document.documentElement)),
                document.appendChild(document.createComment("c")).data,
                (globalThis.h = document.implementation.createHTMLDocument("")).replaceChild(h.createElement("x"), h.documentElement).nodeName,
                h.documentElement.localName, fails(() => h.replaceChild(h.createTextNode("x"), h.documentElement)),
                (h.documentElement.remove(), h.documentElement), h.appendChild(h.createElement("y")).localName
                "#,
            ),
            "HierarchyRequestError|HierarchyRequestError|HierarchyRequestError|c|HTML|x|HierarchyRequestError|null|y"
        );
    }

    #[test]
    fn calls_need_their_arguments_and_attributes_their_names() {
        assert_eq!(
            seen(
                "<div id=d></div><input id=i>",
                r#"
                fails(() => document.createElement()), fails(() => document.createTextNode()), fails(() => $("d").getAttribute()),
                fails(() => $("d").setAttribute("a")), fails(() => $("d").insertBefore(document.createElement("i"))),
                fails(() => $("d").contains()), fails(() => $("d").contains({})), $("d").contains(null),
                fails(() => $("i").setCustomValidity()), fails(() => $("d").setAttribute("", "x")),
                fails(() => $("d").setAttribute("a b", "x")), fails(() => $("d").setAttribute("a=b", "x")),
                ($("d").setAttribute("1", "x"), $("d").getAttribute("1")), fails(() => $("d").toggleAttribute("a/b")),
                fails(() => $("d").setAttributeNS(null, "x:y", "z")), ($("d").setAttributeNS("http://q", "x:y", "z"), $("d").getAttribute("x:y")),
                fails(() => document.createElementNS("http://x", ":b")), fails(() => document.createElement("a").insertAdjacentHTML("afterend", "x")),
                (globalThis.o = document.createElement("a"), o.outerHTML = "x", o.outerHTML), fails(() => new Range().setStart(document))
                "#,
            ),
            "TypeError|TypeError|TypeError|TypeError|TypeError|TypeError|TypeError|false|TypeError|InvalidCharacterError|InvalidCharacterError|InvalidCharacterError|x|InvalidCharacterError|NamespaceError|z|InvalidCharacterError|NoModificationAllowedError|<a></a>|TypeError"
        );
    }

    #[test]
    fn the_same_list_is_handed_out_while_it_is_held() {
        assert_eq!(
            seen(
                "<a class=\"x y\" name=n></a><form name=f><input name=r type=radio><input name=r type=radio></form>",
                r#"
                document.getElementsByTagName("a") === document.getElementsByTagName("a"),
                document.getElementsByClassName("x y") === document.getElementsByClassName("x y"),
                document.getElementsByName("n") === document.getElementsByName("n"),
                document.forms === document.forms, document.plugins === document.embeds,
                document.getElementsByTagName("a") === document.getElementsByTagName("b"),
                document.querySelectorAll("a") === document.querySelectorAll("a"),
                (globalThis.l = document.getElementsByTagNameNS("*", "a")).length, (document.body.append(document.createElement("a")), l.length),
                l instanceof HTMLCollection, NodeList.prototype[Symbol.iterator] === [].values, HTMLCollection.prototype[Symbol.iterator] === [].values,
                FileList.prototype[Symbol.iterator] === [].values, DOMTokenList.prototype[Symbol.iterator].name
                "#,
            ),
            "true|true|true|true|true|false|false|1|2|true|true|true|true|values"
        );
    }

    #[test]
    fn document_all_passes_as_undefined() {
        assert_eq!(
            seen(
                "<b id=q></b>",
                r#"
                typeof document.all, document.all == null, document.all === undefined, !document.all, document.all ? 1 : 2,
                document.all.length === document.getElementsByTagName("*").length, document.all[0].nodeName, document.all.q.id,
                document.all instanceof HTMLAllCollection, Object.prototype.toString.call(document.all), document.all ?? 5,
                (() => { let n = 0; for (let i = 0; i < 3000; i++) { if (document.all) n++; if (document.all == undefined) n += 2; if (undefined != document.all) n += 4; } return n })()
                "#,
            ),
            "undefined|true|false|true|2|true|HTML|q|true|[object HTMLAllCollection]|[object HTMLAllCollection]|6000"
        );
    }

    #[test]
    fn fields_take_null_numbers_and_files_as_the_idl_says() {
        assert_eq!(
            seen(
                "<input id=i value=q><input id=n type=number><input id=f type=file><textarea id=t></textarea><select id=s><option>a<option>b</select>",
                r#"
                ($("i").value = null, $("i").value), ($("i").value = undefined, $("i").value), ($("t").value = null, $("t").value),
                ($("t").value = "a\r\nb\rc", $("t").value.length),
                fails(() => $("n").valueAsNumber = Infinity), ($("n").valueAsNumber = "5", $("n").value), fails(() => $("i").valueAsNumber = 1),
                fails(() => $("i").maxLength = -1), ($("i").maxLength = "5", $("i").maxLength), fails(() => $("i").minLength = 6),
                fails(() => $("i").setRangeText("Y", 5, 1)), fails(() => $("i").setRangeText("Y", 0, 1, "zz")),
                (globalThis.d = new DataTransfer(), d.items.add(new File(["x"], "a.txt")), $("f").files = d.files, $("f").files.length), $("f").value,
                ($("f").files = null, $("f").files.length), fails(() => $("f").files = {}), [...$("f").files][0].name,
                ($("i").enterKeyHint = "zz", $("i").enterKeyHint), ($("i").enterKeyHint = "go", $("i").enterKeyHint), ($("s").selectedIndex = "1", $("s").value),
                new FormData(undefined).has("a"), fails(() => new FormData(null)), fails(() => new FormData().append("a")), fails(() => new FormData().append("a", "b", "c"))
                "#,
            ),
            "|undefined||5|TypeError|5|InvalidStateError|IndexSizeError|5|IndexSizeError|IndexSizeError|TypeError|1|C:\\fakepath\\a.txt|1|TypeError|a.txt||go|b|false|TypeError|TypeError|TypeError"
        );
    }

    #[test]
    fn the_body_can_be_set_and_the_domain_only_to_its_own() {
        assert_eq!(
            seen(
                "<b>x</b>",
                r#"
                fails(() => document.body = null), fails(() => document.body = document.createElement("div")), fails(() => document.domain = "example.com"),
                (globalThis.h = document.implementation.createHTMLDocument("")).hidden, h.visibilityState,
                (h.body = h.createElement("body"), h.documentElement.children.length), (h.body.append("z"), h.body.textContent)
                "#,
            ),
            "HierarchyRequestError|HierarchyRequestError|SecurityError|true|hidden|2|z"
        );
    }

    #[test]
    fn old_elements_and_mathml_have_interfaces_of_their_own() {
        assert_eq!(
            seen(
                "",
                r#"
                ["font", "marquee", "dir", "param", "center", "acronym", "tt", "nobr", "zzz"].map(n => document.createElement(n).constructor.name),
                (globalThis.f = document.createElement("font"), f.color = null, f.color = "red", f.size = 5, f.outerHTML),
                (globalThis.m = document.createElement("marquee")).scrollAmount, m.scrollDelay, m.loop, m.trueSpeed,
                document.createElementNS("http://www.w3.org/1998/Math/MathML", "mi") instanceof MathMLElement,
                (globalThis.d = document.implementation.createHTMLDocument(""), d.bgColor = "red", d.body.outerHTML), d.fgColor,
                new Document().nodeName, new Document() instanceof Document, Document.parseHTMLUnsafe("<p>x").body.innerHTML,
                "webkitFullscreenElement" in document, "webkitRequestFullscreen" in document.body, webkitURL === URL, WebKitCSSMatrix === DOMMatrix,
                Object.keys(Element.prototype[Symbol.unscopables]).sort(), navigator.doNotTrack
                "#,
            ),
            "HTMLFontElement,HTMLMarqueeElement,HTMLDirectoryElement,HTMLParamElement,HTMLElement,HTMLElement,HTMLElement,HTMLElement,HTMLUnknownElement|<font color=\"red\" size=\"5\"></font>|6|85|-1|false|true|<body bgcolor=\"red\"></body>||#document|true|<p>x</p>|true|true|true|true|after,append,before,prepend,remove,replaceChildren,replaceWith,slot|null"
        );
    }

    #[test]
    fn attributes_belong_to_the_prototype_and_not_to_the_object() {
        assert_eq!(
            seen(
                "<canvas id=c></canvas>",
                r#"
                Object.keys($("c").getContext("2d").measureText("a")), "actualBoundingBoxLeft" in TextMetrics.prototype, $("c").getContext("2d").measureText("a").width > 0,
                fails(() => TextMetrics.prototype.width), Object.keys(new MessageChannel()), new MessageChannel().port1 instanceof MessagePort,
                Object.keys(new IntersectionObserver(() => 0)), new IntersectionObserver(() => 0, { threshold: [1, 0] }).thresholds, new IntersectionObserver(() => 0, { rootMargin: "1px" }).rootMargin,
                new IntersectionObserver(() => 0).root, "takeRecords" in ResizeObserver.prototype, "timeRemaining" in IdleDeadline.prototype,
                Object.getOwnPropertyDescriptor(NodeList.prototype, Symbol.toStringTag).writable, Object.getOwnPropertyDescriptor(XMLHttpRequest.prototype, Symbol.toStringTag).writable
                "#,
            ),
            "|true|true|TypeError||true||0,1|1px 1px 1px 1px|null|false|true|false|false"
        );
    }

    #[test]
    fn the_window_keeps_its_own_members() {
        assert_eq!(
            seen(
                "",
                r#"
                (window.eval("var history = 5; document = 6; var top = 7; navigator = 8; localStorage = 9"), typeof history.pushState), typeof document.body, top === window, typeof navigator.userAgent,
                fails(() => { "use strict"; window.history = 5 }), (window.eval("var name = 5"), typeof name + name), (status = 3, typeof status), (innerWidth = 5, innerWidth),
                Object.getOwnPropertyDescriptor(window, "document").configurable, typeof Object.getOwnPropertyDescriptor(window, "onclick").set, typeof Object.getOwnPropertyDescriptor(window, "document").set,
                (Object.getOwnPropertyDescriptor(window, "onresize").set.call(window, fails), onresize === fails), typeof Object.getOwnPropertyDescriptor(location, "href").set,
                (navigator.userAgent = 5, navigator.userAgent.length > 20), (Object.defineProperty(window, "history", { value: 1 }), history)
                "#,
            ),
            "function|object|true|string|TypeError|string5|string|5|false|function|undefined|true|function|true|1"
        );
    }

    #[test]
    fn a_dropped_file_has_an_entry() {
        assert_eq!(
            seen(
                "",
                r#"
                (globalThis.t = new DataTransfer(), t.items.add(new File(["x"], "a.txt")), t.items.add("q", "text/plain"), globalThis.e = t.items[0].webkitGetAsEntry()).isFile,
                e.isDirectory, e.name, e.fullPath, Object.prototype.toString.call(e), t.items[1].webkitGetAsEntry(), fails(() => e.file()), typeof e.file
                "#,
            ),
            "true|false|a.txt|/a.txt|[object FileSystemFileEntry]|null|TypeError|function"
        );
    }

    #[test]
    fn iterators_are_disposed_of_by_returning() {
        assert_eq!(
            seen(
                "",
                r#"
                (globalThis.g = (function* () { try { yield 1 } finally { globalThis.over = true } })(), g.next(), g[Symbol.dispose]()),
                over, g.next().done, [].values()[Symbol.dispose](), Iterator.prototype[Symbol.dispose].name,
                (async function* () {})()[Symbol.asyncDispose]() instanceof Promise
                "#,
            ),
            "undefined|true|true|undefined|[Symbol.dispose]|true"
        );
    }

    #[test]
    fn a_node_iterator_goes_on_where_a_removed_node_stood() {
        assert_eq!(
            seen(
                "",
                r#"
                ...[["<svg><g>x</g></svg><a>y</a>", "g"], ["<p>q<b>x</b></p><a>y</a>", "b"], ["<p><b>x</b>z</p><a>y</a>", "b"], ["<b><i>x</i></b><a>y</a>", "i"], ["<i>a</i><b>x</b>", "b"]].map(([markup, gone]) => {
                const root = document.createElement("div"); root.innerHTML = markup;
                const walk = document.createNodeIterator(root), seen = []; let node;
                while (node = walk.nextNode()) { seen.push(node.nodeName); if (node.localName === gone) { node.remove(); seen.push("at " + walk.referenceNode.nodeName + walk.pointerBeforeReferenceNode) } }
                return seen.join() }),
                (() => { const root = document.createElement("div"); root.innerHTML = "<i></i><b></b><u></u>"; const walk = document.createNodeIterator(root); walk.nextNode(); walk.nextNode(); walk.previousNode();
                root.firstChild.remove(); return [walk.referenceNode.nodeName, walk.pointerBeforeReferenceNode, walk.nextNode().nodeName] })()
                "#,
            ),
            "DIV,svg,g,at svgfalse,A,#text|DIV,P,#text,B,at #textfalse,A,#text|DIV,P,B,at Pfalse,#text,A,#text|DIV,B,I,at Bfalse,A,#text|DIV,I,#text,B,at #textfalse|B,true,B"
        );
    }

    #[test]
    fn text_is_written_so_that_it_reads_as_text_again() {
        assert_eq!(
            seen(
                "<noscript id=n></noscript>",
                r#"
                (globalThis.d = new DOMParser().parseFromString("<body><noscript>&lt;/noscript>&lt;b></noscript><svg><style>&lt;a></style></svg><style>&lt;a></style>", "text/html")).body.innerHTML,
                (d.querySelector("noscript").innerHTML = "<i>x</i>", d.querySelector("noscript").firstChild.nodeName),
                ($("n").innerHTML = "<i>x</i>", $("n").firstChild.nodeName), ($("n").textContent = "<u>", $("n").outerHTML),
                (globalThis.t = document.createElement("template"), t.innerHTML = "<noscript><b></b></noscript>", t.content.firstChild.firstChild.nodeName)
                "#,
            ),
            "<noscript>&lt;/noscript&gt;&lt;b&gt;</noscript><svg><style>&lt;a&gt;</style></svg><style>&lt;a></style>|I|#text|<noscript id=\"n\"><u></noscript>|B"
        );
    }

    #[test]
    fn text_nodes_and_templates_keep_to_the_standard() {
        assert_eq!(
            seen(
                "<p id=p>a</p>",
                r#"
                ($("p").textContent = null, $("p").childNodes.length), ($("p").textContent = undefined, $("p").childNodes.length),
                ($("p").textContent = 5, globalThis.x = $("p").firstChild, x.data = null, x.data === ""), (x.nodeValue = null, x.data === ""), (x.data = undefined, x.data),
                fails(() => x.splitText(20)), fails(() => x.insertData(20, "q")), fails(() => x.deleteData(20, 1)), fails(() => x.replaceData(20, 1, "q")), fails(() => x.substringData(20, 1)),
                (x.deleteData(1, 1e9), x.data), (x.insertData("1", "z"), x.data), (x.replaceData(-4294967296, 1, "y"), x.data), x.splitText(1).data,
                fails(() => x.replaceChild($("p"), $("p"))), fails(() => $("p").replaceChild(document.createElement("b"), $("p"))),
                (globalThis.t = document.createElement("template"), t.append("q"), t.outerHTML), (t.innerHTML = "<b></b>", t.outerHTML)
                "#,
            ),
            "0|0|true|true|undefined|IndexSizeError|IndexSizeError|IndexSizeError|IndexSizeError|IndexSizeError|u|uz|yz|z|HierarchyRequestError|NotFoundError|<template></template>|<template><b></b></template>"
        );
    }

    #[test]
    fn numbers_are_written_as_short_as_they_can_be() {
        assert_eq!(
            seen(
                "",
                r#"
                (-89.8).toString(9), (688.977).toString(3), (0.3523).toString(31), (71864.7).toString(35), 0.1.toString(2), 0.1.toString(3), (255.5).toString(16), (1e21).toString(36), (2 ** 60).toString(7), (0.9999999999999999).toString(3), (5e-324).toString(2).length, (1.7976931348623157e308).toString(36).length, (-0.5).toString(2), Math.random().toString(36).length < 15,
                Math.fround(853.368), Math.fround(0.1), Math.fround(688.977), 0.5, 0.25, 1.5, 5e-324, 2 ** -20, 1e21, 4.35, 9007199254740993, 1.0000000000000002, 2 ** 70
                "#,
            ),
            "-108.717171717171717|221111.222101020021212010202022221|0.ashbdrp9ec6|1nn9.ohhhhhh|0.0001100110011001100110011001100110011001100110011001101|0.0022002200220022002200220022002201|ff.8|5v1j4f4ds7c000|2031000661631341064200|0.222222222222222222222222222222222|1076|199|-0.1|true|853.3679809570312|0.10000000149011612|688.9769897460938|0.5|0.25|1.5|5e-324|9.5367431640625e-7|1e+21|4.35|9007199254740992|1.0000000000000002|1.1805916207174113e+21"
        );
    }

    // what a page has written into log once its tasks have run
    fn told(body: &str, script: &str) -> String {
        let document = crate::dom::Document::parse(body).expect("document should parse");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .execute(&format!("var log = []; {script}"))
            .expect("script should run");
        runtime.advance_time(100).expect("tasks should run");
        (runtime.eval_script_value("log.join('|')"))
            .expect("the log reads")
            .string_value()
    }

    #[test]
    fn a_rejection_handled_late_is_told_of() {
        assert_eq!(
            told(
                "",
                r#"const late = Promise.reject(7);
                addEventListener("unhandledrejection", event => { log.push("un" + event.reason); event.preventDefault(); setTimeout(() => late.catch(() => log.push("caught"))) });
                addEventListener("rejectionhandled", event => { log.push("handled" + event.reason, event.promise === late); late.catch(() => 0) })"#,
            ),
            "un7|caught|handled7|true"
        );
    }

    #[test]
    fn selecting_in_a_field_is_told_of_afterwards() {
        assert_eq!(
            told(
                "<input id=i value=abc>",
                r#"const i = document.getElementById("i"); i.onselect = () => log.push("select");
                i.setSelectionRange(0, 2); log.push("after")"#,
            ),
            "after|select"
        );
    }

    #[test]
    fn a_form_lets_its_data_be_changed_as_it_is_gathered() {
        assert_eq!(
            told(
                "<form id=f><input name=a value=1></form>",
                r#"const f = document.getElementById("f");
                f.addEventListener("formdata", event => { event.formData.append("b", "2"); log.push(event instanceof FormDataEvent, event.bubbles);
                    try { new FormData(f) } catch (error) { log.push(error.name) } });
                log.push([...new FormData(f)].join())"#,
            ),
            "true|true|InvalidStateError|a,1,b,2"
        );
    }
}
