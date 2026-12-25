// what a page adds to the values that stand for a browser object without one of their own, such
// as location or an element's style: kept in an object beside them, which every read, write and
// definition of an own property looks at first
use super::object::{Property, Slot, is_symbol_key};
use super::*;

// the hidden properties of an element that hold what was added to its style and its dataset
const STYLE_ADDED: &str = "\u{10ffff}#style";
const DATASET_ADDED: &str = "\u{10ffff}#dataset";

fn added_slot(value: &Value) -> Option<(ObjectHandle, &'static str)> {
    match value {
        Value::Style(handle) => Some((handle.object.clone(), STYLE_ADDED)),
        Value::Dataset(handle) => Some((handle.object.clone(), DATASET_ADDED)),
        Value::ClassList(handle) => Some((handle.object.clone(), TokenAttr::Class.own_key())),
        Value::TokenList(list) => Some((list.0.object.clone(), list.1.own_key())),
        _ => None,
    }
}

fn is_single(value: &Value) -> bool {
    matches!(
        value,
        Value::Location(_)
            | Value::History(_)
            | Value::Navigator
            | Value::Crypto
            | Value::SubtleCrypto
            | Value::Storage(_)
    )
}

impl ScriptRuntime {
    pub(super) fn added_object(&self, value: &Value) -> Option<ObjectHandle> {
        if !self.has_added.get() {
            return None;
        }
        if let Some((holder, key)) = added_slot(value) {
            return match holder.borrow().get(key) {
                Some(Value::Object(added)) => Some(added.clone()),
                _ => None,
            };
        }
        if !is_single(value) {
            return None;
        }
        self.added_members
            .iter()
            .find(|(holder, _)| values_equal(holder, value))
            .map(|(_, added)| added.clone())
    }

    pub(super) fn added_object_or_new(&mut self, value: &Value) -> Option<ObjectHandle> {
        if let Some(added) = self.added_object(value) {
            return Some(added);
        }
        let slot = added_slot(value);
        if slot.is_none() && !is_single(value) {
            return None;
        }
        let added = object::new_object(JsObject::default());
        self.has_added.set(true);
        match slot {
            Some((holder, key)) => holder.borrow_mut().define(
                key.to_string(),
                Property::hidden(Value::Object(added.clone())),
            ),
            None => self.added_members.push((value.clone(), added.clone())),
        }
        Some(added)
    }

    pub(super) fn added_property(&self, value: &Value, key: &str) -> Option<Property> {
        self.added_object(value)?
            .borrow()
            .property(key)
            .map(|property| property.to_property())
    }

    // writes a property a page added, or adds one the object has no member for; false leaves the
    // write to the member
    pub(super) fn set_added(
        &mut self,
        target: &Value,
        key: &str,
        value: &Value,
        strict: bool,
    ) -> Result<bool, ScriptError> {
        if self.builtins_only.get() {
            return Ok(false);
        }
        if let Some(property) = self.added_property(target, key) {
            match property.slot {
                Slot::Accessor(accessors) => {
                    if let Some(setter) = accessors.set.clone() {
                        self.call_function(setter, target.clone(), vec![value.clone()])?;
                        return Ok(true);
                    }
                }
                Slot::Data(_) if property.writable => {
                    if let Some(added) = self.added_object(target) {
                        added.borrow_mut().insert(key.to_string(), value.clone());
                    }
                    return Ok(true);
                }
                Slot::Data(_) => {}
            }
            if strict {
                return Err(self.type_error(format!(
                    "Cannot assign to read only property '{}' of object",
                    super::operations::display_key(key)
                )));
            }
            return Ok(true);
        }
        let adds = match target {
            // any other name is an item, or an attribute of the element
            Value::Storage(_) | Value::Dataset(_) => is_symbol_key(key),
            Value::Style(_) => !super::style::is_style_name(key),
            Value::Location(_) => is_symbol_key(key) || !self.has_property(target, key)?,
            Value::History(_) | Value::Navigator | Value::Crypto | Value::SubtleCrypto => {
                // a method can be covered, while an attribute decides for itself
                let method = self.prototype_of(target).is_some_and(|prototype| {
                    (prototype.borrow().property(key))
                        .is_some_and(|property| matches!(property.slot, Slot::Data(_)))
                });
                method || is_symbol_key(key) || !self.has_property(target, key)?
            }
            _ => false,
        };
        if adds && let Some(added) = self.added_object_or_new(target) {
            added.borrow_mut().insert(key.to_string(), value.clone());
        }
        Ok(adds)
    }
}
