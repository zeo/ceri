// indexeddb: the objects script sees, their transactions and the task that runs their requests

mod data;
mod extension;
mod shared;

use super::events::ListenerTarget;
use super::object::{JsObject, ObjectClass, ObjectHandle, Property, new_object};
use super::operations::{is_callable, is_primitive};
use super::realm::{Builder, Native};
use super::*;
pub(super) use data::Databases;
use data::{
    Change, Core, DatabaseData, DatabaseRef, Direction, Failure, IndexData, IndexRef, Key, KeyPath,
    KeyRange, Mode, Pair, Source, StoreData, StoreRef,
};

const MAX_VERSION: f64 = 9_007_199_254_740_991.0;
// what one task does before others get a turn
const STEPS_PER_TICK: usize = 256;

type Accessors = &'static [&'static str];
type Methods = &'static [(&'static str, u32)];

const INTERFACES: &[(&str, Option<&str>, Accessors, Methods)] = &[
    (
        "IDBFactory",
        None,
        &[],
        &[
            ("cmp", 2),
            ("databases", 0),
            ("deleteDatabase", 1),
            ("open", 1),
        ],
    ),
    (
        "IDBRequest",
        Some("EventTarget"),
        &["error", "readyState", "result", "source", "transaction"],
        &[],
    ),
    ("IDBOpenDBRequest", Some("IDBRequest"), &[], &[]),
    (
        "IDBDatabase",
        Some("EventTarget"),
        &["name", "objectStoreNames", "version"],
        &[
            ("close", 0),
            ("createObjectStore", 1),
            ("deleteObjectStore", 1),
            ("transaction", 1),
        ],
    ),
    (
        "IDBTransaction",
        Some("EventTarget"),
        &["db", "durability", "error", "mode", "objectStoreNames"],
        &[("abort", 0), ("commit", 0), ("objectStore", 1)],
    ),
    (
        "IDBObjectStore",
        None,
        &[
            "autoIncrement",
            "indexNames",
            "keyPath",
            "name",
            "transaction",
        ],
        &[
            ("add", 1),
            ("clear", 0),
            ("count", 0),
            ("createIndex", 2),
            ("delete", 1),
            ("deleteIndex", 1),
            ("get", 1),
            ("getAll", 0),
            ("getAllKeys", 0),
            ("getAllRecords", 0),
            ("getKey", 1),
            ("index", 1),
            ("openCursor", 0),
            ("openKeyCursor", 0),
            ("put", 1),
        ],
    ),
    (
        "IDBIndex",
        None,
        &["keyPath", "multiEntry", "name", "objectStore", "unique"],
        &[
            ("count", 0),
            ("get", 1),
            ("getAll", 0),
            ("getAllKeys", 0),
            ("getAllRecords", 0),
            ("getKey", 1),
            ("openCursor", 0),
            ("openKeyCursor", 0),
        ],
    ),
    (
        "IDBKeyRange",
        None,
        &["lower", "lowerOpen", "upper", "upperOpen"],
        &[("includes", 1)],
    ),
    (
        "IDBCursor",
        None,
        &["direction", "key", "primaryKey", "request", "source"],
        &[
            ("advance", 1),
            ("continue", 0),
            ("continuePrimaryKey", 2),
            ("delete", 0),
            ("update", 1),
        ],
    ),
    ("IDBCursorWithValue", Some("IDBCursor"), &["value"], &[]),
    ("IDBRecord", None, &["key", "primaryKey", "value"], &[]),
    (
        "DOMStringList",
        None,
        &["length"],
        &[("contains", 1), ("item", 1)],
    ),
];

pub(super) type Prototypes = BTreeMap<&'static str, ObjectHandle>;

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    event_target: &ObjectHandle,
    array_values: &Value,
    globals: &mut Vec<(&'static str, Value)>,
) -> Prototypes {
    let mut prototypes = Prototypes::new();
    for &(interface, parent, accessors, methods) in INTERFACES {
        let parent = match parent {
            None => object_prototype.clone(),
            Some("EventTarget") => event_target.clone(),
            Some(parent) => prototypes[parent].clone(),
        };
        let prototype = new_object(JsObject::with_prototype(
            Some(parent),
            ObjectClass::Ordinary,
        ));
        for &key in accessors {
            let setter = (key == "name" && matches!(interface, "IDBObjectStore" | "IDBIndex"))
                .then_some(Native::IndexedDb(interface, "name="));
            build.getter(&prototype, key, Native::IndexedDb(interface, key), setter);
        }
        for &(key, length) in methods {
            build.method(&prototype, key, Native::IndexedDb(interface, key), length);
        }
        build.value(
            &prototype,
            symbol_key!(toStringTag),
            Value::String(interface.into()),
        );
        let constructor = build.constructor(Native::IllegalConstructor, interface, 0, &prototype);
        if interface == "IDBKeyRange" {
            for (key, length) in [
                ("bound", 2),
                ("lowerBound", 1),
                ("only", 1),
                ("upperBound", 1),
            ] {
                build.method(&constructor, key, Native::IndexedDb("", key), length);
            }
        }
        if interface == "DOMStringList" {
            build.value(&prototype, symbol_key!(iterator), array_values.clone());
        }
        globals.push((interface, Value::Object(constructor)));
        prototypes.insert(interface, prototype);
    }
    prototypes
}

type Operation = Box<dyn FnOnce(&mut ScriptRuntime, &Core) -> Result<Value, Value>>;

struct Queued {
    // none for work no script waits for, whose failure aborts the transaction
    request: Option<Rc<RequestState>>,
    operation: Operation,
}

// script objects are referred to by handle, so nothing here keeps another alive in a cycle
pub(super) struct RequestState {
    target: u32,
    object: ObjectHandle,
    opens: bool,
    source: Value,
    transaction: RefCell<Option<ObjectHandle>>,
    cursor: RefCell<Option<ObjectHandle>>,
    outcome: RefCell<Option<Result<Value, Value>>>,
}

pub(super) struct ConnectionState {
    target: u32,
    object: ObjectHandle,
    database: DatabaseRef,
    version: Cell<u64>,
    closed: Cell<bool>,
    // transactions that have not finished
    live: Cell<u32>,
    upgrade: RefCell<Weak<TransactionState>>,
    // version changes asked for elsewhere, waiting for this page to hear of them
    notices: RefCell<Vec<(u64, Option<u64>)>>,
}

impl ConnectionState {
    fn is_open(&self) -> bool {
        !self.closed.get() || self.live.get() > 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Active,
    Inactive,
    Committing,
    Aborting,
    Finished,
}

pub(super) struct TransactionState {
    target: u32,
    object: ObjectHandle,
    connection: Rc<ConnectionState>,
    core: Rc<Core>,
    durability: String,
    phase: Cell<Phase>,
    aborted: Cell<bool>,
    error: RefCell<Value>,
    old_version: u64,
    queue: RefCell<VecDeque<Queued>>,
    stores: RefCell<Vec<(StoreRef, ObjectHandle)>>,
}

impl TransactionState {
    fn enqueue(&self, request: Option<Rc<RequestState>>, operation: Operation) {
        self.queue
            .borrow_mut()
            .push_back(Queued { request, operation });
    }
}

pub(super) struct StoreView {
    object: ObjectHandle,
    store: StoreRef,
    transaction: Rc<TransactionState>,
    path: Value,
    indexes: RefCell<Vec<(IndexRef, ObjectHandle)>>,
}

impl StoreView {
    fn is_deleted(&self) -> bool {
        !self
            .transaction
            .core
            .database
            .borrow()
            .stores
            .iter()
            .any(|store| Rc::ptr_eq(store, &self.store))
    }
}

pub(super) struct IndexView {
    object: ObjectHandle,
    index: IndexRef,
    store: Rc<StoreView>,
    path: Value,
}

impl IndexView {
    fn is_deleted(&self) -> bool {
        self.store.is_deleted()
            || !self
                .store
                .store
                .borrow()
                .indexes
                .iter()
                .any(|index| Rc::ptr_eq(index, &self.index))
    }
}

pub(super) struct CursorState {
    object: ObjectHandle,
    view: View,
    request: Rc<RequestState>,
    range: KeyRange,
    direction: Direction,
    with_value: bool,
    position: RefCell<Option<Pair>>,
    // key, primary key and value as script sees them
    shown: RefCell<[Value; 3]>,
    ready: Cell<bool>,
}

// what a query runs against
#[derive(Clone)]
pub(super) enum View {
    Store(Rc<StoreView>),
    Index(Rc<IndexView>),
}

impl View {
    fn store(&self) -> &Rc<StoreView> {
        match self {
            Self::Store(store) => store,
            Self::Index(index) => &index.store,
        }
    }

    fn object(&self) -> &ObjectHandle {
        match self {
            Self::Store(store) => &store.object,
            Self::Index(index) => &index.object,
        }
    }

    fn is_deleted(&self) -> bool {
        match self {
            Self::Store(store) => store.is_deleted(),
            Self::Index(index) => index.is_deleted(),
        }
    }

    fn source(&self) -> Source {
        match self {
            Self::Store(store) => Source::Store(store.store.clone()),
            Self::Index(index) => Source::Index(index.store.store.clone(), index.index.clone()),
        }
    }
}

#[derive(Clone)]
pub(crate) enum Item {
    Factory(StorageHandle),
    Request(Rc<RequestState>),
    Database(Rc<ConnectionState>),
    Transaction(Rc<TransactionState>),
    View(View),
    Range(Rc<KeyRange>),
    Cursor(Rc<CursorState>),
    Names(Rc<Vec<String>>),
    Record(Rc<[Value; 3]>),
}

impl Item {
    fn class(self) -> ObjectClass {
        ObjectClass::IndexedDb(Box::new(self))
    }

    fn interface(&self) -> &'static str {
        match self {
            Self::Factory(_) => "IDBFactory",
            Self::Request(request) if request.opens => "IDBOpenDBRequest",
            Self::Request(_) => "IDBRequest",
            Self::Database(_) => "IDBDatabase",
            Self::Transaction(_) => "IDBTransaction",
            Self::View(View::Store(_)) => "IDBObjectStore",
            Self::View(View::Index(_)) => "IDBIndex",
            Self::Range(_) => "IDBKeyRange",
            Self::Cursor(cursor) if cursor.with_value => "IDBCursorWithValue",
            Self::Cursor(_) => "IDBCursor",
            Self::Names(_) => "DOMStringList",
            Self::Record(_) => "IDBRecord",
        }
    }

    pub(super) fn event_target_id(&self) -> Option<u32> {
        match self {
            Self::Request(request) => Some(request.target),
            Self::Database(connection) => Some(connection.target),
            Self::Transaction(transaction) => Some(transaction.target),
            _ => None,
        }
    }

    // a request's events go on to its transaction, and from there to the database
    pub(super) fn event_parent(&self) -> Option<ObjectHandle> {
        match self {
            Self::Request(request) => request.transaction.borrow().clone(),
            Self::Transaction(transaction) => Some(transaction.connection.object.clone()),
            _ => None,
        }
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        match self {
            Self::Factory(_) | Self::Range(_) | Self::Names(_) | Self::Database(_) => {}
            Self::Request(request) => trace_request(request, tracer),
            Self::Transaction(transaction) => trace_transaction(transaction, tracer),
            Self::View(view) => trace_view(view, tracer),
            Self::Cursor(cursor) => {
                tracer.mark_object(cursor.object.clone());
                trace_view(&cursor.view, tracer);
                tracer.mark_object(cursor.request.object.clone());
                for value in cursor.shown.borrow().iter() {
                    tracer.trace_value(value);
                }
            }
            Self::Record(parts) => {
                for value in parts.iter() {
                    tracer.trace_value(value);
                }
            }
        }
    }
}

fn trace_view(view: &View, tracer: &mut super::heap::Tracer) {
    let store = view.store();
    tracer.mark_object(view.object().clone());
    tracer.mark_object(store.object.clone());
    tracer.mark_object(store.transaction.object.clone());
    tracer.trace_value(&store.path);
    for (_, index) in store.indexes.borrow().iter() {
        tracer.mark_object(index.clone());
    }
    if let View::Index(index) = view {
        tracer.trace_value(&index.path);
    }
}

