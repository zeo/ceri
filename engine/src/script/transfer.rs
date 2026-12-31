// DataTransfer and its item list: what a clipboard event, a drag or script itself carries

use super::highlights::{accessor, method};
use super::object::{JsObject, ObjectClass, ObjectHandle, array_index, new_object};
use super::realm::{Builder, Native};
use super::*;

const DROP_EFFECTS: &[&str] = &["none", "copy", "link", "move"];
const EFFECTS_ALLOWED: &[&str] = &[
    "none",
    "copy",
    "copyLink",
    "copyMove",
    "link",
    "linkMove",
    "move",
    "all",
    "uninitialized",
];

#[derive(Clone, Copy, Debug)]
pub(super) enum TransferMember {
    DropEffect,
    SetDropEffect,
    EffectAllowed,
    SetEffectAllowed,
    Items,
    Types,
    Files,
    GetData,
    SetData,
    ClearData,
    SetDragImage,
    Length,
    Add,
    Remove,
    Clear,
    Kind,
    Type,
    GetAsFile,
    GetAsString,
    // what the older api of dropped files and folders makes of an item
    GetAsEntry,
    EntryFile,
}

// a file as that api hands it out, without its interface among the page's globals
pub(super) const FILE_ENTRY: &str = "FileSystemFileEntry";

// what script may do with the data, which narrows as a drag goes on and ends with its event
#[derive(Clone, Copy, PartialEq, PartialOrd)]
pub(super) enum Access {
    Gone,
    Types,
    Read,
    Write,
}

#[derive(Clone)]
enum Held {
    Text(String),
    File(FileHandle),
}

struct Entry {
    id: u32,
    kind: String,
    held: Held,
}

#[derive(Default)]
pub(super) struct Store {
    entries: Vec<Entry>,
    next_id: u32,
}

pub(super) type StoreHandle = Rc<RefCell<Store>>;

impl Store {
    fn push(&mut self, kind: String, held: Held) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.entries.push(Entry { id, kind, held });
        id
    }

    pub(super) fn set_text(&mut self, kind: &str, text: String) {
        self.clear_text(Some(kind));
        self.push(kind.to_string(), Held::Text(text));
    }

    pub(super) fn add_file(&mut self, file: FileHandle) -> u32 {
        self.push(file.mime_type.clone(), Held::File(file))
    }

    pub(super) fn text(&self, wanted: &str) -> Option<&str> {
        self.entries.iter().find_map(|entry| match &entry.held {
            Held::Text(text) if entry.kind == wanted => Some(text.as_str()),
            _ => None,
        })
    }

    fn clear_text(&mut self, wanted: Option<&str>) {
        self.entries.retain(|entry| {
            matches!(entry.held, Held::File(_)) || wanted.is_some_and(|kind| kind != entry.kind)
        });
    }

    fn types(&self) -> Vec<String> {
        let mut types = Vec::new();
        let mut files = false;
        for entry in &self.entries {
            match entry.held {
                Held::Text(_) => types.push(entry.kind.clone()),
                Held::File(_) => files = true,
            }
        }
        types.extend(files.then(|| "Files".to_string()));
        types
    }

    pub(super) fn files(&self) -> Vec<FileHandle> {
        self.entries
            .iter()
            .filter_map(|entry| match &entry.held {
                Held::File(file) => Some(file.clone()),
                Held::Text(_) => None,
            })
            .collect()
    }
}

pub(super) struct Transfer {
    store: StoreHandle,
    access: Cell<Access>,
    pub(super) drop_effect: Cell<&'static str>,
    pub(super) effect_allowed: Cell<&'static str>,
    // only a drag has effects to choose
    dragging: bool,
    // the arrays last handed out, which stay the same objects until the data changes
    types: RefCell<Option<(Vec<String>, Value)>>,
    files: RefCell<FileListHandle>,
}

impl Transfer {
    pub(super) fn new(store: StoreHandle, access: Access) -> Self {
        Self {
            store,
            access: Cell::new(access),
            drop_effect: Cell::new("none"),
            effect_allowed: Cell::new("uninitialized"),
            dragging: false,
            types: RefCell::new(None),
            files: RefCell::new(Rc::new(Vec::new())),
        }
    }

    pub(super) fn of_drag(
        store: StoreHandle,
        access: Access,
        drop_effect: &'static str,
        effect_allowed: &'static str,
    ) -> Self {
        Self {
            drop_effect: Cell::new(drop_effect),
            effect_allowed: Cell::new(effect_allowed),
            dragging: true,
            ..Self::new(store, access)
        }
    }

    // a handler that keeps the object past its event finds it empty
    pub(super) fn expire(&self) {
        self.access.set(Access::Gone);
    }

