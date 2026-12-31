// platform objects that are no more than their attributes, such as a Touch or the TextMetrics of a
// text: the values are in an object no page reaches, where the accessors of the prototype read them

use super::object::{JsObject, ObjectClass, ObjectHandle, new_object};
use super::realm::{Builder, Native};
use super::*;

pub(super) type Record = (&'static str, ObjectHandle);

pub(super) fn define_attributes(
    build: &Builder,
    prototype: &ObjectHandle,
    interface: &'static str,
    names: &[&'static str],
) {
    for name in names {
        let getter = Native::RecordGetter(interface, name);
        build.getter(prototype, name, getter, None);
    }
}

pub(super) fn new_record(
    interface: &'static str,
    prototype: &ObjectHandle,
    fields: impl IntoIterator<Item = (&'static str, Value)>,
) -> Value {
    let mut held = JsObject::default();
    for (name, value) in fields {
        held.insert(name.to_string(), value);
    }
    Value::Object(new_object(JsObject::with_prototype(
        Some(prototype.clone()),
        ObjectClass::Record(Rc::new((interface, new_object(held)))),
    )))
}

// the key of an attribute that an object of another class holds itself, out of a page's sight
pub(super) fn kept_key(name: &str) -> String {
    format!("\u{10ffff}#{name}")
}

fn fields_of(value: &Value, interface: &str) -> Option<ObjectHandle> {
    let Value::Object(object) = value.resolve() else {
        return None;
    };
    match &object.borrow().class {
        ObjectClass::Record(record) if record.0 == interface => Some(record.1.clone()),
        _ => None,
    }
}

pub(super) fn field_of(value: &Value, interface: &str, name: &str) -> Option<Value> {
    fields_of(value, interface)?.borrow().get(name).cloned()
}

pub(super) fn set_field(value: &Value, name: &str, new: Value) {
    if let Value::Object(object) = value.resolve()
        && let ObjectClass::Record(record) = &object.borrow().class
    {
        record.1.borrow_mut().insert(name.to_string(), new);
    }
}

impl ScriptRuntime {
    pub(super) fn make_record(
        &self,
        interface: &'static str,
        prototype: ObjectHandle,
        fields: impl IntoIterator<Item = (&'static str, Value)>,
    ) -> Value {
        new_record(interface, &prototype, fields)
    }

    pub(super) fn host_record(
        &self,
        interface: &'static str,
        fields: impl IntoIterator<Item = (&'static str, Value)>,
    ) -> Value {
        self.make_record(interface, self.intrinsics.hosts[interface].clone(), fields)
    }

    pub(super) fn is_record(value: &Value, interface: &str) -> bool {
        fields_of(value, interface).is_some()
    }

    pub(super) fn kept_attribute(
        &mut self,
        this: &Value,
        name: &str,
    ) -> Result<Value, ScriptError> {
        let held = match this.resolve() {
            Value::Object(object) => object.borrow().get(&kept_key(name)).cloned(),
            _ => None,
        };
        held.ok_or_else(|| self.type_error("Illegal invocation"))
    }

    pub(super) fn record_attribute(
        &mut self,
        this: &Value,
        interface: &str,
        name: &str,
    ) -> Result<Value, ScriptError> {
        field_of(this, interface, name).ok_or_else(|| self.type_error("Illegal invocation"))
    }
}