fn trace_request(request: &Rc<RequestState>, tracer: &mut super::heap::Tracer) {
    if !tracer.visit_rc(request) {
        return;
    }
    tracer.mark_object(request.object.clone());
    tracer.trace_value(&request.source);
    for object in [&request.transaction, &request.cursor] {
        if let Some(object) = &*object.borrow() {
            tracer.mark_object(object.clone());
        }
    }
    if let Some(Ok(value) | Err(value)) = &*request.outcome.borrow() {
        tracer.trace_value(value);
    }
}

fn trace_transaction(transaction: &Rc<TransactionState>, tracer: &mut super::heap::Tracer) {
    if !tracer.visit_rc(transaction) {
        return;
    }
    tracer.mark_object(transaction.object.clone());
    tracer.mark_object(transaction.connection.object.clone());
    tracer.trace_value(&transaction.error.borrow());
    for (_, store) in transaction.stores.borrow().iter() {
        tracer.mark_object(store.clone());
    }
    for queued in transaction.queue.borrow().iter() {
        if let Some(request) = &queued.request {
            trace_request(request, tracer);
        }
    }
}

enum OpenPhase {
    Waiting,
    // other connections were asked to close
    Closing {
        old: u64,
        new: Option<u64>,
        blocked: bool,
    },
    Upgrading(Rc<TransactionState>),
}

struct Open {
    request: Rc<RequestState>,
    storage: StorageHandle,
    name: String,
    // none opens the version there is
    version: Option<u64>,
    deletes: bool,
    ticket: Rc<()>,
    phase: OpenPhase,
}

#[derive(Default)]
pub(super) struct IndexedDb {
    remote: Option<Box<extension::Remote>>,
    shared: Option<Box<shared::Shared>>,
    transactions: Vec<Rc<TransactionState>>,
    // made in the running task, and active until it ends
    fresh: Vec<Rc<TransactionState>>,
    opens: Vec<Open>,
    connections: Vec<Weak<ConnectionState>>,
    scheduled: bool,
    // the clock's last tick with work in it, and the steps it had
    tick: (u64, usize),
    // listeners that threw so far, since a throw aborts the transaction
    pub(super) thrown: u32,
}

impl IndexedDb {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Some(remote) = &self.remote {
            for (promise, _) in &remote.lists {
                tracer.trace_promise(promise);
            }
        }
        if let Some(shared) = &self.shared {
            shared.trace(tracer);
        }
        for transaction in self.transactions.iter().chain(&self.fresh) {
            trace_transaction(transaction, tracer);
        }
        for open in &self.opens {
            trace_request(&open.request, tracer);
            if let OpenPhase::Upgrading(transaction) = &open.phase {
                trace_transaction(transaction, tracer);
            }
        }
        // a notice is delivered even when script holds nothing but the listener
        for connection in self.connections.iter().filter_map(Weak::upgrade) {
            if !connection.notices.borrow().is_empty() {
                tracer.mark_object(connection.object.clone());
            }
        }
    }

    pub(super) fn settle(&mut self) {
        for transaction in self.fresh.drain(..) {
            if transaction.phase.get() == Phase::Active {
                transaction.phase.set(Phase::Inactive);
            }
        }
    }

    // whether requests or transactions are under way
    pub(super) fn is_busy(&self) -> bool {
        !self.transactions.is_empty()
            || !self.opens.is_empty()
            || self.is_asked_to_close()
            || self.remote.as_ref().is_some_and(|remote| remote.pending())
            || self.shared.as_ref().is_some_and(|shared| shared.is_busy())
    }

    // whether another page wants a newer version of a database this one has open
    pub(super) fn is_asked_to_close(&self) -> bool {
        (self.connections.iter())
            .filter_map(Weak::upgrade)
            .any(|connection| !connection.notices.borrow().is_empty())
    }
}

fn exception((name, message): Failure) -> Value {
    dom_exception(name, message)
}

fn path_value(path: Option<&KeyPath>) -> Value {
    match path {
        None => Value::Null,
        Some(KeyPath::One(path)) => Value::String(path.as_str().into()),
        Some(KeyPath::Many(paths)) => ScriptRuntime::new_array(
            paths
                .iter()
                .map(|path| Value::String(path.as_str().into()))
                .collect(),
        ),
    }
}

fn read_value(source: &Source, primary: &Key) -> Result<Value, Value> {
    let Some(bytes) = source.bytes(primary) else {
        return Ok(Value::Undefined);
    };
    data::decode(&bytes)
        .ok()
        .and_then(|value| value.into_value().ok())
        .ok_or_else(|| exception(("DataError", "The stored value could not be read")))
}

// what one record gives to a request
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wanted {
    Value,
    Key,
    Record,
}

const FORWARD: Direction = Direction {
    reverse: false,
    unique: false,
};

impl ScriptRuntime {
    fn idb_object(&self, interface: &'static str, class: ObjectClass) -> ObjectHandle {
        let prototype = self.intrinsics.indexed_db[interface].clone();
        new_object(JsObject::with_prototype(Some(prototype), class))
    }

    // an event target starts as a plain object, since what it holds refers back to it
    fn idb_target(&mut self, interface: &'static str) -> (u32, ObjectHandle) {
        let object = self.idb_object(interface, ObjectClass::Ordinary);
        self.next_event_target += 1;
        let id = self.next_event_target;
        self.event_targets.insert(id, object.downgrade());
        (id, object)
    }

    pub(super) fn indexed_db_factory(&self, storage: &StorageHandle) -> Value {
        Value::Object(self.idb_object("IDBFactory", Item::Factory(storage.clone()).class()))
    }

    fn idb_failure(&mut self, name: &'static str, message: &'static str) -> ScriptError {
        self.throw_value(dom_exception(name, message))
    }