    fn allows(&self, access: Access) -> bool {
        self.access.get() >= access
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Some((_, types)) = &*self.types.borrow() {
            tracer.trace_value(types);
        }
    }
}

pub(super) enum TransferObject {
    Data(Rc<Transfer>),
    List(Rc<Transfer>),
    Item(Rc<Transfer>, u32),
}

impl TransferObject {
    pub(super) fn transfer(&self) -> &Rc<Transfer> {
        match self {
            Self::Data(transfer) | Self::List(transfer) | Self::Item(transfer, _) => transfer,
        }
    }

    pub(super) fn interface(&self) -> &'static str {
        match self {
            Self::Data(_) => "DataTransfer",
            Self::List(_) => "DataTransferItemList",
            Self::Item(..) => "DataTransferItem",
        }
    }

    pub(super) fn index(&self, key: &str) -> Option<Value> {
        let Self::List(transfer) = self else {
            return None;
        };
        let index = array_index(key)? as usize;
        if !transfer.allows(Access::Types) {
            return None;
        }
        let id = transfer.store.borrow().entries.get(index)?.id;
        Some(wrap(Self::Item(transfer.clone(), id)))
    }
}

fn wrap(object: TransferObject) -> Value {
    Value::Object(new_object(JsObject::with_class(ObjectClass::Transfer(
        Rc::new(object),
    ))))
}

pub(super) fn transfer_value(transfer: &Rc<Transfer>) -> Value {
    wrap(TransferObject::Data(transfer.clone()))
}

fn object_of(value: &Value) -> Option<Rc<TransferObject>> {
    let Value::Object(object) = value.resolve() else {
        return None;
    };
    match &object.borrow().class {
        ObjectClass::Transfer(object) => Some(object.clone()),
        _ => None,
    }
}

pub(super) fn is_data_transfer(value: &Value) -> bool {
    object_of(value).is_some_and(|object| matches!(*object, TransferObject::Data(_)))
}

// "text" and "url" are the old names of two types, and types compare without case
fn format(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "text" => "text/plain".to_string(),
        "url" => "text/uri-list".to_string(),
        other => other.to_string(),
    }
}

