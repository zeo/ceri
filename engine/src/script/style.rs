use super::declarations::DeclarationBlock;
use super::object::array_index;
use super::*;
use crate::hashing::{HashMap, HashSet};
use crate::properties;
use std::cell::RefMut;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StyleMethod {
    Value,
    Priority,
    Set,
    Remove,
    Item,
}

fn argument(arguments: &[Value], index: usize) -> Value {
    arguments.get(index).cloned().unwrap_or(Value::Undefined)
}

// the parsed style attributes of the elements script last read or edited, each with the text it
// was parsed from
pub(super) type InlineStyles = HashMap<NodeId, (String, DeclarationBlock)>;

const INLINE_STYLES_KEPT: usize = 4096;

impl ScriptRuntime {
    fn inline_style(&self, node: NodeId) -> RefMut<'_, DeclarationBlock> {
        let document = self.document.borrow();
        // an attribute the page's policy refused holds nothing
        let text = match document.attribute(node, "style") {
            Some(text) if !document.style_blocked(node) => text,
            _ => "",
        };
        let mut kept = self.inline_styles.borrow_mut();
        if kept.len() >= INLINE_STYLES_KEPT && !kept.contains_key(&node) {
            kept.clear();
        }
        RefMut::map(kept, |kept| {
            let (source, block) = kept.entry(node).or_default();
            if source != text {
                *block = DeclarationBlock::parse(text);
                *source = text.to_string();
            }
            block
        })
    }

    fn store_inline_style(&self, node: NodeId, block: DeclarationBlock) {
        let text = block.text();
        self.inline_styles
            .borrow_mut()
            .insert(node, (text.clone(), block));
        self.document
            .borrow_mut()
            .set_attribute(node, "style", text);
    }

    // declares a property in an element's style attribute, or takes it out for an empty value;
    // a value the property does not take changes nothing
    pub(super) fn set_inline_style(&self, node: NodeId, name: &str, value: &str, important: bool) {
        let mut block = self.inline_style(node);
        if value.is_empty() {
            if !block.remove(properties::standard(name)) {
                return;
            }
        } else {
            if block.holds(name, value, important) {
                return;
            }
            let Some(declaration) = crate::css::style_declaration(name, value, important) else {
                return;
            };
            if block.holds(&declaration.property, &declaration.value, important) {
                return;
            }
            block.set(declaration);
        }
        let edited = std::mem::take(&mut *block);
        drop(block);
        self.store_inline_style(node, edited);
    }

    pub(super) fn inline_declarations(&self, node: NodeId) -> Vec<(String, String)> {
        self.inline_style(node)
            .declarations()
            .iter()
            .map(|held| (held.property.clone(), held.value.clone()))
            .collect()
    }

    pub(super) fn member_style(
        &self,
        handle: ElementHandle,
        property: &str,
    ) -> Result<Value, ScriptError> {
        let method = |method| Ok(Value::builtin(Builtin::Style(handle.clone(), method)));
        Ok(match property {
            "getPropertyValue" => return method(StyleMethod::Value),
            "getPropertyPriority" => return method(StyleMethod::Priority),
            "setProperty" => return method(StyleMethod::Set),
            "removeProperty" => return method(StyleMethod::Remove),
            "item" => return method(StyleMethod::Item),
            "cssText" => Value::String(self.inline_style(handle.id).text().into()),
            "length" => Value::Number(self.inline_style(handle.id).names().len() as f64),
            "parentRule" => Value::Null,
            _ => {
                if let Some(index) = array_index(property) {
                    let block = self.inline_style(handle.id);
                    return Ok(block
                        .names()
                        .get(index as usize)
                        .map_or(Value::Undefined, |name| Value::String((*name).into())));
                }
                let Some(name) = style_member(property) else {
                    return Err(runtime_error(format!(
                        "CSSStyleDeclaration has no property {property}"
                    )));
                };
                let value = self.inline_style(handle.id).get(properties::standard(name));
                Value::String(value.map_or(String::new(), |(value, _)| value).into())
            }
        })
    }

    pub(super) fn assign_style(&self, handle: &ElementHandle, property: &str, value: &str) {
        if property == "cssText" {
            self.store_inline_style(handle.id, DeclarationBlock::parse(value));
        } else if let Some(name) = style_member(property) {
            self.set_inline_style(handle.id, name, value, false);
        }
    }

    pub(super) fn call_style_method(
        &mut self,
        handle: &ElementHandle,
        method: StyleMethod,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let node = handle.id;
        if method == StyleMethod::Item {
            let index =
                super::operations::to_uint32_number(self.coerce_number(argument(arguments, 0))?);
            let block = self.inline_style(node);
            let name = block.names().get(index as usize).map(|name| (*name).into());
            return Ok(Value::String(name.unwrap_or_default()));
        }
        let mut name = self.coerce_string(argument(arguments, 0))?;
        if !name.starts_with("--") {
            name.make_ascii_lowercase();
        }
        if method == StyleMethod::Set {
            let value = self.text_or_nothing(argument(arguments, 1))?;
            let priority = match arguments.get(2) {
                None | Some(Value::Undefined) => String::new(),
                Some(priority) => self.text_or_nothing(priority.clone())?,
            };
            let important = priority.eq_ignore_ascii_case("important");
            if important || priority.is_empty() {
                self.set_inline_style(node, &name, &value, important);
            }
            return Ok(Value::Undefined);
        }
        let held = self.inline_style(node).get(properties::standard(&name));
        if method == StyleMethod::Remove {
            self.set_inline_style(node, &name, "", false);
        }
        Ok(Value::String(match held {
            None => "".into(),
            Some((value, _)) if method != StyleMethod::Priority => value.into(),
            Some((_, important)) => if important { "important" } else { "" }.into(),
        }))
    }

    // webidl's LegacyNullToEmptyString
    fn text_or_nothing(&mut self, value: Value) -> Result<String, ScriptError> {
        match value {
            Value::Null => Ok(String::new()),
            value => self.coerce_string(value),
        }
    }

    // what a style object enumerates: the longhands it declares by number, then every property
    pub(super) fn style_entries(&self, handle: &ElementHandle) -> Vec<(String, Value)> {
        let block = self.inline_style(handle.id);
        let declared = (block.names().into_iter().enumerate())
            .map(|(index, name)| (index.to_string(), Value::String(name.into())));
        let mut entries: Vec<_> = declared.collect();
        for name in properties::names() {
            if let Some(name) = style_member(name) {
                let value = block
                    .get(properties::standard(name))
                    .map_or(String::new(), |(value, _)| value);
                entries.push((member_name(name), Value::String(value.into())));
            }
        }
        entries
    }

    pub(super) fn style_names(&self, handle: &ElementHandle) -> Vec<Value> {
        let block = self.inline_style(handle.id);
        (block.names().into_iter())
            .map(|name| Value::String(name.into()))
            .collect()
    }
}

// the css name a member of a style object stands for, when the engine has its property
fn style_member(key: &str) -> Option<&'static str> {
    static HELD: OnceLock<HashSet<&str>> = OnceLock::new();
    let held = HELD.get_or_init(|| {
        properties::names()
            .filter(|name| {
                let name = properties::standard(name);
                crate::css::is_supported_property(name) || super::geometry::computes_property(name)
            })
            .collect()
    });
    properties::scripted(key).filter(|name| held.contains(name))
}

// a css name as a style object spells it, such as backgroundColor
fn member_name(name: &str) -> String {
    if name == "float" {
        return "cssFloat".to_string();
    }
    let mut key = String::with_capacity(name.len());
    let mut upper = false;
    for letter in name.trim_start_matches('-').chars() {
        match letter {
            '-' => upper = true,
            _ if std::mem::take(&mut upper) => key.push(letter.to_ascii_uppercase()),
            _ => key.push(letter),
        }
    }
    key
}