    fn idb_names(&self, mut names: Vec<String>) -> Value {
        names.sort_by(|one, other| one.encode_utf16().cmp(other.encode_utf16()));
        let entries: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(index, name)| (index.to_string(), Value::String(name.as_str().into())))
            .collect();
        let list = self.idb_object("DOMStringList", Item::Names(Rc::new(names)).class());
        for (index, name) in entries {
            list.borrow_mut().define(index, Property::data(name));
        }
        Value::Object(list)
    }

    fn idb_request(
        &mut self,
        opens: bool,
        source: Value,
        transaction: Option<ObjectHandle>,
    ) -> Rc<RequestState> {
        let (target, object) = self.idb_target(if opens {
            "IDBOpenDBRequest"
        } else {
            "IDBRequest"
        });
        let request = Rc::new(RequestState {
            target,
            object,
            opens,
            source,
            transaction: RefCell::new(transaction),
            cursor: RefCell::default(),
            outcome: RefCell::default(),
        });
        request
            .object
            .borrow_mut()
            .set_class(Item::Request(request.clone()).class());
        request
    }

    fn idb_enqueue(
        &mut self,
        transaction: &Rc<TransactionState>,
        source: &ObjectHandle,
        operation: impl FnOnce(&mut Self, &Core) -> Result<Value, Value> + 'static,
    ) -> Value {
        let request = self.idb_request(
            false,
            Value::Object(source.clone()),
            Some(transaction.object.clone()),
        );
        transaction.enqueue(Some(request.clone()), Box::new(operation));
        self.schedule_indexed_db();
        Value::Object(request.object.clone())
    }

    pub(super) fn call_indexed_db(
        &mut self,
        interface: &'static str,
        name: &'static str,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        if interface.is_empty() {
            return if name == "step" {
                self.run_indexed_db()
            } else {
                self.idb_make_range(name, arguments)
            };
        }
        let item = match this.resolve() {
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::IndexedDb(item) => Some((**item).clone()),
                _ => None,
            },
            _ => None,
        };
        let item = item.filter(|item| {
            let own = item.interface();
            own == interface
                || matches!(
                    (own, interface),
                    ("IDBOpenDBRequest", "IDBRequest") | ("IDBCursorWithValue", "IDBCursor")
                )
        });
        let Some(item) = item else {
            return Err(self.type_error("Illegal invocation"));
        };
        let required = INTERFACES
            .iter()
            .filter(|(owner, ..)| *owner == interface)
            .flat_map(|(_, _, _, methods)| *methods)
            .find(|(method, _)| *method == name)
            .map_or(0, |&(_, length)| length as usize);
        if arguments.len() < required {
            return Err(self.type_error(format!(
                "Failed to execute '{name}' on '{interface}': {required} argument{} required, but only {} present.",
                if required == 1 { "" } else { "s" },
                arguments.len()
            )));
        }
        match item {
            Item::Factory(storage) => self.call_idb_factory(&storage, name, arguments),
            Item::Request(request) => self.idb_request_member(&request, name),
            Item::Database(connection) => self.call_idb_database(&connection, name, arguments),
            Item::Transaction(transaction) => {
                self.call_idb_transaction(&transaction, name, arguments)
            }
            Item::View(View::Store(view)) => self.call_idb_store(&view, name, arguments),
            Item::View(View::Index(view)) => self.call_idb_index(&view, name, arguments),
            Item::Range(range) => self.idb_range_member(&range, name, arguments),
            Item::Cursor(cursor) => self.call_idb_cursor(&cursor, name, arguments),
            Item::Names(names) => match name {
                "length" => Ok(Value::Number(names.len() as f64)),
                "contains" => {
                    let wanted = self.coerce_string(argument(arguments, 0))?;
                    Ok(Value::Bool(names.contains(&wanted)))
                }
                _ => {
                    let index = self.coerce_number(argument(arguments, 0))?;
                    let index = if index.is_finite() {
                        index.trunc().rem_euclid(4_294_967_296.0)
                    } else {
                        0.0
                    };
                    Ok(names
                        .get(index as usize)
                        .map_or(Value::Null, |name| Value::String(name.as_str().into())))
                }
            },
            Item::Record(parts) => Ok(parts[match name {
                "key" => 0,
                "primaryKey" => 1,
                _ => 2,
            }]
            .clone()),
        }
    }

    fn idb_database_list(&self, entries: Vec<(String, u64)>) -> Value {
        let entries = entries
            .into_iter()
            .map(|(name, version)| {
                self.object_from_entries(vec![
                    ("name".to_string(), Value::String(name.into())),
                    ("version".to_string(), Value::Number(version as f64)),
                ])
            })
            .collect();
        Self::new_array(entries)
    }

    fn call_idb_factory(
        &mut self,
        storage: &StorageHandle,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        match name {
            "cmp" => {
                let one = self.idb_key(&argument(arguments, 0))?;
                let other = self.idb_key(&argument(arguments, 1))?;
                Ok(Value::Number(f64::from(one.cmp(&other) as i8)))
            }
            _ if self.has_opaque_origin() => {
                let denied = dom_exception(
                    "SecurityError",
                    &format!(
                        "Failed to execute '{name}' on 'IDBFactory': access to the Indexed Database API is denied in this context."
                    ),
                );
                match name {
                    "databases" => Ok(Value::Promise(self.rejected_promise_value(denied))),
                    _ => Err(self.throw_value(denied)),
                }
            }
            "databases" => {
                if let Some(remote) = &mut self.indexed_db.remote {
                    let promise = Self::pending_promise();
                    remote.list(self.bridge.as_ref().unwrap(), promise.clone());
                    self.schedule_indexed_db();
                    return Ok(Value::Promise(promise));
                }
                // without a file for them the host keeps the databases
                if storage.borrow().databases.directory().is_none()
                    && let Some(promise) = self.list_shared()
                {
                    return Ok(Value::Promise(promise));
                }
                let entries = storage.borrow().databases.listed();
                let values = self.idb_database_list(entries);
                Ok(Value::Promise(self.fulfilled_promise(values)))
            }
            _ => {
                let deletes = name == "deleteDatabase";
                let database = self.coerce_string(argument(arguments, 0))?;
                let version = match argument(arguments, 1) {
                    Value::Undefined => None,
                    _ if deletes => None,
                    version => {
                        let version = self.coerce_number(version)?.trunc();
                        if !(1.0..=MAX_VERSION).contains(&version) {
                            return Err(
                                self.type_error("The database version is outside the valid range")
                            );
                        }
                        Some(version as u64)
                    }
                };
                let request = self.idb_request(true, Value::Null, None);
                let ticket = Rc::new(());
                storage
                    .borrow_mut()
                    .databases
                    .queue
                    .push((database.clone(), Rc::downgrade(&ticket)));
                let object = request.object.clone();
                self.indexed_db.opens.push(Open {
                    request,
                    storage: storage.clone(),
                    name: database,
                    version,
                    deletes,
                    ticket,
                    phase: OpenPhase::Waiting,
                });
                self.schedule_indexed_db();
                Ok(Value::Object(object))
            }
        }
    }

    fn idb_request_member(
        &mut self,
        request: &RequestState,
        name: &str,
    ) -> Result<Value, ScriptError> {
        let outcome = request.outcome.borrow().clone();
        Ok(match name {
            "readyState" => {
                Value::String(if outcome.is_some() { "done" } else { "pending" }.into())
            }
            "source" => request.source.clone(),
            "transaction" => request
                .transaction
                .borrow()
                .clone()
                .map_or(Value::Null, Value::Object),
            _ => match (outcome, name) {
                (None, _) => {
                    return Err(
                        self.idb_failure("InvalidStateError", "The request has not finished")
                    );
                }
                (Some(Ok(value)), "result") | (Some(Err(value)), "error") => value,
                (Some(Err(_)), _) => Value::Undefined,
                (Some(Ok(_)), _) => Value::Null,
            },
        })
    }

    fn idb_store_names(database: &DatabaseData) -> Vec<String> {
        database
            .stores
            .iter()
            .map(|store| store.borrow().name.clone())
            .collect()
    }

    // the upgrade a schema change belongs to
    fn idb_upgrade(
        &mut self,
        connection: &ConnectionState,
    ) -> Result<Rc<TransactionState>, ScriptError> {
        let upgrade = connection.upgrade.borrow().upgrade();
        match upgrade.filter(|upgrade| upgrade.phase.get() != Phase::Finished) {
            None => Err(self.idb_failure(
                "InvalidStateError",
                "The database is not running a version change transaction",
            )),
            Some(upgrade) if upgrade.phase.get() != Phase::Active => Err(self.idb_inactive()),
            Some(upgrade) => Ok(upgrade),
        }
    }

    fn idb_inactive(&mut self) -> ScriptError {
        self.idb_failure("TransactionInactiveError", "The transaction is not active")
    }

    fn idb_path_argument(&mut self, value: Value) -> Result<KeyPath, ScriptError> {
        if let Value::Array(_) = value.resolve() {
            let mut paths = Vec::new();
            for path in self.iterate_to_vec(value)? {
                paths.push(self.coerce_string(path)?);
            }
            return Ok(KeyPath::Many(paths));
        }
        Ok(KeyPath::One(self.coerce_string(value)?))
    }

    fn call_idb_database(
        &mut self,
        connection: &Rc<ConnectionState>,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let database = connection.database.clone();
        match name {
            "name" => Ok(Value::String(database.borrow().name.as_str().into())),
            "version" => Ok(Value::Number(connection.version.get() as f64)),
            "objectStoreNames" => Ok(self.idb_names(Self::idb_store_names(&database.borrow()))),
            "close" => {
                connection.closed.set(true);
                connection.notices.borrow_mut().clear();
                self.schedule_indexed_db();
                Ok(Value::Undefined)
            }
            "createObjectStore" => {
                let name = self.coerce_string(argument(arguments, 0))?;
                let options = argument(arguments, 1);
                let (mut path, mut auto) = (None, false);
                if !matches!(options, Value::Undefined | Value::Null) {
                    match self.get_property(&options, "keyPath")? {
                        Value::Undefined | Value::Null => {}
                        value => path = Some(self.idb_path_argument(value)?),
                    }
                    auto = self.get_property(&options, "autoIncrement")?.truthy();
                }
                let upgrade = self.idb_upgrade(connection)?;
                if path.as_ref().is_some_and(|path| !path.is_valid()) {
                    return Err(self.idb_failure("SyntaxError", "The key path is not valid"));
                }
                if database.borrow().store(&name).is_some() {
                    return Err(self.idb_failure(
                        "ConstraintError",
                        "An object store with this name already exists",
                    ));
                }
                let plain = matches!(&path, None | Some(KeyPath::One(_)))
                    && path != Some(KeyPath::One(String::new()));
                if auto && !plain {
                    return Err(self.idb_failure(
                        "InvalidAccessError",
                        "A key generator needs a key path that is neither empty nor an array",
                    ));
                }
                let store = StoreData::new(name, path, auto);
                let mut stores = database.borrow().stores.clone();
                stores.push(store.clone());
                upgrade.core.change(Change::Stores(stores));
                Ok(Value::Object(self.idb_store_object(&upgrade, &store)))
            }
            "deleteObjectStore" => {
                let name = self.coerce_string(argument(arguments, 0))?;
                let upgrade = self.idb_upgrade(connection)?;
                let mut stores = database.borrow().stores.clone();
                let before = stores.len();
                stores.retain(|store| store.borrow().name != name);
                if stores.len() == before {
                    return Err(self.idb_missing_store());
                }
                upgrade.core.change(Change::Stores(stores));
                Ok(Value::Undefined)
            }
            _ => self.idb_begin(connection, arguments),
        }
    }

    fn idb_missing_store(&mut self) -> ScriptError {
        self.idb_failure("NotFoundError", "The object store was not found")
    }

    fn idb_begin(
        &mut self,
        connection: &Rc<ConnectionState>,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let names = argument(arguments, 0);
        let listed = !is_primitive(&names)
            && is_callable(&self.get_property(&names, symbol_key!(iterator))?);
        let mut wanted = Vec::new();
        for name in if listed {
            self.iterate_to_vec(names)?
        } else {
            vec![names]
        } {
            wanted.push(self.coerce_string(name)?);
        }
        let mode = match argument(arguments, 1) {
            Value::Undefined => "readonly".to_string(),
            mode => self.coerce_string(mode)?,
        };
        let mode = match mode.as_str() {
            "readonly" => Mode::ReadOnly,
            "readwrite" => Mode::ReadWrite,
            "versionchange" => Mode::Upgrade,
            _ => return Err(self.type_error(format!("'{mode}' is not a transaction mode"))),
        };
        let mut durability = "default".to_string();
        let options = argument(arguments, 2);
        if !matches!(options, Value::Undefined | Value::Null) {
            match self.get_property(&options, "durability")? {
                Value::Undefined => {}
                value => durability = self.coerce_string(value)?,
            }
            if !matches!(durability.as_str(), "default" | "strict" | "relaxed") {
                return Err(self.type_error(format!("'{durability}' is not a durability")));
            }
        }
        let upgrading = connection.upgrade.borrow().upgrade();
        if upgrading.is_some_and(|upgrade| upgrade.phase.get() != Phase::Finished) {
            return Err(self.idb_failure(
                "InvalidStateError",
                "A version change transaction is running",
            ));
        }
        if connection.closed.get() {
            return Err(self.idb_failure("InvalidStateError", "The connection is closing"));
        }
        let mut scope: Vec<StoreRef> = Vec::new();
        for name in &wanted {
            let store = connection.database.borrow().store(name);
            let Some(store) = store else {
                return Err(self.idb_missing_store());
            };
            if !scope.iter().any(|known| Rc::ptr_eq(known, &store)) {
                scope.push(store);
            }
        }
        if scope.is_empty() {
            return Err(self.idb_failure(
                "InvalidAccessError",
                "A transaction needs at least one object store",
            ));
        }
        if mode == Mode::Upgrade {
            return Err(self.type_error("A version change transaction cannot be asked for"));
        }
        let transaction = self.idb_transaction(connection, mode, scope, durability);
        transaction.phase.set(Phase::Active);
        self.indexed_db.fresh.push(transaction.clone());
        self.schedule_indexed_db();
        Ok(Value::Object(transaction.object.clone()))
    }

    fn idb_transaction(
        &mut self,
        connection: &Rc<ConnectionState>,
        mode: Mode,
        scope: Vec<StoreRef>,
        durability: String,
    ) -> Rc<TransactionState> {
        let (target, object) = self.idb_target("IDBTransaction");
        let transaction = Rc::new(TransactionState {
            target,
            object,
            connection: connection.clone(),
            core: Core::new(connection.database.clone(), mode, scope),
            durability,
            phase: Cell::new(Phase::Inactive),
            aborted: Cell::new(false),
            error: RefCell::new(Value::Null),
            old_version: connection.database.borrow().version,
            queue: RefCell::default(),
            stores: RefCell::default(),
        });
        transaction
            .object
            .borrow_mut()
            .set_class(Item::Transaction(transaction.clone()).class());
        connection.live.set(connection.live.get() + 1);
        self.indexed_db.transactions.push(transaction.clone());
        transaction
    }

    fn call_idb_transaction(
        &mut self,
        transaction: &Rc<TransactionState>,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let phase = transaction.phase.get();
        let ended = matches!(phase, Phase::Aborting | Phase::Finished);
        match name {
            "db" => Ok(Value::Object(transaction.connection.object.clone())),
            "durability" => Ok(Value::String(transaction.durability.as_str().into())),
            "error" => Ok(transaction.error.borrow().clone()),
            "mode" => Ok(Value::String(
                match transaction.core.mode {
                    Mode::ReadOnly => "readonly",
                    Mode::ReadWrite => "readwrite",
                    Mode::Upgrade => "versionchange",
                }
                .into(),
            )),
            "objectStoreNames" => {
                let names = if transaction.core.mode == Mode::Upgrade {
                    Self::idb_store_names(&transaction.core.database.borrow())
                } else {
                    transaction
                        .core
                        .scope
                        .iter()
                        .map(|store| store.borrow().name.clone())
                        .collect()
                };
                Ok(self.idb_names(names))
            }
            "objectStore" => {
                let name = self.coerce_string(argument(arguments, 0))?;
                if ended {
                    return Err(
                        self.idb_failure("InvalidStateError", "The transaction has finished")
                    );
                }
                let store = transaction.core.database.borrow().store(&name);
                let store = store.filter(|store| {
                    transaction.core.mode == Mode::Upgrade
                        || transaction
                            .core
                            .scope
                            .iter()
                            .any(|own| Rc::ptr_eq(own, store))
                });
                match store {
                    Some(store) => Ok(Value::Object(self.idb_store_object(transaction, &store))),
                    None => Err(self.idb_missing_store()),
                }
            }
            "abort" => {
                if ended || phase == Phase::Committing {
                    return Err(
                        self.idb_failure("InvalidStateError", "The transaction has finished")
                    );
                }
                self.idb_abort(transaction, Value::Null);
                Ok(Value::Undefined)
            }
            _ => {
                if phase != Phase::Active {
                    return Err(
                        self.idb_failure("InvalidStateError", "The transaction is not active")
                    );
                }
                transaction.phase.set(Phase::Committing);
                self.schedule_indexed_db();
                Ok(Value::Undefined)
            }
        }
    }

    fn idb_store_object(
        &mut self,
        transaction: &Rc<TransactionState>,
        store: &StoreRef,
    ) -> ObjectHandle {
        let known = transaction
            .stores
            .borrow()
            .iter()
            .find(|(known, _)| Rc::ptr_eq(known, store))
            .map(|(_, object)| object.clone());
        if let Some(known) = known {
            return known;
        }
        let object = self.idb_object("IDBObjectStore", ObjectClass::Ordinary);
        let view = Rc::new(StoreView {
            object: object.clone(),
            store: store.clone(),
            transaction: transaction.clone(),
            path: path_value(store.borrow().path.as_ref()),
            indexes: RefCell::default(),
        });
        object
            .borrow_mut()
            .set_class(Item::View(View::Store(view)).class());
        transaction
            .stores
            .borrow_mut()
            .push((store.clone(), object.clone()));
        object
    }

    fn idb_index_object(&mut self, view: &Rc<StoreView>, index: &IndexRef) -> ObjectHandle {
        let known = view
            .indexes
            .borrow()
            .iter()
            .find(|(known, _)| Rc::ptr_eq(known, index))
            .map(|(_, object)| object.clone());
        if let Some(known) = known {
            return known;
        }
        let object = self.idb_object("IDBIndex", ObjectClass::Ordinary);
        let item = Rc::new(IndexView {
            object: object.clone(),
            index: index.clone(),
            store: view.clone(),
            path: path_value(Some(&index.borrow().path)),
        });
        object
            .borrow_mut()
            .set_class(Item::View(View::Index(item)).class());
        view.indexes
            .borrow_mut()
            .push((index.clone(), object.clone()));
        object
    }

    // the checks every request starts with
    fn idb_usable(&mut self, view: &View, writes: bool) -> Result<(), ScriptError> {
        if view.is_deleted() {
            return Err(
                self.idb_failure("InvalidStateError", "The object store or index was deleted")
            );
        }
        let transaction = &view.store().transaction;
        if transaction.phase.get() != Phase::Active {
            return Err(self.idb_inactive());
        }
        if writes && transaction.core.mode == Mode::ReadOnly {
            return Err(self.idb_failure("ReadOnlyError", "The transaction is read-only"));
        }
        Ok(())
    }

    fn idb_key(&mut self, value: &Value) -> Result<Key, ScriptError> {
        let cloned = match self.clone_for_storage(value) {
            Ok(cloned) => cloned,
            Err(error) if self.pending_exception.is_some() => return Err(error),
            Err(_) => CloneValue::Undefined,
        };
        Key::from_clone(&cloned)
            .ok_or_else(|| self.idb_failure("DataError", "The parameter is not a valid key"))
    }

    fn idb_range_of(value: &Value) -> Option<Rc<KeyRange>> {
        match value.resolve() {
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::IndexedDb(item) => match &**item {
                    Item::Range(range) => Some(range.clone()),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        }
    }

    // a key range, or the range of one key; without one, every key where that is allowed
    fn idb_query(&mut self, value: &Value, optional: bool) -> Result<KeyRange, ScriptError> {
        if let Some(range) = Self::idb_range_of(value) {
            return Ok((*range).clone());
        }
        if optional && matches!(value, Value::Undefined | Value::Null) {
            return Ok(KeyRange::ALL);
        }
        self.idb_key(value).map(KeyRange::only)
    }

    fn idb_count(&mut self, value: Value, least: f64) -> Result<Option<usize>, ScriptError> {
        if matches!(value, Value::Undefined) {
            return Ok(None);
        }
        let count = self.coerce_number(value)?.trunc();
        if !(least..=4_294_967_295.0).contains(&count) {
            return Err(self.type_error("The count is outside the valid range"));
        }
        Ok(Some(count as usize))
    }

    fn idb_direction(&mut self, value: Value) -> Result<Direction, ScriptError> {
        if matches!(value, Value::Undefined) {
            return Ok(FORWARD);
        }
        let name = self.coerce_string(value)?;
        Direction::parse(&name)
            .ok_or_else(|| self.type_error(format!("'{name}' is not a cursor direction")))
    }

    fn idb_result(
        &self,
        source: &Source,
        (key, primary): &Pair,
        wanted: Wanted,
    ) -> Result<Value, Value> {
        Ok(match wanted {
            Wanted::Value => read_value(source, primary)?,
            Wanted::Key => primary.to_value(),
            Wanted::Record => {
                let parts = [
                    key.to_value(),
                    primary.to_value(),
                    read_value(source, primary)?,
                ];
                let record = Item::Record(Rc::new(parts));
                Value::Object(self.idb_object("IDBRecord", record.class()))
            }
        })
    }

    // the reads a store and an index share
    fn idb_read(
        &mut self,
        view: View,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        self.idb_usable(&view, false)?;
        let transaction = view.store().transaction.clone();
        let object = view.object().clone();
        let source = view.source();
        let query = argument(arguments, 0);
        match name {
            "count" => {
                let range = self.idb_query(&query, true)?;
                Ok(self.idb_enqueue(&transaction, &object, move |_, _| {
                    Ok(Value::Number(source.count(&range) as f64))
                }))
            }
            "get" | "getKey" => {
                let range = self.idb_query(&query, false)?;
                let wanted = if name == "get" {
                    Wanted::Value
                } else {
                    Wanted::Key
                };
                Ok(self.idb_enqueue(&transaction, &object, move |runtime, _| {
                    match source.seek(&range, FORWARD, None, None) {
                        Some(pair) => runtime.idb_result(&source, &pair, wanted),
                        None => Ok(Value::Undefined),
                    }
                }))
            }
            "getAll" | "getAllKeys" | "getAllRecords" => {
                let wanted = match name {
                    "getAll" => Wanted::Value,
                    "getAllKeys" => Wanted::Key,
                    _ => Wanted::Record,
                };
                let options = wanted == Wanted::Record || self.idb_is_options(&query);
                let (range, count, direction) = if !options {
                    let count = self.idb_count(argument(arguments, 1), 0.0)?;
                    (self.idb_query(&query, true)?, count, FORWARD)
                } else if matches!(query, Value::Undefined | Value::Null) {
                    (KeyRange::ALL, None, FORWARD)
                } else if is_primitive(&query) {
                    return Err(self.type_error("The options are not an object"));
                } else {
                    let count = self.get_property(&query, "count")?;
                    let count = self.idb_count(count, 0.0)?;
                    let direction = self.get_property(&query, "direction")?;
                    let direction = self.idb_direction(direction)?;
                    let range = self.get_property(&query, "query")?;
                    (self.idb_query(&range, true)?, count, direction)
                };
                let limit = count.filter(|&count| count > 0).unwrap_or(usize::MAX);
                Ok(self.idb_enqueue(&transaction, &object, move |runtime, _| {
                    let mut found = Vec::new();
                    let mut position = None;
                    while found.len() < limit {
                        position = source.seek(&range, direction, position.as_ref(), None);
                        let Some(pair) = &position else {
                            break;
                        };
                        found.push(runtime.idb_result(&source, pair, wanted)?);
                    }
                    Ok(Self::new_array(found))
                }))
            }
            _ => {
                let range = self.idb_query(&query, true)?;
                let direction = self.idb_direction(argument(arguments, 1))?;
                let with_value = name == "openCursor";
                let request = self.idb_request(
                    false,
                    Value::Object(object),
                    Some(transaction.object.clone()),
                );
                let cursor = self.idb_object(
                    if with_value {
                        "IDBCursorWithValue"
                    } else {
                        "IDBCursor"
                    },
                    ObjectClass::Ordinary,
                );
                let state = Rc::new(CursorState {
                    object: cursor.clone(),
                    view,
                    request: request.clone(),
                    range,
                    direction,
                    with_value,
                    position: RefCell::default(),
                    shown: RefCell::new([Value::Undefined, Value::Undefined, Value::Undefined]),
                    ready: Cell::new(false),
                });
                cursor
                    .borrow_mut()
                    .set_class(Item::Cursor(state.clone()).class());
                *request.cursor.borrow_mut() = Some(cursor);
                let object = request.object.clone();
                self.idb_move_cursor(state, 1, None);
                Ok(Value::Object(object))
            }
        }
    }

    // getAll takes a query and a count, or an object with both
    fn idb_is_options(&mut self, value: &Value) -> bool {
        if is_primitive(value) || Self::idb_range_of(value).is_some() {
            return false;
        }
        !matches!(
            clone_in(value, CloneContext::new(MAX_IDB_VALUE_BYTES)),
            Ok(CloneValue::Array(_)
                | CloneValue::SparseArray { .. }
                | CloneValue::Graph { .. }
                | CloneValue::Date(_)
                | CloneValue::Bytes(_)
                | CloneValue::TypedArray(..)
                | CloneValue::TypedView { .. }
                | CloneValue::DataView { .. })
        )
    }

    fn idb_move_cursor(
        &mut self,
        cursor: Rc<CursorState>,
        steps: usize,
        target: Option<(Key, Option<Key>)>,
    ) {
        cursor.ready.set(false);
        cursor.request.outcome.take();
        let transaction = cursor.view.store().transaction.clone();
        let request = cursor.request.clone();
        let operation: Operation = Box::new(move |_, _| {
            let source = cursor.view.source();
            let mut target = target;
            for _ in 0..steps {
                let next = source.seek(
                    &cursor.range,
                    cursor.direction,
                    cursor.position.borrow().as_ref(),
                    target.take(),
                );
                let ended = next.is_none();
                *cursor.position.borrow_mut() = next;
                if ended {
                    break;
                }
            }
            let position = cursor.position.borrow().clone();
            let Some((key, primary)) = position else {
                *cursor.shown.borrow_mut() = [Value::Undefined, Value::Undefined, Value::Undefined];
                return Ok(Value::Null);
            };
            let value = if cursor.with_value {
                read_value(&source, &primary)?
            } else {
                Value::Undefined
            };
            *cursor.shown.borrow_mut() = [key.to_value(), primary.to_value(), value];
            cursor.ready.set(true);
            Ok(Value::Object(cursor.object.clone()))
        });
        transaction.enqueue(Some(request), operation);
        self.schedule_indexed_db();
    }

    fn call_idb_store(
        &mut self,
        view: &Rc<StoreView>,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let store = view.store.clone();
        let transaction = view.transaction.clone();
        let shared = View::Store(view.clone());
        match name {
            "name" => Ok(Value::String(store.borrow().name.as_str().into())),
            "autoIncrement" => Ok(Value::Bool(store.borrow().auto)),
            "keyPath" => Ok(view.path.clone()),
            "transaction" => Ok(Value::Object(transaction.object.clone())),
            "indexNames" => {
                let names = store
                    .borrow()
                    .indexes
                    .iter()
                    .map(|index| index.borrow().name.clone())
                    .collect();
                Ok(self.idb_names(names))
            }
            "name=" => {
                let name = self.coerce_string(argument(arguments, 0))?;
                self.idb_schema_change(&shared)?;
                if store.borrow().name == name {
                    return Ok(Value::Undefined);
                }
                if transaction.core.database.borrow().store(&name).is_some() {
                    return Err(self.idb_failure(
                        "ConstraintError",
                        "An object store with this name already exists",
                    ));
                }
                transaction.core.change(Change::StoreName(store, name));
                Ok(Value::Undefined)
            }
            "add" | "put" => {
                let key = argument(arguments, 1);
                self.idb_store_value(
                    &shared,
                    &shared.object().clone(),
                    argument(arguments, 0),
                    (!matches!(key, Value::Undefined)).then_some(key),
                    name == "put",
                )
            }
            "delete" => {
                self.idb_usable(&shared, true)?;
                let range = self.idb_query(&argument(arguments, 0), false)?;
                Ok(
                    self.idb_enqueue(&transaction, &view.object, move |_, core| {
                        core.remove_range(&store, &range);
                        Ok(Value::Undefined)
                    }),
                )
            }
            "clear" => {
                self.idb_usable(&shared, true)?;
                Ok(
                    self.idb_enqueue(&transaction, &view.object, move |_, core| {
                        core.clear(&store);
                        Ok(Value::Undefined)
                    }),
                )
            }
            "index" => {
                let name = self.coerce_string(argument(arguments, 0))?;
                if view.is_deleted()
                    || matches!(transaction.phase.get(), Phase::Aborting | Phase::Finished)
                {
                    return Err(self.idb_failure(
                        "InvalidStateError",
                        "The object store was deleted or its transaction has finished",
                    ));
                }
                let index = Self::idb_find_index(&store, &name);
                match index {
                    Some(index) => Ok(Value::Object(self.idb_index_object(view, &index))),
                    None => Err(self.idb_failure("NotFoundError", "The index was not found")),
                }
            }
            "createIndex" => {
                let name = self.coerce_string(argument(arguments, 0))?;
                let path = self.idb_path_argument(argument(arguments, 1))?;
                let options = argument(arguments, 2);
                let (mut unique, mut multi) = (false, false);
                if !matches!(options, Value::Undefined | Value::Null) {
                    multi = self.get_property(&options, "multiEntry")?.truthy();
                    unique = self.get_property(&options, "unique")?.truthy();
                }
                self.idb_schema_change(&shared)?;
                if Self::idb_find_index(&store, &name).is_some() {
                    return Err(self
                        .idb_failure("ConstraintError", "An index with this name already exists"));
                }
                if !path.is_valid() {
                    return Err(self.idb_failure("SyntaxError", "The key path is not valid"));
                }
                if multi && matches!(path, KeyPath::Many(_)) {
                    return Err(self.idb_failure(
                        "InvalidAccessError",
                        "A multiEntry index cannot have an array key path",
                    ));
                }
                let index = Rc::new(RefCell::new(IndexData {
                    name,
                    path,
                    unique,
                    multi,
                    entries: None,
                }));
                let mut indexes = store.borrow().indexes.clone();
                indexes.push(index.clone());
                transaction
                    .core
                    .change(Change::Indexes(store.clone(), indexes));
                let built = index.clone();
                transaction.enqueue(
                    None,
                    Box::new(move |_, core| {
                        core.build(&store, &built)
                            .map(|()| Value::Undefined)
                            .map_err(exception)
                    }),
                );
                self.schedule_indexed_db();
                Ok(Value::Object(self.idb_index_object(view, &index)))
            }
            "deleteIndex" => {
                let name = self.coerce_string(argument(arguments, 0))?;
                self.idb_schema_change(&shared)?;
                let mut indexes = store.borrow().indexes.clone();
                let before = indexes.len();
                indexes.retain(|index| index.borrow().name != name);
                if indexes.len() == before {
                    return Err(self.idb_failure("NotFoundError", "The index was not found"));
                }
                transaction.core.change(Change::Indexes(store, indexes));
                Ok(Value::Undefined)
            }
            _ => self.idb_read(shared, name, arguments),
        }
    }

    fn idb_find_index(store: &StoreRef, name: &str) -> Option<IndexRef> {
        store
            .borrow()
            .indexes
            .iter()
            .find(|index| index.borrow().name == name)
            .cloned()
    }

    fn idb_schema_change(&mut self, view: &View) -> Result<(), ScriptError> {
        if view.store().transaction.core.mode != Mode::Upgrade {
            return Err(self.idb_failure(
                "InvalidStateError",
                "The database is not running a version change transaction",
            ));
        }
        self.idb_usable(view, false)
    }

    // add, put and a cursor's update; source is what the request reports
    fn idb_store_value(
        &mut self,
        view: &View,
        source: &ObjectHandle,
        value: Value,
        key: Option<Value>,
        overwrite: bool,
    ) -> Result<Value, ScriptError> {
        self.idb_usable(view, true)?;
        let transaction = view.store().transaction.clone();
        let store = view.store().store.clone();
        let (path, auto) = {
            let data = store.borrow();
            (data.path.clone(), data.auto)
        };
        if path.is_some() && key.is_some() {
            return Err(self.idb_failure(
                "DataError",
                "The object store uses in-line keys and a key was given",
            ));
        }
        if path.is_none() && !auto && key.is_none() {
            return Err(self.idb_failure(
                "DataError",
                "The object store needs a key and none was given",
            ));
        }
        let mut key = key.map(|key| self.idb_key(&key)).transpose()?;
        // getters that run during the clone find the transaction inactive
        transaction.phase.set(Phase::Inactive);
        let cloned = self.clone_for_storage(&value);
        if transaction.phase.get() == Phase::Inactive {
            transaction.phase.set(Phase::Active);
        }
        let mut cloned = cloned?;
        let Ok(bytes) = data::encode(&cloned) else {
            return Err(self.idb_failure("DataCloneError", "The value could not be stored"));
        };
        if let Some(path) = &path {
            match path.key(&cloned) {
                Err(()) => {
                    return Err(self
                        .idb_failure("DataError", "The value at the key path is not a valid key"));
                }
                Ok(None) if !auto => {
                    return Err(
                        self.idb_failure("DataError", "The value has no key at the key path")
                    );
                }
                Ok(None) if !path.can_inject(&cloned) => {
                    return Err(self.idb_failure(
                        "DataError",
                        "A generated key cannot be written into the value",
                    ));
                }
                Ok(found) => key = found,
            }
        }
        Ok(self.idb_enqueue(&transaction, source, move |_, core| {
            core.put(&store, key, &mut cloned, bytes, overwrite)
                .map(|key| key.to_value())
                .map_err(exception)
        }))
    }

    fn call_idb_index(
        &mut self,
        view: &Rc<IndexView>,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let index = view.index.clone();
        let shared = View::Index(view.clone());
        match name {
            "name" => Ok(Value::String(index.borrow().name.as_str().into())),
            "keyPath" => Ok(view.path.clone()),
            "multiEntry" => Ok(Value::Bool(index.borrow().multi)),
            "unique" => Ok(Value::Bool(index.borrow().unique)),
            "objectStore" => Ok(Value::Object(view.store.object.clone())),
            "name=" => {
                let name = self.coerce_string(argument(arguments, 0))?;
                self.idb_schema_change(&shared)?;
                if index.borrow().name == name {
                    return Ok(Value::Undefined);
                }
                if Self::idb_find_index(&view.store.store, &name).is_some() {
                    return Err(self
                        .idb_failure("ConstraintError", "An index with this name already exists"));
                }
                view.store
                    .transaction
                    .core
                    .change(Change::IndexName(index, name));
                Ok(Value::Undefined)
            }
            _ => self.idb_read(shared, name, arguments),
        }
    }

    fn call_idb_cursor(
        &mut self,
        cursor: &Rc<CursorState>,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        match name {
            "direction" => return Ok(Value::String(cursor.direction.name().into())),
            "key" => return Ok(cursor.shown.borrow()[0].clone()),
            "primaryKey" => return Ok(cursor.shown.borrow()[1].clone()),
            "value" => return Ok(cursor.shown.borrow()[2].clone()),
            "request" => return Ok(Value::Object(cursor.request.object.clone())),
            "source" => return Ok(Value::Object(cursor.view.object().clone())),
            _ => {}
        }
        let writes = matches!(name, "delete" | "update");
        let steps = if name == "advance" {
            self.idb_count(argument(arguments, 0), 1.0)?
                .ok_or_else(|| self.type_error("The count is outside the valid range"))?
        } else {
            1
        };
        self.idb_usable(&cursor.view, writes)?;
        let by_primary = name == "continuePrimaryKey";
        if by_primary && (matches!(cursor.view, View::Store(_)) || cursor.direction.unique) {
            return Err(self.idb_failure(
                "InvalidAccessError",
                "Only a cursor over every record of an index can continue to a primary key",
            ));
        }
        let position = cursor.position.borrow().clone();
        let position = position.filter(|_| cursor.ready.get());
        let Some((at, primary)) = position else {
            return Err(self.idb_failure(
                "InvalidStateError",
                "The cursor is being iterated or has iterated past its end",
            ));
        };
        if writes && !cursor.with_value {
            return Err(self.idb_failure("InvalidStateError", "The cursor is a key cursor"));
        }
        match name {
            "delete" => {
                let store = cursor.view.store().store.clone();
                let transaction = cursor.view.store().transaction.clone();
                Ok(
                    self.idb_enqueue(&transaction, &cursor.object, move |_, core| {
                        core.remove(&store, &primary);
                        Ok(Value::Undefined)
                    }),
                )
            }
            "update" => {
                let path = cursor.view.store().store.borrow().path.clone();
                let value = argument(arguments, 0);
                let Some(path) = path else {
                    let key = primary.to_value();
                    return self.idb_store_value(
                        &cursor.view,
                        &cursor.object,
                        value,
                        Some(key),
                        true,
                    );
                };
                // clone once here, so the key that is checked is the one that is stored
                let cloned = self.clone_for_storage(&value)?;
                if path.key(&cloned) != Ok(Some(primary)) {
                    return Err(
                        self.idb_failure("DataError", "The value's key differs from the cursor's")
                    );
                }
                let value = cloned.into_value()?;
                self.idb_store_value(&cursor.view, &cursor.object, value, None, true)
            }
            _ => {
                let key = argument(arguments, 0);
                let key = match key {
                    Value::Undefined if !by_primary => None,
                    key if name != "advance" => Some(self.idb_key(&key)?),
                    _ => None,
                };
                let target = if by_primary {
                    Some(self.idb_key(&argument(arguments, 1))?)
                } else {
                    None
                };
                if let Some(key) = &key {
                    let order = match &target {
                        Some(target) => (key, target).cmp(&(&at, &primary)),
                        None => key.cmp(&at),
                    };
                    let wanted = if cursor.direction.reverse {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Greater
                    };
                    if order != wanted {
                        return Err(self.idb_failure(
                            "DataError",
                            "The key is not past the cursor's position",
                        ));
                    }
                }
                self.idb_move_cursor(cursor.clone(), steps, key.map(|key| (key, target)));
                Ok(Value::Undefined)
            }
        }
    }

    fn idb_make_range(&mut self, name: &str, arguments: &[Value]) -> Result<Value, ScriptError> {
        let required = if name == "bound" { 2 } else { 1 };
        if arguments.len() < required {
            return Err(self.type_error(format!(
                "Failed to execute '{name}' on 'IDBKeyRange': not enough arguments"
            )));
        }
        let first = self.idb_key(&argument(arguments, 0))?;
        let open = argument(arguments, 1).truthy();
        let range = match name {
            "only" => KeyRange::only(first),
            "lowerBound" => KeyRange {
                lower: Some(first),
                lower_open: open,
                ..KeyRange::ALL
            },
            "upperBound" => KeyRange {
                upper: Some(first),
                upper_open: open,
                ..KeyRange::ALL
            },
            _ => {
                let upper = self.idb_key(&argument(arguments, 1))?;
                let lower_open = argument(arguments, 2).truthy();
                let upper_open = argument(arguments, 3).truthy();
                if first > upper || (first == upper && (lower_open || upper_open)) {
                    return Err(self.idb_failure(
                        "DataError",
                        "The lower key is past the upper key, or the range is empty",
                    ));
                }
                KeyRange {
                    lower: Some(first),
                    upper: Some(upper),
                    lower_open,
                    upper_open,
                }
            }
        };
        let range = Item::Range(Rc::new(range)).class();
        Ok(Value::Object(self.idb_object("IDBKeyRange", range)))
    }

    fn idb_range_member(
        &mut self,
        range: &KeyRange,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let bound = |key: &Option<Key>| key.as_ref().map_or(Value::Undefined, Key::to_value);
        Ok(match name {
            "lower" => bound(&range.lower),
            "upper" => bound(&range.upper),
            "lowerOpen" => Value::Bool(range.lower_open),
            "upperOpen" => Value::Bool(range.upper_open),
            _ => {
                let key = self.idb_key(&argument(arguments, 0))?;
                Value::Bool(range.includes(&key))
            }
        })
    }

    fn schedule_indexed_db(&mut self) {
        if std::mem::replace(&mut self.indexed_db.scheduled, true) {
            return;
        }
        let delay = u64::from(self.indexed_db.tick >= (self.clock, STEPS_PER_TICK));
        self.schedule_native_task(Native::IndexedDb("", "step"));
        if let Some(task) = self.tasks.last_mut() {
            task.due += delay;
        }
    }

    // what this page waits for can also be settled by another page of its origin
    pub(super) fn wake_indexed_db(&mut self) {
        if self.indexed_db.is_busy() {
            self.schedule_indexed_db();
        }
    }

    fn run_indexed_db(&mut self) -> Result<Value, ScriptError> {
        self.indexed_db.scheduled = false;
        self.indexed_db.settle();
        if self.indexed_db.tick.0 != self.clock {
            self.indexed_db.tick = (self.clock, 0);
        }
        // a page that asks again in every answer still lets the clock move on
        while self.indexed_db.tick.1 < STEPS_PER_TICK {
            self.indexed_db.tick.1 += 1;
            if !self.step_indexed_db()? {
                return Ok(Value::Undefined);
            }
        }
        self.schedule_indexed_db();
        Ok(Value::Undefined)
    }

    // one turn for each notice, transaction and open request; false when all of them wait
    fn step_indexed_db(&mut self) -> Result<bool, ScriptError> {
        let mut moved = self.remote_database_lists();
        self.indexed_db
            .connections
            .retain(|connection| connection.strong_count() > 0);
        let connections: Vec<_> = self
            .indexed_db
            .connections
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for connection in connections {
            let notice = {
                let notices = connection.notices.borrow();
                notices.first().copied()
            };
            if let Some((old, new)) = notice {
                moved = true;
                self.idb_version_event("versionchange", connection.target, old, new)?;
                // closing in the listener already cleared them
                if !connection.notices.borrow().is_empty() {
                    connection.notices.borrow_mut().remove(0);
                }
            }
        }
        for transaction in self.indexed_db.transactions.clone() {
            moved |= self.step_idb_transaction(&transaction)?;
        }
        let waiting: Vec<Rc<()>> = self
            .indexed_db
            .opens
            .iter()
            .map(|open| open.ticket.clone())
            .collect();
        for ticket in waiting {
            moved |= self.step_idb_open(&ticket)?;
        }
        self.release_databases();
        self.release_shared();
        Ok(moved)
    }

    fn idb_version_event(
        &mut self,
        event_type: &str,
        target: u32,
        old: u64,
        new: Option<u64>,
    ) -> Result<(), ScriptError> {
        let event = self.new_event(
            "IDBVersionChangeEvent",
            event_type.to_string(),
            false,
            false,
            false,
            true,
        );
        event.set_field("oldVersion", Value::Number(old as f64));
        event.set_field(
            "newVersion",
            new.map_or(Value::Null, |new| Value::Number(new as f64)),
        );
        event.set_field("dataLoss", Value::String("none".into()));
        self.dispatch(&event, ListenerTarget::Object(target))?;
        self.drain_microtasks()
    }

    // fires at a request or transaction and reports whether a listener canceled it
    fn idb_event(&mut self, event_type: &str, target: u32) -> Result<bool, ScriptError> {
        let fails = event_type == "error";
        let bubbles = fails || event_type == "abort";
        let event = self.new_event("Event", event_type.to_string(), bubbles, fails, false, true);
        self.dispatch(&event, ListenerTarget::Object(target))?;
        self.drain_microtasks()?;
        Ok(event.canceled())
    }

    fn step_idb_transaction(
        &mut self,
        transaction: &Rc<TransactionState>,
    ) -> Result<bool, ScriptError> {
        let phase = transaction.phase.get();
        if phase == Phase::Aborting {
            let queued = transaction.queue.borrow_mut().pop_front();
            match queued {
                Some(Queued {
                    request: Some(request),
                    ..
                }) => {
                    let error = exception(("AbortError", "The transaction was aborted"));
                    *request.outcome.borrow_mut() = Some(Err(error));
                    self.idb_event("error", request.target)?;
                }
                Some(_) => {}
                None => self.idb_end(transaction, "abort")?,
            }
            return Ok(true);
        }
        if !matches!(phase, Phase::Inactive | Phase::Committing) || !transaction.core.can_run() {
            return Ok(false);
        }
        if let Some(remote) = &mut self.indexed_db.remote {
            match remote.begin(self.bridge.as_ref().unwrap(), transaction) {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(error) => {
                    self.idb_abort(transaction, exception(error));
                    return Ok(true);
                }
            }
        }
        match self.begin_shared(transaction) {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(error) => {
                self.idb_abort(transaction, exception(error));
                return Ok(true);
            }
        }
        let queued = transaction.queue.borrow_mut().pop_front();
        let Some(Queued { request, operation }) = queued else {
            if let Some(remote) = &mut self.indexed_db.remote {
                transaction.phase.set(Phase::Committing);
                match remote.commit(self.bridge.as_ref().unwrap(), transaction) {
                    Ok(true) => {}
                    Ok(false) => return Ok(false),
                    Err(error) => {
                        self.idb_abort(transaction, exception(error));
                        return Ok(true);
                    }
                }
            }
            transaction.core.commit(self.indexed_db.remote.is_none());
            self.idb_end(transaction, "complete")?;
            return Ok(true);
        };
        let outcome = operation(self, &transaction.core);
        let Some(request) = request else {
            if let Err(error) = outcome {
                self.idb_abort(transaction, error);
            }
            return Ok(true);
        };
        let error = outcome.as_ref().err().cloned();
        *request.outcome.borrow_mut() = Some(outcome);
        let thrown = self.indexed_db.thrown;
        if phase == Phase::Inactive {
            transaction.phase.set(Phase::Active);
        }
        let event_type = if error.is_some() { "error" } else { "success" };
        let canceled = self.idb_event(event_type, request.target)?;
        if transaction.phase.get() == Phase::Active {
            transaction.phase.set(Phase::Inactive);
        }
        if matches!(transaction.phase.get(), Phase::Inactive | Phase::Committing) {
            if self.indexed_db.thrown != thrown {
                let error = exception(("AbortError", "An event listener threw"));
                self.idb_abort(transaction, error);
            } else if let Some(error) = error
                && !canceled
            {
                self.idb_abort(transaction, error);
            }
        }
        Ok(true)
    }

    fn idb_abort(&mut self, transaction: &Rc<TransactionState>, error: Value) {
        transaction.phase.set(Phase::Aborting);
        transaction.aborted.set(true);
        *transaction.error.borrow_mut() = error;
        transaction.core.roll_back();
        if transaction.core.mode == Mode::Upgrade {
            transaction.connection.version.set(transaction.old_version);
        }
        self.schedule_indexed_db();
    }

    fn idb_end(
        &mut self,
        transaction: &Rc<TransactionState>,
        event_type: &str,
    ) -> Result<(), ScriptError> {
        if let Some(remote) = &mut self.indexed_db.remote {
            remote.finish(self.bridge.as_ref().unwrap(), transaction);
        }
        self.finish_shared(transaction);
        transaction.phase.set(Phase::Finished);
        let connection = &transaction.connection;
        connection.live.set(connection.live.get().saturating_sub(1));
        let outcome = self.idb_event(event_type, transaction.target);
        self.indexed_db
            .transactions
            .retain(|other| !Rc::ptr_eq(other, transaction));
        outcome.map(|_| ())
    }

    fn step_idb_open(&mut self, ticket: &Rc<()>) -> Result<bool, ScriptError> {
        let Some(index) = self
            .indexed_db
            .opens
            .iter()
            .position(|open| Rc::ptr_eq(&open.ticket, ticket))
        else {
            return Ok(false);
        };
        let open = &self.indexed_db.opens[index];
        let request = open.request.clone();
        let storage = open.storage.clone();
        let name = open.name.clone();
        let (version, deletes) = (open.version, open.deletes);
        match &open.phase {
            OpenPhase::Waiting => {
                if !storage.borrow_mut().databases.is_turn(&name, ticket) {
                    return Ok(false);
                }
                if let Some(moved) = self.poll_database_open(index)? {
                    return Ok(moved);
                }
                if let Some(moved) = self.poll_shared_open(index)? {
                    return Ok(moved);
                }
                let found = storage.borrow_mut().databases.find(&name);
                let Ok(database) = found else {
                    let error = ("UnknownError", "The database could not be read");
                    self.idb_finish_open(index, Err(exception(error)));
                    self.idb_event("error", request.target)?;
                    return Ok(true);
                };
                if deletes && database.is_none() {
                    self.idb_finish_open(index, Ok(Value::Undefined));
                    self.idb_version_event("success", request.target, 0, None)?;
                    return Ok(true);
                }
                let database = database.unwrap_or_else(|| {
                    let database = DatabaseData::new(name.clone());
                    storage
                        .borrow_mut()
                        .databases
                        .open
                        .insert(name, database.clone());
                    database
                });
                let old = database.borrow().version;
                let new = (!deletes).then(|| version.unwrap_or(old.max(1)));
                if new.is_some_and(|new| new < old) {
                    let error = exception((
                        "VersionError",
                        "The requested version is lower than the existing version",
                    ));
                    self.idb_finish_open(index, Err(error));
                    self.idb_event("error", request.target)?;
                    return Ok(true);
                }
                if new == Some(old) {
                    let connection = self.idb_connect(&database);
                    self.idb_finish_open(index, Ok(Value::Object(connection.object.clone())));
                    self.idb_event("success", request.target)?;
                    return Ok(true);
                }
                for connection in live_connections(&database) {
                    if !connection.closed.get() {
                        connection.notices.borrow_mut().push((old, new));
                    }
                }
                self.indexed_db.opens[index].phase = OpenPhase::Closing {
                    old,
                    new,
                    blocked: false,
                };
                Ok(true)
            }
            &OpenPhase::Closing { old, new, blocked } => {
                let database = storage.borrow().databases.open.get(&name).cloned();
                let Some(database) = database else {
                    return Ok(false);
                };
                let open = live_connections(&database);
                if !open.is_empty() {
                    let unheard = open
                        .iter()
                        .any(|connection| !connection.notices.borrow().is_empty());
                    if blocked || unheard {
                        return Ok(false);
                    }
                    if let OpenPhase::Closing { blocked, .. } =
                        &mut self.indexed_db.opens[index].phase
                    {
                        *blocked = true;
                    }
                    self.idb_version_event("blocked", request.target, old, new)?;
                    return Ok(true);
                }
                if let Some(moved) = self.poll_database_open(index)? {
                    return Ok(moved);
                }
                if let Some(moved) = self.poll_shared_open(index)? {
                    return Ok(moved);
                }
                let Some(new) = new else {
                    {
                        let mut storage = storage.borrow_mut();
                        storage.databases.open.remove(&name);
                        if self.indexed_db.remote.is_none() {
                            storage.databases.deleted.borrow_mut().push(name.clone());
                        }
                    }
                    self.shared_deletion(&name);
                    self.idb_finish_open(index, Ok(Value::Undefined));
                    self.idb_version_event("success", request.target, old, None)?;
                    return Ok(true);
                };
                let database = storage.borrow().databases.open[&name].clone();
                let connection = self.idb_connect(&database);
                let transaction = self.idb_transaction(
                    &connection,
                    Mode::Upgrade,
                    Vec::new(),
                    "default".to_string(),
                );
                if let Some(remote) = &mut self.indexed_db.remote {
                    remote.begin_upgrade(&transaction);
                }
                self.begin_shared_upgrade(&transaction);
                transaction.core.change(Change::Version(new));
                connection.version.set(new);
                *connection.upgrade.borrow_mut() = Rc::downgrade(&transaction);
                *request.transaction.borrow_mut() = Some(transaction.object.clone());
                *request.outcome.borrow_mut() = Some(Ok(Value::Object(connection.object.clone())));
                self.indexed_db.opens[index].phase = OpenPhase::Upgrading(transaction.clone());
                let thrown = self.indexed_db.thrown;
                transaction.phase.set(Phase::Active);
                self.idb_version_event("upgradeneeded", request.target, old, Some(new))?;
                if transaction.phase.get() == Phase::Active {
                    transaction.phase.set(Phase::Inactive);
                }
                if self.indexed_db.thrown != thrown
                    && matches!(transaction.phase.get(), Phase::Inactive | Phase::Committing)
                {
                    let error = exception(("AbortError", "An event listener threw"));
                    self.idb_abort(&transaction, error);
                }
                Ok(true)
            }
            OpenPhase::Upgrading(transaction) => {
                if transaction.phase.get() != Phase::Finished {
                    return Ok(false);
                }
                let transaction = transaction.clone();
                request.transaction.take();
                let connection = &transaction.connection;
                let aborted = transaction.aborted.get();
                if !aborted && !connection.closed.get() {
                    self.idb_finish_open(index, Ok(Value::Object(connection.object.clone())));
                    self.idb_event("success", request.target)?;
                    return Ok(true);
                }
                connection.closed.set(true);
                if connection.database.borrow().version == 0 {
                    storage.borrow_mut().databases.open.remove(&name);
                }
                let error = exception(if aborted {
                    ("AbortError", "The upgrade was aborted")
                } else {
                    ("AbortError", "The connection was closed")
                });
                self.idb_finish_open(index, Err(error));
                self.idb_event("error", request.target)?;
                Ok(true)
            }
        }
    }

    // takes the request out of its queue, so the next one of its name can start
    fn idb_finish_open(&mut self, index: usize, outcome: Result<Value, Value>) {
        let open = self.indexed_db.opens.remove(index);
        *open.request.outcome.borrow_mut() = Some(outcome);
    }

    fn idb_connect(&mut self, database: &DatabaseRef) -> Rc<ConnectionState> {
        let (target, object) = self.idb_target("IDBDatabase");
        let connection = Rc::new(ConnectionState {
            target,
            object,
            database: database.clone(),
            version: Cell::new(database.borrow().version),
            closed: Cell::new(false),
            live: Cell::new(0),
            upgrade: RefCell::default(),
            notices: RefCell::default(),
        });
        connection
            .object
            .borrow_mut()
            .set_class(Item::Database(connection.clone()).class());
        database
            .borrow_mut()
            .connections
            .push(Rc::downgrade(&connection));
        self.indexed_db.connections.push(Rc::downgrade(&connection));
        connection
    }
}