// an unknown effect is ignored
fn effect(names: &[&'static str], value: &str) -> Option<&'static str> {
    names.iter().find(|name| **name == value).copied()
}

pub(super) fn define_members(
    build: &Builder,
    data: &ObjectHandle,
    list: &ObjectHandle,
    item: &ObjectHandle,
) {
    use TransferMember::*;
    let native = Native::Transfer;
    for (target, key, getter, setter) in [
        (data, "dropEffect", DropEffect, Some(SetDropEffect)),
        (data, "effectAllowed", EffectAllowed, Some(SetEffectAllowed)),
        (data, "items", Items, None),
        (data, "types", Types, None),
        (data, "files", Files, None),
        (list, "length", Length, None),
        (item, "kind", Kind, None),
        (item, "type", Type, None),
    ] {
        accessor(build, target, key, native(getter), setter.map(native));
    }
    for (target, key, member, length) in [
        (data, "clearData", ClearData, 0),
        (data, "getData", GetData, 1),
        (data, "setData", SetData, 2),
        (data, "setDragImage", SetDragImage, 3),
        (list, "add", Add, 1),
        (list, "clear", Clear, 0),
        (list, "remove", Remove, 1),
        (item, "getAsFile", GetAsFile, 0),
        (item, "webkitGetAsEntry", GetAsEntry, 0),
        (item, "getAsString", GetAsString, 1),
    ] {
        method(build, target, key, native(member), length);
    }
    build.method(list, symbol_key!(iterator), Native::ArrayValues, 0);
}

// what an input event tells of a pasted or dropped text
pub(super) fn text_transfer(text: &str) -> Value {
    let mut store = Store::default();
    store.set_text("text/plain", text.to_string());
    transfer_value(&Rc::new(Transfer::new(
        Rc::new(RefCell::new(store)),
        Access::Read,
    )))
}

pub(super) fn file_entry_prototype(
    build: &Builder,
    object_prototype: &ObjectHandle,
) -> ObjectHandle {
    let prototype = new_object(JsObject::with_prototype(
        Some(object_prototype.clone()),
        ObjectClass::Ordinary,
    ));
    let names = &["isFile", "isDirectory", "name", "fullPath"];
    super::records::define_attributes(build, &prototype, FILE_ENTRY, names);
    build.method(
        &prototype,
        "file",
        Native::Transfer(TransferMember::EntryFile),
        1,
    );
    build.value(
        &prototype,
        symbol_key!(toStringTag),
        Value::String(FILE_ENTRY.into()),
    );
    prototype
}

impl ScriptRuntime {
    // new DataTransfer(): empty, writable and with no drag to have effects
    pub(super) fn new_data_transfer(&self) -> Value {
        let transfer = Transfer::new(StoreHandle::default(), Access::Write);
        transfer.effect_allowed.set("none");
        transfer_value(&Rc::new(transfer))
    }

    pub(super) fn call_transfer(
        &mut self,
        member: TransferMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        use TransferMember::*;
        if matches!(member, EntryFile) {
            let Some(file) = records::field_of(&this, FILE_ENTRY, "held") else {
                return Err(self.type_error("Illegal invocation"));
            };
            let told = arguments.first().cloned().unwrap_or(Value::Undefined);
            if !is_callable(&told) {
                return Err(self.type_error(
                    "Failed to execute 'file' on 'FileSystemFileEntry': parameter 1 is not of type 'Function'.",
                ));
            }
            self.schedule_callback(told, vec![file]);
            return Ok(Value::Undefined);
        }
        let Some(object) = object_of(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let owner = match member {
            Length | Add | Remove | Clear => "DataTransferItemList",
            Kind | Type | GetAsFile | GetAsString | GetAsEntry => "DataTransferItem",
            _ => "DataTransfer",
        };
        if object.interface() != owner {
            return Err(self.type_error("Illegal invocation"));
        }
        let (name, required) = match member {
            GetData => ("getData", 1),
            SetData => ("setData", 2),
            SetDragImage => ("setDragImage", 3),
            Add => ("add", 1),
            Remove => ("remove", 1),
            GetAsString => ("getAsString", 1),
            _ => ("", 0),
        };
        if arguments.len() < required {
            return Err(self.type_error(format!(
                "Failed to execute '{name}' on '{owner}': {required} argument{} required, but only {} present.",
                if required == 1 { "" } else { "s" },
                arguments.len()
            )));
        }
        let transfer = object.transfer().clone();
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let text = |text: &str| Value::String(text.to_string().into());
        Ok(match member {
            DropEffect => text(transfer.drop_effect.get()),
            EffectAllowed => text(transfer.effect_allowed.get()),
            SetDropEffect => {
                let wanted = self.coerce_string(first)?;
                if transfer.dragging
                    && let Some(effect) = effect(DROP_EFFECTS, &wanted)
                {
                    transfer.drop_effect.set(effect);
                }
                Value::Undefined
            }
            SetEffectAllowed => {
                let wanted = self.coerce_string(first)?;
                if transfer.dragging
                    && transfer.allows(Access::Write)
                    && let Some(effect) = effect(EFFECTS_ALLOWED, &wanted)
                {
                    transfer.effect_allowed.set(effect);
                }
                Value::Undefined
            }
            Items => wrap(TransferObject::List(transfer)),
            Types => {
                let types = if transfer.allows(Access::Types) {
                    transfer.store.borrow().types()
                } else {
                    Vec::new()
                };
                let mut handed = transfer.types.borrow_mut();
                match &*handed {
                    Some((held, value)) if *held == types => value.clone(),
                    _ => {
                        let value =
                            Self::frozen_array(types.iter().map(|kind| text(kind)).collect());
                        *handed = Some((types, value.clone()));
                        value
                    }
                }
            }
            Files => {
                let files = if transfer.allows(Access::Read) {
                    transfer.store.borrow().files()
                } else {
                    Vec::new()
                };
                let mut handed = transfer.files.borrow_mut();
                let same = handed.len() == files.len()
                    && handed.iter().zip(&files).all(|(a, b)| Rc::ptr_eq(a, b));
                if !same {
                    *handed = Rc::new(files);
                }
                Value::FileList(handed.clone())
            }
            GetData => {
                let wanted = self.coerce_string(first)?;
                let kind = format(&wanted);
                let store = transfer.store.borrow();
                let held = transfer
                    .allows(Access::Read)
                    .then(|| store.text(&kind))
                    .flatten()
                    .unwrap_or_default();
                // the old name asks for one address, the first line that is no comment
                if wanted.trim().eq_ignore_ascii_case("url") {
                    let mut lines = held.lines().map(str::trim);
                    text(
                        lines
                            .find(|line| !line.is_empty() && !line.starts_with('#'))
                            .unwrap_or_default(),
                    )
                } else {
                    text(held)
                }
            }
            SetData => {
                let kind = self.coerce_string(first)?;
                let data = self.coerce_string(arguments[1].clone())?;
                if transfer.allows(Access::Write) {
                    transfer.store.borrow_mut().set_text(&format(&kind), data);
                }
                Value::Undefined
            }
            ClearData => {
                let kind = match first {
                    Value::Undefined => None,
                    kind => Some(format(&self.coerce_string(kind)?)),
                };
                if transfer.allows(Access::Write) {
                    transfer.store.borrow_mut().clear_text(kind.as_deref());
                }
                Value::Undefined
            }
            SetDragImage => {
                if !matches!(first.resolve(), Value::Element(_)) {
                    return Err(self.type_error(
                        "Failed to execute 'setDragImage' on 'DataTransfer': parameter 1 is not of type 'Element'.",
                    ));
                }
                for offset in &arguments[1..3] {
                    self.coerce_number(offset.clone())?;
                }
                Value::Undefined
            }
            Length => {
                let length = if transfer.allows(Access::Types) {
                    transfer.store.borrow().entries.len()
                } else {
                    0
                };
                Value::Number(length as f64)
            }
            Add => return self.add_transfer_item(&transfer, &arguments),
            Remove => {
                let index = self.coerce_uint32(first)? as usize;
                if !transfer.allows(Access::Write) {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "Failed to execute 'remove' on 'DataTransferItemList': The list is not writable.",
                    )));
                }
                let entries = &mut transfer.store.borrow_mut().entries;
                if index < entries.len() {
                    entries.remove(index);
                }
                Value::Undefined
            }
            Clear => {
                if transfer.allows(Access::Write) {
                    transfer.store.borrow_mut().entries.clear();
                }
                Value::Undefined
            }
            EntryFile => unreachable!("a file entry is no part of a transfer"),
            Kind | Type | GetAsFile | GetAsString | GetAsEntry => {
                let TransferObject::Item(_, id) = *object else {
                    return Err(self.type_error("Illegal invocation"));
                };
                let held = transfer
                    .store
                    .borrow()
                    .entries
                    .iter()
                    .find(|entry| entry.id == id && transfer.allows(Access::Types))
                    .map(|entry| (entry.kind.clone(), entry.held.clone()));
                match (member, held) {
                    (Kind, Some((_, Held::Text(_)))) => text("string"),
                    (Kind, Some((_, Held::File(_)))) => text("file"),
                    (Type, Some((kind, _))) => text(&kind),
                    (Kind | Type, None) => text(""),
                    (GetAsFile, Some((_, Held::File(file)))) if transfer.allows(Access::Read) => {
                        Value::File(file)
                    }
                    (GetAsEntry, Some((_, Held::File(file)))) if transfer.allows(Access::Read) => {
                        let name = Value::String(file.name.as_str().into());
                        let path = Value::String(format!("/{}", file.name).into());
                        self.host_record(
                            FILE_ENTRY,
                            [
                                ("isFile", Value::Bool(true)),
                                ("isDirectory", Value::Bool(false)),
                                ("name", name),
                                ("fullPath", path),
                                ("held", Value::File(file)),
                            ],
                        )
                    }
                    (GetAsFile | GetAsEntry, _) => Value::Null,
                    (_, held) => {
                        if !matches!(first, Value::Null | Value::Undefined) && !is_callable(&first)
                        {
                            return Err(self.type_error(
                                "Failed to execute 'getAsString' on 'DataTransferItem': parameter 1 is not of type 'Function'.",
                            ));
                        }
                        if let Some((_, Held::Text(held))) = held
                            && transfer.allows(Access::Read)
                            && is_callable(&first)
                        {
                            self.schedule_callback(first, vec![text(&held)]);
                        }
                        Value::Undefined
                    }
                }
            }
        })
    }

    fn add_transfer_item(
        &mut self,
        transfer: &Rc<Transfer>,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let id = if let Some(kind) = arguments.get(1) {
            let data = self.coerce_string(arguments[0].clone())?;
            let kind = self.coerce_string(kind.clone())?;
            if !transfer.allows(Access::Write) {
                return Ok(Value::Null);
            }
            if transfer.store.borrow().text(&kind).is_some() {
                return Err(self.throw_value(dom_exception(
                    "NotSupportedError",
                    &format!("Failed to execute 'add' on 'DataTransferItemList': An item already exists for type '{kind}'."),
                )));
            }
            transfer.store.borrow_mut().push(kind, Held::Text(data))
        } else {
            let Value::File(file) = arguments[0].resolve() else {
                return Err(self.type_error(
                    "Failed to execute 'add' on 'DataTransferItemList': parameter 1 is not of type 'File'.",
                ));
            };
            if !transfer.allows(Access::Write) {
                return Ok(Value::Null);
            }
            transfer.store.borrow_mut().add_file(file)
        };
        Ok(wrap(TransferObject::Item(transfer.clone(), id)))
    }
}