fn live_connections(database: &DatabaseRef) -> Vec<Rc<ConnectionState>> {
    let mut data = database.borrow_mut();
    data.connections
        .retain(|connection| connection.strong_count() > 0);
    data.connections
        .iter()
        .filter_map(Weak::upgrade)
        .filter(|connection| connection.is_open())
        .collect()
}

fn argument(arguments: &[Value], index: usize) -> Value {
    arguments
        .get(index)
        .map_or(Value::Undefined, Value::resolve)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::Document;
    use std::{cell::RefCell, path::PathBuf, rc::Rc};

    const PRELUDE: &str = r#"
        const done = request => new Promise((resolve, reject) => {
            request.onsuccess = () => resolve(request.result);
            request.onerror = event => { event.preventDefault(); reject(request.error); };
        });
        const ended = transaction => new Promise(resolve => {
            transaction.oncomplete = () => resolve("complete");
            transaction.onabort = () => resolve("abort:" + (transaction.error && transaction.error.name));
        });
        const opened = (name, version, upgrade) => {
            const request = indexedDB.open(name, version);
            request.onupgradeneeded = event => upgrade(request.result, request.transaction, event);
            return done(request);
        };
        const name = promise => promise.then(() => "none", error => error.name);
    "#;

    fn runtime() -> ScriptRuntime {
        let document = Document::parse("<!DOCTYPE html><body></body>").unwrap();
        ScriptRuntime::new(Rc::new(RefCell::new(document)))
    }

    fn run_in(runtime: &mut ScriptRuntime, source: &str) -> Vec<String> {
        runtime
            .evaluate_script(&format!(
                "(async () => {{ {PRELUDE} {source} }})().catch(error => console.log('failed ' + error));"
            ))
            .unwrap();
        for _ in 0..10 {
            runtime.advance_time(3).unwrap();
        }
        runtime.logs().to_vec()
    }

    fn run(source: &str) -> Vec<String> {
        run_in(&mut runtime(), source)
    }

    #[test]
    fn a_result_outlives_a_collection_before_the_page_reads_it() {
        let mut runtime = runtime();
        let logs = run_in(
            &mut runtime,
            r#"
            const db = await opened("kept", 1, db => db.createObjectStore("s").put({ deep: [7] }, 1));
            globalThis.request = db.transaction("s").objectStore("s").get(1);
            await done(request);
            console.log("read");
            "#,
        );
        assert_eq!(logs, ["read"]);
        runtime.collect_garbage();
        runtime
            .evaluate_script(
                "for (let i = 0; i < 100; i++) [{}]; console.log(request.result.deep[0], request.source.name)",
            )
            .unwrap();
        assert_eq!(runtime.logs().last().map(String::as_str), Some("7 s"));
    }

    #[test]
    fn keys_sort_by_type_then_value_and_ranges_select_them() {
        assert_eq!(
            run(r#"
                const db = await opened("keys", 1, db => db.createObjectStore("s"));
                const store = db.transaction("s", "readwrite").objectStore("s");
                for (const key of ["b", [1, "a"], 10, new Date(5), 9, "a", [1], new Uint8Array([1]), -1])
                    store.put(0, key);
                const show = key => key instanceof Date ? "date" : key instanceof ArrayBuffer ? "buffer" : JSON.stringify(key);
                console.log((await done(store.getAllKeys())).map(show).join(" "));
                const pick = async range => (await done(store.getAllKeys(range))).map(show).join(" ");
                console.log(await pick(IDBKeyRange.bound(9, "a", true)));
                console.log(await pick(IDBKeyRange.lowerBound("b", true)));
                console.log(await done(store.count(IDBKeyRange.upperBound(10))), await done(store.count(IDBKeyRange.only("a"))));
                store.delete(IDBKeyRange.bound(-1, 10));
                console.log(await pick(undefined));
            "#),
            [
                r#"-1 9 10 date "a" "b" buffer [1] [1,"a"]"#,
                r#"10 date "a""#,
                r#"buffer [1] [1,"a"]"#,
                "3 1",
                r#"date "a" "b" buffer [1] [1,"a"]"#,
            ]
        );
    }

    #[test]
    fn an_aborted_transaction_restores_records_indexes_and_generated_keys() {
        assert_eq!(
            run(r#"
                const db = await opened("undo", 1, db => {
                    const store = db.createObjectStore("s", { keyPath: "id", autoIncrement: true });
                    store.createIndex("tag", "tag");
                    store.put({ tag: "x" });
                });
                let tx = db.transaction("s", "readwrite");
                let store = tx.objectStore("s");
                store.put({ id: 1, tag: "changed" });
                await done(store.add({ tag: "new" }));
                store.clear();
                await done(store.add({ tag: "after" }));
                const end = ended(tx);
                tx.abort();
                console.log(await end);
                tx = db.transaction("s", "readwrite");
                store = tx.objectStore("s");
                console.log(JSON.stringify(await done(store.getAll())));
                console.log(JSON.stringify(await done(store.index("tag").getAllKeys("x"))),
                    await done(store.index("tag").count()));
                console.log(await done(store.add({ tag: "y" })));
            "#),
            ["abort:null", r#"[{"tag":"x","id":1}]"#, "[1] 1", "2"]
        );
    }

    #[test]
    fn unique_indexes_refuse_duplicates_and_multi_entry_ones_split_arrays() {
        assert_eq!(
            run(r#"
                const db = await opened("indexes", 1, db => {
                    const store = db.createObjectStore("s");
                    store.createIndex("mail", "mail", { unique: true });
                    store.createIndex("tags", "tags", { multiEntry: true });
                });
                let tx = db.transaction("s", "readwrite");
                let store = tx.objectStore("s");
                store.put({ mail: "a", tags: ["x", "y", "x"] }, 1);
                store.put({ mail: "b", tags: ["y"] }, 2);
                store.put({ tags: 3 }, 3);
                console.log(await name(done(store.put({ mail: "a" }, 4))));
                console.log(await done(store.put({ mail: "a", tags: ["z"] }, 1)));
                const tags = store.index("tags");
                console.log(await done(tags.count()), (await done(tags.getAllKeys("y"))).join(), await done(tags.getKey("z")));
                console.log(await done(store.index("mail").count()));
                const end = ended(tx);
                store.put({ mail: "b" }, 5);
                console.log(await end);
                console.log((await done(db.transaction("s").objectStore("s").count())));
            "#),
            [
                "ConstraintError",
                "1",
                "3 2 1",
                "2",
                "abort:ConstraintError",
                "0"
            ]
        );
    }

    #[test]
    fn cursors_walk_update_and_delete_in_every_direction() {
        assert_eq!(
            run(r#"
                const db = await opened("cursors", 1, db => {
                    const store = db.createObjectStore("s", { keyPath: "id" });
                    store.createIndex("g", "g");
                    for (const [id, g] of [[1, "a"], [2, "a"], [3, "b"], [4, "b"], [5, "c"]]) store.put({ id, g });
                });
                const store = db.transaction("s", "readwrite").objectStore("s");
                const walk = (request, step) => new Promise(resolve => {
                    const seen = [];
                    request.onsuccess = () => {
                        const cursor = request.result;
                        if (!cursor) return resolve(seen.join(" "));
                        seen.push(cursor.key + ":" + cursor.primaryKey);
                        step ? step(cursor) : cursor.continue();
                    };
                });
                for (const direction of ["next", "nextunique", "prev", "prevunique"])
                    console.log(await walk(store.index("g").openKeyCursor(null, direction)));
                console.log(await walk(store.openCursor(), cursor => cursor.advance(2)));
                console.log(await walk(store.openCursor(), cursor => cursor.key == 1 ? cursor.continue(4) : cursor.continue()));
                console.log(await walk(store.openCursor(), cursor => {
                    if (cursor.key % 2) cursor.delete(); else cursor.update({ id: cursor.key, g: "z" });
                    cursor.continue();
                }));
                console.log(JSON.stringify(await done(store.getAll())));
            "#),
            [
                "a:1 a:2 b:3 b:4 c:5",
                "a:1 b:3 c:5",
                "c:5 b:4 b:3 a:2 a:1",
                "c:5 b:3 a:1",
                "1:1 3:3 5:5",
                "1:1 4:4 5:5",
                "1:1 2:2 3:3 4:4 5:5",
                r#"[{"id":2,"g":"z"},{"id":4,"g":"z"}]"#,
            ]
        );
    }

    #[test]
    fn an_upgrade_waits_for_other_connections_and_undoes_itself_when_aborted() {
        assert_eq!(
            run(r#"
                const first = await opened("versions", 1, db => db.createObjectStore("s"));
                first.onversionchange = event => console.log("change", event.oldVersion, event.newVersion);
                const request = indexedDB.open("versions", 3);
                request.onblocked = event => { console.log("blocked", event.newVersion); first.close(); };
                request.onupgradeneeded = event => {
                    console.log("upgrade", event.oldVersion);
                    request.result.createObjectStore("t");
                    request.result.deleteObjectStore("s");
                    request.transaction.abort();
                };
                console.log(await name(done(request)));
                const again = await opened("versions");
                console.log(again.version, [...again.objectStoreNames].join());
                console.log(await name(opened("versions", 1).then(() => opened("versions", 0.5))));
            "#),
            [
                "change 1 3",
                "blocked 3",
                "upgrade 1",
                "AbortError",
                "1 s",
                "TypeError"
            ]
        );
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("ceri-idb-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            Self(path)
        }

        fn runtime(&self) -> (ScriptRuntime, StorageHandle) {
            let storage: StorageHandle = Rc::new(RefCell::new(
                StorageData::load_from_directory(&self.0).unwrap(),
            ));
            (self.over(storage.clone()), storage)
        }

        fn over(&self, storage: StorageHandle) -> ScriptRuntime {
            let document = Document::parse("<!DOCTYPE html><body></body>").unwrap();
            ScriptRuntime::with_context(
                Rc::new(RefCell::new(document)),
                None,
                None,
                None,
                Some(storage),
                None,
                None,
            )
        }

        fn files(&self) -> usize {
            std::fs::read_dir(&self.0)
                .unwrap()
                .filter(|entry| {
                    let name = entry.as_ref().unwrap().file_name();
                    name.to_string_lossy().starts_with("idb-")
                })
                .count()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn databases_come_back_from_disk_without_uncommitted_work() {
        let folder = Folder::new("disk");
        {
            let (mut runtime, storage) = folder.runtime();
            let logs = run_in(
                &mut runtime,
                r#"
                const upgrade = db => {
                    const store = db.createObjectStore("s", { keyPath: ["a", "b"] });
                    store.createIndex("tags", "tags", { multiEntry: true });
                    db.createObjectStore("auto", { autoIncrement: true }).put("one");
                    store.put({ a: 1, b: "x", tags: ["p", "q"], map: new Map([[1, 2]]) });
                };
                const db = await opened("kept", 4, upgrade);
                (await opened("dropped", 1, upgrade)).close();
                const keep = db.transaction("auto", "readwrite").objectStore("auto");
                const spin = event => {
                    globalThis.seen = event.target.result;
                    keep.count().onsuccess = spin;
                };
                keep.put("two").onsuccess = spin;
                console.log("ready");
                "#,
            );
            assert_eq!(logs, ["ready"]);
            storage.borrow().persist().unwrap();
            assert_eq!(folder.files(), 2);
            let logs = run_in(
                &mut runtime,
                "console.log(seen); await done(indexedDB.deleteDatabase('dropped'));",
            );
            assert_eq!(logs, ["ready", "2"]);
            storage.borrow().persist().unwrap();
            assert_eq!(folder.files(), 1);
        }
        let (mut runtime, _storage) = folder.runtime();
        assert_eq!(
            run_in(
                &mut runtime,
                r#"
                console.log(JSON.stringify(await indexedDB.databases()));
                const db = await opened("kept");
                const tx = db.transaction(["s", "auto"], "readwrite");
                const store = tx.objectStore("s");
                console.log(store.keyPath.join(), store.index("tags").multiEntry);
                const value = await done(store.index("tags").get("q"));
                console.log(value.b, value.map.get(1), await done(store.count([1, "x"])));
                console.log(await done(tx.objectStore("auto").count()), await done(tx.objectStore("auto").add("next")));
                "#,
            ),
            [
                r#"[{"name":"kept","version":4}]"#,
                "a,b true",
                "x 2 1",
                "1 2"
            ]
        );
    }

    #[test]
    fn a_value_of_a_hundred_thousand_items_is_cloned_and_kept() {
        let folder = Folder::new("large");
        let read = r#"
            const kept = await done((await opened("big")).transaction("s").objectStore("s").get(1));
            console.log(kept.length, kept[99999].n);
        "#;
        {
            let (mut runtime, storage) = folder.runtime();
            run_in(
                &mut runtime,
                r#"
                const db = await opened("big", 1, db => db.createObjectStore("s"));
                const items = structuredClone(Array.from({ length: 100000 }, (_, n) => ({ n })));
                db.transaction("s", "readwrite").objectStore("s").put(items, 1);
                "#,
            );
            storage.borrow().persist().unwrap();
        }
        assert_eq!(run_in(&mut folder.runtime().0, read), ["100000 99999"]);
    }

    // one that another process has open as well, with a file and where the host holds it instead
    #[test]
    fn a_copy_of_a_database_follows_what_is_done_to_it_elsewhere() {
        let make = r#"
            globalThis.db = await opened("notes", 1, db => {
                const store = db.createObjectStore("s", { autoIncrement: true });
                store.createIndex("tag", "tags", { multiEntry: true });
                for (let n = 0; n < 4; n++) store.put({ n, tags: ["all", "n" + n] });
            });
        "#;
        let change = r#"
            const store = db.transaction("s", "readwrite").objectStore("s");
            store.delete(1); store.put({ n: 20, tags: ["new"] }, 3); store.put({ n: 9, tags: ["all"] });
        "#;
        let clear = r#"
            const store = db.transaction("s", "readwrite").objectStore("s");
            store.clear(); store.put({ n: 7, tags: ["last"] });
        "#;
        let show = |databases: &Databases| {
            let database = databases.open["notes"].borrow();
            let store = database.stores[0].borrow();
            let index = store.indexes[0].borrow();
            let entries: Vec<String> = (index.entries.iter().flatten())
                .map(|(tag, key)| format!("{tag:?} {key:?}"))
                .collect();
            (store.records.clone(), store.bytes, store.next, entries)
        };
        for kept in [true, false] {
            let folder = Folder::new("copies");
            let (mut runtime, storage) = match kept {
                true => folder.runtime(),
                false => {
                    let storage: StorageHandle = Rc::new(RefCell::new(StorageData::new()));
                    (folder.over(storage.clone()), storage)
                }
            };
            let mut other = Databases::default();
            if kept {
                other.keep_in(&folder.0);
            }
            let mut image = Vec::new();
            let mut writing = 0;
            for (source, anew) in [(make, true), (change, false), (clear, false)] {
                run_in(&mut runtime, source);
                let handed = storage.borrow().databases.hand_over("notes").unwrap();
                assert_eq!((handed.0, handed.1.is_empty()), (anew, kept));
                writing += u64::from(anew);
                let size = other.known("notes").map_or(0, |(_, size)| size);
                image.extend(handed.1);
                let sent = (!kept).then(|| (anew, image[size..].to_vec()));
                other.catch_up("notes", writing, sent).unwrap();
                assert_eq!(show(&storage.borrow().databases), show(&other));
            }
            assert_eq!(other.listed(), [("notes".to_string(), 1)]);
            // it went through another writing that this copy has not read
            other
                .catch_up("notes", writing + 1, (!kept).then_some((true, image)))
                .unwrap();
            assert_eq!(show(&storage.borrow().databases), show(&other));
        }
    }

    #[test]
    fn commits_are_appended_until_the_file_outgrows_its_database() {
        let folder = Folder::new("append");
        let path = || {
            std::fs::read_dir(&folder.0)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("idb-")
                })
                .unwrap()
        };
        let size = || std::fs::metadata(path()).unwrap().len();
        let show = r#"
            const store = (await opened("log")).transaction("s").objectStore("s");
            console.log((await done(store.getAllKeys())).join(), (await done(store.getAll())).map(v => v.n ?? v.length).join(),
                (await done(store.index("n").getAllKeys())).join());
        "#;
        {
            let (mut runtime, storage) = folder.runtime();
            run_in(
                &mut runtime,
                r#"
                globalThis.db = await opened("log", 1, db => {
                    const store = db.createObjectStore("s", { autoIncrement: true });
                    store.createIndex("n", "n");
                    for (let n = 0; n < 4; n++) store.put({ n });
                    store.put("x".repeat(100000), "big");
                });
                "#,
            );
            storage.borrow().persist().unwrap();
            let whole = size();
            run_in(
                &mut runtime,
                r#"
                const store = db.transaction("s", "readwrite").objectStore("s");
                store.delete(2); store.put({ n: 30 }, 3); store.put({ n: 9 });
                "#,
            );
            storage.borrow().persist().unwrap();
            assert!((whole + 1..whole + 500).contains(&size()));
        }
        {
            let (mut runtime, storage) = folder.runtime();
            assert_eq!(
                run_in(&mut runtime, show),
                ["1,3,4,5,big 0,30,3,9,100000 1,4,5,3"]
            );
            run_in(
                &mut runtime,
                r#"
                const store = (await opened("log")).transaction("s", "readwrite").objectStore("s");
                store.clear(); store.put({ n: 7 });
                "#,
            );
            storage.borrow().persist().unwrap();
        }
        let bytes = std::fs::read(path()).unwrap();
        assert_eq!(run_in(&mut folder.runtime().0, show), ["6 7 6"]);
        std::fs::write(path(), &bytes[..bytes.len() - 1]).unwrap();
        {
            let (mut runtime, storage) = folder.runtime();
            assert_eq!(
                run_in(&mut runtime, show),
                ["1,3,4,5,big 0,30,3,9,100000 1,4,5,3"]
            );
            run_in(
                &mut runtime,
                r#"
                globalThis.db = await opened("log");
                db.transaction("s", "readwrite").objectStore("s").clear();
                "#,
            );
            storage.borrow().persist().unwrap();
            assert!(size() < 500);
            for _ in 0..30 {
                run_in(
                    &mut runtime,
                    r#"db.transaction("s", "readwrite").objectStore("s").put("y".repeat(100000), 1);"#,
                );
                storage.borrow().persist().unwrap();
            }
            assert!(size() < 1_400_000);
        }
        assert_eq!(run_in(&mut folder.runtime().0, show), ["1 100000 "]);
    }

    #[test]
    fn an_array_with_holes_is_kept_and_only_a_whole_one_is_a_key() {
        let folder = Folder::new("holes");
        let read = r#"
            const db = await opened("holes");
            const store = db.transaction("s").objectStore("s");
            const kept = await done(store.get(1));
            console.log(kept.list.length, Object.keys(kept.list).join(), kept.list.note);
            console.log(await done(store.index("item").count()), await done(store.index("size").getKey(4)));
            console.log(await done(store.get(Object.assign([1, 2], { note: 3 }))));
            for (const key of [[1, , 2], [() => 1], { get length() { return 1; } }]) {
                try { store.get(key); } catch (error) { console.log(error.name); }
            }
            try { store.get(Object.defineProperty([1], 0, { get() { throw new RangeError; } })); } catch (error) { console.log(error.name); }
        "#;
        {
            let (mut runtime, storage) = folder.runtime();
            run_in(
                &mut runtime,
                r#"
                const db = await opened("holes", 1, db => {
                    const store = db.createObjectStore("s");
                    store.createIndex("item", "list", { multiEntry: true });
                    store.createIndex("size", "list.length");
                });
                const store = db.transaction("s", "readwrite").objectStore("s");
                store.put({ list: Object.assign(["a", , , "b"], { note: "n" }) }, 1);
                await done(store.put("whole", [1, 2]));
                "#,
            );
            storage.borrow().persist().unwrap();
        }
        assert_eq!(
            run_in(&mut folder.runtime().0, read),
            [
                "4 0,3,note n",
                "2 1",
                "whole",
                "DataError",
                "DataError",
                "DataError",
                "RangeError"
            ]
        );
    }

    #[test]
    fn a_damaged_database_file_leaves_the_others_usable() {
        let folder = Folder::new("damaged");
        {
            let (mut runtime, storage) = folder.runtime();
            run_in(
                &mut runtime,
                "await opened('good', 1, db => db.createObjectStore('s').put(7, 1));",
            );
            storage.borrow().persist().unwrap();
        }
        std::fs::write(folder.0.join("idb-0000000000000000.bin"), b"CERI-IDB\0\x01").unwrap();
        let (mut runtime, _storage) = folder.runtime();
        assert_eq!(
            run_in(
                &mut runtime,
                "console.log(await done((await opened('good')).transaction('s').objectStore('s').get(1)));",
            ),
            ["7"]
        );
    }

    #[test]
    fn databases_inside_an_older_storage_file_move_to_files_of_their_own() {
        let folder = Folder::new("older");
        std::fs::create_dir_all(&folder.0).unwrap();
        let mut writer = StorageWriter::new();
        writer.bytes = encode_storage(&StorageData::new()).unwrap();
        let version = STORAGE_MAGIC.len();
        writer.bytes[version..version + 4].copy_from_slice(&2_u32.to_le_bytes());
        let text = |writer: &mut StorageWriter, text: &str| {
            writer.write_string(text, 64, "text").unwrap();
        };
        let count = |writer: &mut StorageWriter| writer.write_count(1, 1, "count").unwrap();
        count(&mut writer);
        text(&mut writer, "old");
        count(&mut writer);
        text(&mut writer, "old");
        writer.write_u64(6);
        count(&mut writer);
        text(&mut writer, "s");
        count(&mut writer);
        text(&mut writer, "s");
        writer.write_optional_string(None, 64, "path").unwrap();
        writer.write_bool(true);
        writer.write_u64(9);
        count(&mut writer);
        text(&mut writer, "token");
        count(&mut writer);
        text(&mut writer, "token");
        for number in [8.0, 80.0] {
            let value = CloneValue::Number(number);
            write_clone_value(&mut writer, &value, 0).unwrap();
        }
        std::fs::write(folder.0.join(STORAGE_FILE_NAME), &writer.bytes).unwrap();
        for _ in 0..2 {
            let (mut runtime, storage) = folder.runtime();
            assert_eq!(
                run_in(
                    &mut runtime,
                    r#"
                    const db = await opened("old");
                    const store = db.transaction("s").objectStore("s");
                    console.log(db.version, store.autoIncrement, await done(store.get(8)));
                    "#,
                ),
                ["6 true 80"]
            );
            storage.borrow().persist().unwrap();
            assert_eq!(folder.files(), 1);
        }
    }
}
