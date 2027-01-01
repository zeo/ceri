use super::object::{JsObject, ObjectClass, ObjectHandle, new_object};
use super::operations::is_primitive;
use super::realm::{Builder, Native};
use super::*;
use crate::disk::FileOpening;
use std::sync::{Mutex, MutexGuard, PoisonError, Weak as ArcWeak};
use std::time::Duration;

const MAGIC: &[u8] = b"CERICACHE1";
const INDEX: &str = "index.bin";
const LOCK: &str = "lock";
const MAX_CACHES: usize = 100_000;
const MAX_ENTRIES: usize = 1_000_000;
const MAX_TEXT: usize = MAX_STORAGE_VALUE_BYTES;
const MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024;
const MAX_MEMORY_BYTES: u64 = 1024 * 1024 * 1024;
// a body no index names may belong to a program still running, until it is this old
const ABANDONED: Duration = Duration::from_secs(24 * 60 * 60);

type Methods = &'static [(&'static str, u32)];

const INTERFACES: [(&str, Methods); 2] = [
    (
        "CacheStorage",
        &[
            ("delete", 1),
            ("has", 1),
            ("keys", 0),
            ("match", 1),
            ("open", 1),
        ],
    ),
    (
        "Cache",
        &[
            ("add", 1),
            ("addAll", 1),
            ("delete", 1),
            ("keys", 0),
            ("match", 1),
            ("matchAll", 0),
            ("put", 2),
        ],
    ),
];

pub(super) type Prototypes = BTreeMap<&'static str, ObjectHandle>;

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> Prototypes {
    let mut prototypes = Prototypes::new();
    for (interface, methods) in INTERFACES {
        let prototype = new_object(JsObject::with_prototype(
            Some(object_prototype.clone()),
            ObjectClass::Ordinary,
        ));
        for &(key, length) in methods {
            build.method(&prototype, key, Native::Caches(interface, key), length);
        }
        build.value(
            &prototype,
            symbol_key!(toStringTag),
            Value::String(interface.into()),
        );
        let constructor = build.constructor(Native::IllegalConstructor, interface, 0, &prototype);
        globals.push((interface, Value::Object(constructor)));
        prototypes.insert(interface, prototype);
    }
    prototypes
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

enum Body {
    Memory(Vec<u8>),
    File { name: String, length: u64 },
}

impl Body {
    fn length(&self) -> u64 {
        match self {
            Self::Memory(bytes) => bytes.len() as u64,
            Self::File { length, .. } => *length,
        }
    }
}

#[derive(Clone)]
struct Answer {
    url: String,
    status: u16,
    status_text: String,
    mime_type: String,
    headers: BTreeMap<String, String>,
    redirected: bool,
    response_type: String,
}

#[derive(Clone)]
pub(super) struct Entry {
    // without the fragment
    url: String,
    headers: BTreeMap<String, String>,
    answer: Answer,
    body: Arc<Body>,
}

impl Entry {
    fn varies_from(&self, headers: &BTreeMap<String, String>) -> bool {
        self.answer.headers.get("vary").is_some_and(|vary| {
            vary.split(',')
                .map(|name| name.trim().to_ascii_lowercase())
                .any(|name| headers.get(&name) != self.headers.get(&name))
        })
    }

    fn encode(&self, writer: &mut StorageWriter) -> io::Result<()> {
        writer.write_string(&self.url, MAX_TEXT, "cache request URL")?;
        write_headers(writer, &self.headers)?;
        let answer = &self.answer;
        writer.write_string(&answer.url, MAX_TEXT, "cached response URL")?;
        writer.write_u16(answer.status);
        for (text, label) in [
            (&answer.status_text, "cached response status text"),
            (&answer.mime_type, "cached response MIME type"),
            (&answer.response_type, "cached response type"),
        ] {
            writer.write_string(text, MAX_TEXT, label)?;
        }
        write_headers(writer, &answer.headers)?;
        writer.write_bool(answer.redirected);
        Ok(())
    }

    fn decode(reader: &mut StorageReader<'_>) -> io::Result<Self> {
        let url = reader.read_string(MAX_TEXT, "cache request URL")?;
        let headers = read_headers(reader)?;
        let answer = Answer {
            url: reader.read_string(MAX_TEXT, "cached response URL")?,
            status: reader.read_u16()?,
            status_text: reader.read_string(MAX_TEXT, "cached response status text")?,
            mime_type: reader.read_string(MAX_TEXT, "cached response MIME type")?,
            response_type: reader.read_string(MAX_TEXT, "cached response type")?,
            headers: read_headers(reader)?,
            redirected: reader.read_bool()?,
        };
        let name = reader.read_string(MAX_TEXT, "cached body name")?;
        if name.contains(['/', '\\', ':']) || name.starts_with('.') {
            return Err(storage_invalid("cached body name is invalid"));
        }
        let length = reader.read_u64()?;
        Ok(Self {
            url,
            headers,
            answer,
            body: Arc::new(Body::File { name, length }),
        })
    }
}

type CacheRef = Arc<Mutex<Vec<Entry>>>;

#[derive(Default)]
struct State {
    caches: Vec<(String, CacheRef)>,
    // files to remove once the index no longer names them and no cache still held reads them
    trash: Vec<(String, ArcWeak<Body>)>,
    dirty: bool,
    // the index as this process last read or wrote it, which another one may have changed since
    stamp: Option<Stamp>,
}

type Stamp = (std::time::SystemTime, u64);

fn stamp_of(index: &Path) -> Option<Stamp> {
    let metadata = disk::metadata(index).ok()?;
    Some((metadata.modified()?, metadata.len()))
}

impl State {
    fn find(&self, name: &str) -> Option<&CacheRef> {
        self.caches
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, cache)| cache)
    }

    fn discard(&mut self, entry: &Entry) {
        if let Body::File { name, .. } = &*entry.body {
            self.trash.push((name.clone(), Arc::downgrade(&entry.body)));
        }
        self.dirty = true;
    }

    fn used(&self) -> u64 {
        self.caches
            .iter()
            .flat_map(|(_, cache)| {
                let lengths: Vec<u64> = locked(cache).iter().map(|e| e.body.length()).collect();
                lengths
            })
            .sum()
    }
}

// the caches of an origin, shared by its pages and workers
#[derive(Default)]
pub(crate) struct CacheStore {
    directory: Option<PathBuf>,
    state: Mutex<State>,
}

impl CacheStore {
    // every page of the program that keeps its storage here gets the same store
    pub(super) fn under(directory: &Path) -> io::Result<Arc<Self>> {
        static OPEN: Mutex<BTreeMap<PathBuf, ArcWeak<CacheStore>>> = Mutex::new(BTreeMap::new());
        let directory = directory.join("caches");
        let mut open = locked(&OPEN);
        if let Some(store) = open.get(&directory).and_then(ArcWeak::upgrade) {
            return Ok(store);
        }
        let store = Arc::new(Self::read_from(directory.clone())?);
        open.retain(|_, store| store.strong_count() > 0);
        open.insert(directory, Arc::downgrade(&store));
        Ok(store)
    }

    fn read_from(directory: PathBuf) -> io::Result<Self> {
        let stamp = stamp_of(&directory.join(INDEX));
        let mut state = match disk::read(&directory.join(INDEX)) {
            // what cannot be read is as good as cleared
            Ok(bytes) => decode_index(&bytes).unwrap_or_default(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => State::default(),
            Err(error) => return Err(error),
        };
        state.stamp = stamp;
        sweep(&directory, &state);
        Ok(Self {
            directory: Some(directory),
            state: Mutex::new(state),
        })
    }

    // takes over what another store holds, keeping entries this one already has
    pub(super) fn adopt(&self, other: &Self) -> io::Result<()> {
        for (name, cache) in &locked(&other.state).caches {
            let own = self.open(name);
            for entry in &*locked(cache) {
                if locked(&own).iter().any(|known| known.url == entry.url) {
                    continue;
                }
                let bytes = other.read(entry).unwrap_or_default();
                let body = self.body(bytes)?;
                self.put(
                    &own,
                    vec![Entry {
                        body,
                        ..entry.clone()
                    }],
                );
            }
        }
        Ok(())
    }

    // the pages and the service worker of an origin run in processes of their own, so what the
    // index says is looked at again once another one has written it
    fn fresh(&self) -> MutexGuard<'_, State> {
        let mut state = locked(&self.state);
        self.refresh(&mut state);
        state
    }

    fn refresh(&self, state: &mut State) {
        let Some(directory) = self.directory.as_ref().filter(|_| !state.dirty) else {
            return;
        };
        let index = directory.join(INDEX);
        let stamp = stamp_of(&index);
        if stamp == state.stamp {
            return;
        }
        let read = disk::read(&index)
            .ok()
            .and_then(|bytes| decode_index(&bytes).ok())
            .unwrap_or_default();
        let known = std::mem::take(&mut state.caches);
        for (name, cache) in read.caches {
            let held = known.iter().find(|(known, _)| *known == name);
            let cache = match held {
                // script may hold it, and goes on with what it is now
                Some((_, held)) => {
                    *locked(held) = std::mem::take(&mut *locked(&cache));
                    held.clone()
                }
                None => cache,
            };
            state.caches.push((name, cache));
        }
        state.stamp = stamp;
    }

    // changes what the index says while no other process does, and writes it at once
    fn change<T>(&self, apply: impl FnOnce(&mut State) -> T) -> T {
        let mut state = locked(&self.state);
        let _held = self.directory.as_deref().and_then(hold);
        self.refresh(&mut state);
        let outcome = apply(&mut state);
        // what cannot be written now stays for persist, which can say so
        let _ = self.write_changes(&mut state);
        outcome
    }

    fn write_changes(&self, state: &mut State) -> io::Result<()> {
        if state.dirty
            && let Some(directory) = &self.directory
        {
            self.write_index(directory, state)?;
            state.dirty = false;
            state.stamp = stamp_of(&directory.join(INDEX));
        }
        Ok(())
    }

    pub(super) fn used(&self) -> u64 {
        self.fresh().used()
    }

    pub(super) fn quota(&self) -> u64 {
        match self.directory {
            Some(_) => MAX_BYTES,
            None => MAX_MEMORY_BYTES,
        }
    }

    fn open(&self, name: &str) -> CacheRef {
        if let Some(cache) = self.fresh().find(name) {
            return cache.clone();
        }
        self.change(|state| {
            if let Some(cache) = state.find(name) {
                return cache.clone();
            }
            let cache = CacheRef::default();
            state.caches.push((name.to_string(), cache.clone()));
            state.dirty = true;
            cache
        })
    }

    fn delete(&self, name: &str) -> bool {
        self.change(|state| {
            let Some(index) = state.caches.iter().position(|(known, _)| known == name) else {
                return false;
            };
            let (_, cache) = state.caches.remove(index);
            state.dirty = true;
            for entry in &*locked(&cache) {
                state.discard(entry);
            }
            true
        })
    }

    fn body(&self, bytes: Vec<u8>) -> io::Result<Arc<Body>> {
        let Some(directory) = &self.directory else {
            return Ok(Arc::new(Body::Memory(bytes)));
        };
        let mut seed = [0; 16];
        fill_random(&mut seed)?;
        let name = uuid_v4(seed);
        disk::create_dir_all(directory)?;
        let path = directory.join(&name);
        if let Err(error) = disk::write(&path, &bytes) {
            let _ = disk::remove(&path, Removal::File);
            return Err(error);
        }
        Ok(Arc::new(Body::File {
            name,
            length: bytes.len() as u64,
        }))
    }

    fn read(&self, entry: &Entry) -> Option<Vec<u8>> {
        match (&*entry.body, &self.directory) {
            (Body::Memory(bytes), _) => Some(bytes.clone()),
            (Body::File { name, length }, Some(directory)) => disk::read(&directory.join(name))
                .ok()
                .filter(|bytes| bytes.len() as u64 == *length),
            (Body::File { .. }, None) => None,
        }
    }

    // an address has one entry, and storing it again moves it to the end
    fn put(&self, cache: &CacheRef, entries: Vec<Entry>) {
        self.change(|state| {
            let listed = state
                .caches
                .iter()
                .any(|(_, known)| Arc::ptr_eq(known, cache));
            let mut stored = locked(cache);
            for entry in entries {
                if let Some(index) = stored.iter().position(|known| known.url == entry.url) {
                    state.discard(&stored.remove(index));
                }
                if !listed {
                    state.discard(&entry);
                }
                stored.push(entry);
            }
            state.dirty = true;
        });
    }

    fn remove(&self, cache: &CacheRef, query: &Query) -> bool {
        self.change(|state| {
            let mut stored = locked(cache);
            let before = stored.len();
            stored.retain(|entry| {
                let matched = query.matches(entry);
                if matched {
                    state.discard(entry);
                }
                !matched
            });
            stored.len() < before
        })
    }

    // writes the index when it changed, and only then drops the files it no longer names
    pub(super) fn persist(&self) -> io::Result<()> {
        let mut state = locked(&self.state);
        let Some(directory) = &self.directory else {
            return Ok(());
        };
        let _held = state.dirty.then(|| hold(directory)).flatten();
        self.write_changes(&mut state)?;
        state.trash.retain(|(name, body)| {
            body.strong_count() > 0
                || disk::remove(&directory.join(name), Removal::File)
                    .is_err_and(|error| error.kind() != io::ErrorKind::NotFound)
        });
        Ok(())
    }

    fn write_index(&self, directory: &Path, state: &State) -> io::Result<()> {
        let mut writer = StorageWriter::new();
        writer.bytes.extend_from_slice(MAGIC);
        writer.write_count(state.caches.len(), MAX_CACHES, "caches")?;
        for (name, cache) in &state.caches {
            writer.write_string(name, MAX_TEXT, "cache name")?;
            let entries = locked(cache);
            writer.write_count(entries.len(), MAX_ENTRIES, "cache entries")?;
            for entry in &*entries {
                entry.encode(&mut writer)?;
                let Body::File { name, length } = &*entry.body else {
                    return Err(storage_invalid("cached body has no file"));
                };
                writer.write_string(name, MAX_TEXT, "cached body name")?;
                writer.write_u64(*length);
            }
        }
        atomic_write(&directory.join(INDEX), &writer.bytes)
    }
}

// keeps other processes from changing the index until the file is dropped
fn hold(directory: &Path) -> Option<fs::File> {
    disk::create_dir_all(directory).ok()?;
    let opening = FileOpening {
        write: true,
        create: true,
        ..FileOpening::default()
    };
    let file = disk::open(&directory.join(LOCK), opening).ok()?;
    file.lock().ok()?;
    Some(file)
}

fn decode_index(bytes: &[u8]) -> io::Result<State> {
    let mut reader = StorageReader::new(bytes);
    if reader.take(MAGIC.len())? != MAGIC {
        return Err(storage_invalid("cache index magic is invalid"));
    }
    let mut state = State::default();
    for _ in 0..reader.read_count(MAX_CACHES, "caches")? {
        let name = reader.read_string(MAX_TEXT, "cache name")?;
        let entries = (0..reader.read_count(MAX_ENTRIES, "cache entries")?)
            .map(|_| Entry::decode(&mut reader))
            .collect::<io::Result<Vec<Entry>>>()?;
        state.caches.push((name, Arc::new(Mutex::new(entries))));
    }
    Ok(state)
}

fn sweep(directory: &Path, state: &State) {
    let mut named = std::collections::HashSet::from([INDEX.to_string(), LOCK.to_string()]);
    for (_, cache) in &state.caches {
        for entry in &*locked(cache) {
            if let Body::File { name, .. } = &*entry.body {
                named.insert(name.clone());
            }
        }
    }
    for file in disk::read_dir(directory).into_iter().flatten() {
        let old = (file.metadata.modified())
            .is_some_and(|time| time.elapsed().is_ok_and(|age| age > ABANDONED));
        if old && !file.name.is_some_and(|name| named.contains(&name)) {
            let _ = disk::remove(&file.path, Removal::File);
        }
    }
}

// the caches section of the storage file, where they were kept before they had files of their own
#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn read_old(reader: &mut StorageReader<'_>, store: &CacheStore) -> io::Result<()> {
    const MAX_OLD: usize = 1024;
    const MAX_OLD_BODY: usize = 16 * 1024 * 1024;
    for _ in 0..reader.read_count(MAX_OLD, "cache names")? {
        store.open(&reader.read_string(MAX_STORAGE_TEXT_BYTES, "cache name")?);
    }
    for _ in 0..reader.read_count(MAX_OLD, "caches")? {
        let cache = store.open(&reader.read_string(MAX_STORAGE_TEXT_BYTES, "cache name")?);
        let order = (0..reader.read_count(MAX_OLD, "cache entry order")?)
            .map(|_| reader.read_string(MAX_STORAGE_TEXT_BYTES, "cache entry key"))
            .collect::<io::Result<Vec<String>>>()?;
        let mut entries = Vec::new();
        for _ in 0..reader.read_count(MAX_OLD, "cache entries")? {
            let key = reader.read_string(MAX_STORAGE_TEXT_BYTES, "cache entry key")?;
            let url = reader.read_string(MAX_STORAGE_TEXT_BYTES, "cache request URL")?;
            let method = reader.read_string(MAX_STORAGE_HEADER_BYTES, "cache request method")?;
            let headers = read_headers(reader)?;
            let answer_url = reader.read_string(MAX_STORAGE_TEXT_BYTES, "cached response URL")?;
            let status = reader.read_u16()?;
            let status_text =
                reader.read_string(MAX_STORAGE_HEADER_BYTES, "cached response status text")?;
            let mime_type =
                reader.read_string(MAX_STORAGE_HEADER_BYTES, "cached response MIME type")?;
            let answer_headers = read_headers(reader)?;
            let body = reader.read_bytes(MAX_OLD_BODY, "cached response body")?;
            let redirected = reader.read_bool()?;
            let response_type =
                reader.read_string(MAX_STORAGE_HEADER_BYTES, "cached response type")?;
            if method != "GET" {
                continue;
            }
            let entry = Entry {
                url: without_fragment(&url),
                headers,
                answer: Answer {
                    url: answer_url,
                    status,
                    status_text,
                    mime_type,
                    headers: answer_headers,
                    redirected,
                    response_type,
                },
                body: store.body(body)?,
            };
            entries.push((order.iter().position(|known| *known == key), entry));
        }
        entries.sort_by_key(|(place, _)| *place);
        store.put(
            &cache,
            entries.into_iter().map(|(_, entry)| entry).collect(),
        );
    }
    Ok(())
}

fn without_fragment(url: &str) -> String {
    url.split('#').next().unwrap_or_default().to_string()
}

fn without_query(url: &str) -> &str {
    url.split('?').next().unwrap_or_default()
}

struct Asked {
    url: String,
    method: String,
    headers: BTreeMap<String, String>,
    // the scheme no cache keeps, for a data: or blob: address
    refused: Option<String>,
}

impl Asked {
    fn unsupported(&self) -> Option<String> {
        if let Some(scheme) = &self.refused {
            return Some(format!("Request scheme '{scheme}' is unsupported"));
        }
        (self.method != "GET").then(|| format!("Request method '{}' is unsupported", self.method))
    }
}

#[derive(Default)]
struct Options {
    search: bool,
    method: bool,
    vary: bool,
    cache: Option<String>,
}

struct Query {
    // everything, when no request was given
    asked: Option<Asked>,
    ignore: Options,
}

impl Query {
    fn matches(&self, entry: &Entry) -> bool {
        let Some(asked) = &self.asked else {
            return true;
        };
        if asked.refused.is_some() || (asked.method != "GET" && !self.ignore.method) {
            return false;
        }
        let same = match self.ignore.search {
            true => without_query(&entry.url) == without_query(&asked.url),
            false => entry.url == asked.url,
        };
        same && (self.ignore.vary || !entry.varies_from(&asked.headers))
    }

    fn all(&self, cache: &CacheRef) -> Vec<Entry> {
        locked(cache)
            .iter()
            .filter(|entry| self.matches(entry))
            .cloned()
            .collect()
    }
}

#[derive(Clone)]
pub(super) enum Item {
    Storage(Arc<CacheStore>),
    Cache(Arc<CacheStore>, CacheRef),
}

struct Wanted {
    asked: Asked,
    answer: Option<Answer>,
    body: Vec<u8>,
}

// a put or add whose responses are still arriving
pub(super) struct Batch {
    store: Arc<CacheStore>,
    cache: CacheRef,
    method: &'static str,
    wanted: RefCell<Vec<Wanted>>,
    waiting: Cell<usize>,
    result: PromiseHandle,
}

#[derive(Clone, Copy)]
enum Stage {
    Answered,
    Unanswered,
    Read,
    Broken,
}

#[derive(Clone)]
pub(super) struct Step {
    batch: Rc<Batch>,
    index: usize,
    stage: Stage,
}

impl Step {
    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        tracer.trace_promise(&self.batch.result);
    }
}

// what a cache keeps of a response, or why it keeps none of it
fn answer_of(response: &ResponseHandle) -> Result<Answer, &'static str> {
    if response.status == 206 {
        return Err("Partial response (status code 206) is unsupported");
    }
    let headers = response.headers.borrow().values.clone();
    if headers
        .get("vary")
        .is_some_and(|vary| vary.split(',').any(|name| name.trim() == "*"))
    {
        return Err("Vary header contains *");
    }
    if ScriptRuntime::unusable_response(response) {
        return Err("Response body is already used");
    }
    if let Some(hidden) = &response.hidden {
        return Ok(Answer {
            url: hidden.url.clone(),
            status: hidden.status,
            status_text: String::new(),
            mime_type: hidden.mime_type.clone(),
            headers: hidden.headers.clone(),
            redirected: false,
            response_type: response.response_type.clone(),
        });
    }
    Ok(Answer {
        url: response.url.clone(),
        status: response.status,
        status_text: response.status_text.clone(),
        mime_type: response.mime_type.clone(),
        headers,
        redirected: response.redirected,
        response_type: response.response_type.clone(),
    })
}

impl ScriptRuntime {
    pub(super) fn expose_caches(&mut self, store: Arc<CacheStore>) {
        self.caches = store.clone();
        let storage = self.cache_object("CacheStorage", Item::Storage(store));
        self.global
            .borrow_mut()
            .values
            .insert("caches".to_string(), storage);
    }

    fn cache_object(&self, interface: &'static str, item: Item) -> Value {
        let prototype = self.intrinsics.caches[interface].clone();
        Value::Object(new_object(JsObject::with_prototype(
            Some(prototype),
            ObjectClass::Caches(Box::new(item)),
        )))
    }

    // every member answers with a promise, whatever goes wrong
    pub(super) fn call_caches(
        &mut self,
        interface: &'static str,
        name: &'static str,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let outcome = self.cache_member(interface, name, this, arguments);
        Ok(Value::Promise(match outcome {
            Ok(Value::Promise(promise)) => promise,
            Ok(value) => self.fulfilled_promise(value),
            Err(error) => {
                let reason = self.take_thrown(error);
                self.rejected_promise_value(reason)
            }
        }))
    }

    fn cache_member(
        &mut self,
        interface: &'static str,
        name: &'static str,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let failed = format!("Failed to execute '{name}' on '{interface}': ");
        let item = match this.resolve() {
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::Caches(item) => Some(Item::clone(item)),
                _ => None,
            },
            _ => None,
        };
        let item =
            item.filter(|item| matches!(item, Item::Storage(_)) == (interface == "CacheStorage"));
        let Some(item) = item else {
            return Err(self.type_error(format!("{failed}Illegal invocation")));
        };
        let required = INTERFACES
            .iter()
            .filter(|(known, _)| *known == interface)
            .flat_map(|(_, methods)| *methods)
            .find(|(known, _)| *known == name)
            .map_or(0, |(_, length)| *length as usize);
        if arguments.len() < required {
            let plural = if required == 1 { "" } else { "s" };
            return Err(self.type_error(format!(
                "{failed}{required} argument{plural} required, but only {} present.",
                arguments.len()
            )));
        }
        match item {
            Item::Storage(store) => self.cache_storage_member(&store, name, arguments, &failed),
            Item::Cache(store, cache) => {
                self.one_cache_member(store, cache, name, arguments, &failed)
            }
        }
    }

    fn cache_storage_member(
        &mut self,
        store: &Arc<CacheStore>,
        name: &'static str,
        arguments: &[Value],
        failed: &str,
    ) -> Result<Value, ScriptError> {
        if name == "keys" {
            let names = store
                .fresh()
                .caches
                .iter()
                .map(|(name, _)| Value::String(name.as_str().into()))
                .collect();
            return Ok(Self::new_array(names));
        }
        if name == "match" {
            let query = self.cache_query(name, arguments, failed)?;
            let caches: Vec<CacheRef> = store
                .fresh()
                .caches
                .iter()
                .filter(|(name, _)| query.ignore.cache.as_ref().is_none_or(|only| only == name))
                .map(|(_, cache)| cache.clone())
                .collect();
            return Ok(caches
                .iter()
                .find_map(|cache| first_hit(store, cache, &query))
                .unwrap_or(Value::Undefined));
        }
        let cache = self.coerce_string(arguments[0].clone())?;
        if cache.len() > MAX_TEXT {
            return Err(self.type_error(format!("{failed}The cache name is too long")));
        }
        Ok(match name {
            "open" => {
                let cache = store.open(&cache);
                self.cache_object("Cache", Item::Cache(store.clone(), cache))
            }
            "has" => Value::Bool(store.fresh().find(&cache).is_some()),
            _ => Value::Bool(store.delete(&cache)),
        })
    }

    fn one_cache_member(
        &mut self,
        store: Arc<CacheStore>,
        cache: CacheRef,
        name: &'static str,
        arguments: &[Value],
        failed: &str,
    ) -> Result<Value, ScriptError> {
        match name {
            "add" => return self.cache_add(store, cache, name, vec![arguments[0].clone()], failed),
            "addAll" => {
                if is_primitive(&arguments[0].resolve()) {
                    return Err(self.type_error(format!(
                        "{failed}The provided value cannot be converted to a sequence."
                    )));
                }
                let iterator = self.get_property(&arguments[0], symbol_key!(iterator))?;
                if !operations::is_callable(&iterator) {
                    return Err(self.type_error(format!(
                        "{failed}The provided value cannot be converted to a sequence."
                    )));
                }
                let requests = self.iterate_to_vec(arguments[0].clone())?;
                return self.cache_add(store, cache, name, requests, failed);
            }
            "put" => return self.cache_put(store, cache, arguments, failed),
            _ => {}
        }
        let query = self.cache_query(name, arguments, failed)?;
        drop(store.fresh());
        Ok(match name {
            "match" => first_hit(&store, &cache, &query).unwrap_or(Value::Undefined),
            "matchAll" => Self::new_array(
                query
                    .all(&cache)
                    .iter()
                    .filter_map(|entry| response_of(&store, entry))
                    .collect(),
            ),
            "delete" => Value::Bool(store.remove(&cache, &query)),
            _ => {
                let mut requests = Vec::new();
                for entry in query.all(&cache) {
                    let url = if self.web_mode {
                        AppUrl::parse_web(&entry.url)
                    } else {
                        AppUrl::parse(&entry.url)
                    }
                    .map_err(|error| self.type_error(error.to_string()))?;
                    requests.push(Value::Request(request_handle(
                        url,
                        "GET".to_string(),
                        entry.headers,
                        Vec::new(),
                        cors::RequestPolicy::default(),
                        None,
                    )));
                }
                Self::new_array(requests)
            }
        })
    }

    fn cache_query(
        &mut self,
        name: &str,
        arguments: &[Value],
        failed: &str,
    ) -> Result<Query, ScriptError> {
        let everything = matches!(name, "keys" | "matchAll");
        let asked = match arguments.first() {
            Some(request) if !(everything && matches!(request, Value::Undefined)) => {
                Some(self.cache_request(request, failed)?)
            }
            _ => None,
        };
        let options = arguments.get(1).map_or(Value::Undefined, Value::resolve);
        let mut ignore = Options::default();
        if !matches!(options, Value::Undefined | Value::Null) {
            let kind = match failed.contains("CacheStorage") {
                true => "MultiCacheQueryOptions",
                false => "CacheQueryOptions",
            };
            if is_primitive(&options) {
                return Err(self.type_error(format!(
                    "{failed}The provided value is not of type '{kind}'."
                )));
            }
            ignore.method = self.get_property(&options, "ignoreMethod")?.truthy();
            ignore.search = self.get_property(&options, "ignoreSearch")?.truthy();
            ignore.vary = self.get_property(&options, "ignoreVary")?.truthy();
            if kind == "MultiCacheQueryOptions" {
                match self.get_property(&options, "cacheName")? {
                    Value::Undefined => {}
                    name => ignore.cache = Some(self.coerce_string(name)?),
                }
            }
        }
        Ok(Query { asked, ignore })
    }

    fn cache_request(&mut self, value: &Value, failed: &str) -> Result<Asked, ScriptError> {
        let refused = |address: &str| {
            address
                .split(':')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase()
        };
        if let Value::Request(request) = value.resolve() {
            return Ok(Asked {
                url: without_fragment(&request.url.to_string()),
                method: request.method.clone(),
                headers: request.headers.borrow().values.clone(),
                refused: request.policy.held.as_deref().map(refused),
            });
        }
        let reference = self.coerce_string(value.clone())?;
        let held = held_address(&reference);
        let url = match &held {
            Some(address) => address.clone(),
            None => {
                let resolved = self
                    .script_base()
                    .and_then(|base| base.resolve(&reference).ok());
                let Some(url) = resolved else {
                    return Err(
                        self.type_error(format!("{failed}Failed to parse URL from {reference}"))
                    );
                };
                without_fragment(&url.to_string())
            }
        };
        Ok(Asked {
            url,
            method: "GET".to_string(),
            headers: BTreeMap::new(),
            refused: held.as_deref().map(refused),
        })
    }

    fn cache_put(
        &mut self,
        store: Arc<CacheStore>,
        cache: CacheRef,
        arguments: &[Value],
        failed: &str,
    ) -> Result<Value, ScriptError> {
        let Value::Response(response) = arguments[1].resolve() else {
            return Err(self.type_error(format!("{failed}parameter 2 is not of type 'Response'.")));
        };
        let asked = self.cache_request(&arguments[0], failed)?;
        if let Some(reason) = asked.unsupported() {
            return Err(self.type_error(format!("{failed}{reason}")));
        }
        let batch = Rc::new(Batch {
            store,
            cache,
            method: "put",
            wanted: RefCell::new(vec![Wanted {
                asked,
                answer: None,
                body: Vec::new(),
            }]),
            waiting: Cell::new(1),
            result: Self::pending_promise(),
        });
        self.take_answer(&batch, 0, &response)?;
        Ok(Value::Promise(batch.result.clone()))
    }

    fn cache_add(
        &mut self,
        store: Arc<CacheStore>,
        cache: CacheRef,
        method: &'static str,
        requests: Vec<Value>,
        failed: &str,
    ) -> Result<Value, ScriptError> {
        let mut wanted = Vec::new();
        let mut inputs = Vec::new();
        for request in requests {
            let asked = self.cache_request(&request, failed)?;
            if let Some(reason) = asked.unsupported() {
                return Err(self.type_error(format!("{failed}{reason}")));
            }
            inputs.push(match request.resolve() {
                request @ Value::Request(_) => request,
                _ => Value::String(asked.url.as_str().into()),
            });
            wanted.push(Wanted {
                asked,
                answer: None,
                body: Vec::new(),
            });
        }
        if wanted.is_empty() {
            return Ok(Value::Undefined);
        }
        let batch = Rc::new(Batch {
            store,
            cache,
            method,
            waiting: Cell::new(wanted.len()),
            wanted: RefCell::new(wanted),
            result: Self::pending_promise(),
        });
        for (index, input) in inputs.into_iter().enumerate() {
            let answer = self.fetch(&[input], Directive::Connect, "Fetch", None);
            self.await_step(&batch, index, answer, Stage::Answered, Stage::Unanswered)?;
        }
        Ok(Value::Promise(batch.result.clone()))
    }

    fn await_step(
        &mut self,
        batch: &Rc<Batch>,
        index: usize,
        promise: PromiseHandle,
        done: Stage,
        failed: Stage,
    ) -> Result<(), ScriptError> {
        let [done, failed] = [done, failed].map(|stage| {
            let step = Step {
                batch: batch.clone(),
                index,
                stage,
            };
            self.native_function(Native::CacheStep(Rc::new(step)), "", 1)
        });
        self.promise_then(promise, Some(&done), Some(&failed))?;
        Ok(())
    }

    pub(super) fn step_cache(
        &mut self,
        step: &Step,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let batch = &step.batch;
        let value = arguments.first().cloned().unwrap_or(Value::Undefined);
        match (step.stage, value) {
            (Stage::Answered, Value::Response(response)) => {
                if (200..300).contains(&response.status) {
                    self.take_answer(batch, step.index, &response)?;
                } else {
                    self.fail_batch(batch, "TypeError", "Request failed");
                }
            }
            (Stage::Read, Value::Bytes(bytes)) => {
                batch.wanted.borrow_mut()[step.index].body = bytes.borrow().to_vec();
                self.finish_part(batch);
            }
            (Stage::Unanswered, reason) => {
                self.settle_promise(&batch.result, PromiseOutcome::Rejected(reason));
            }
            _ => {
                let reason = format!("Cache.{}() encountered a network error", batch.method);
                self.fail_batch(batch, "NetworkError", &reason);
            }
        }
        Ok(Value::Undefined)
    }

    fn fail_batch(&mut self, batch: &Batch, name: &str, reason: &str) {
        let message = format!("Failed to execute '{}' on 'Cache': {reason}", batch.method);
        let error = match name {
            "TypeError" => self.make_error(name, &message),
            _ => dom_exception(name, &message),
        };
        self.settle_promise(&batch.result, PromiseOutcome::Rejected(error));
    }

    // uses the response up at once, though a stream may take its time to end
    fn take_answer(
        &mut self,
        batch: &Rc<Batch>,
        index: usize,
        response: &ResponseHandle,
    ) -> Result<(), ScriptError> {
        match answer_of(response) {
            Ok(answer) => batch.wanted.borrow_mut()[index].answer = Some(answer),
            Err(reason) => {
                self.fail_batch(batch, "TypeError", reason);
                return Ok(());
            }
        }
        if let Some(hidden) = &response.hidden {
            batch.wanted.borrow_mut()[index].body = hidden.body.clone();
            self.finish_part(batch);
            return Ok(());
        }
        let Some(stream) = Self::script_body(&response.stream) else {
            batch.wanted.borrow_mut()[index].body = self.consume_response_body(response)?;
            self.finish_part(batch);
            return Ok(());
        };
        let read = self.collect_body(&stream, streams::BodyKind::Bytes, String::new())?;
        if let Value::Promise(read) = read {
            self.await_step(batch, index, read, Stage::Read, Stage::Broken)?;
        }
        Ok(())
    }

    fn finish_part(&mut self, batch: &Rc<Batch>) {
        batch.waiting.set(batch.waiting.get() - 1);
        if batch.waiting.get() > 0
            || !matches!(batch.result.borrow().outcome, PromiseOutcome::Pending)
        {
            return;
        }
        match store_batch(batch) {
            Ok(()) => {
                self.settle_promise(&batch.result, PromiseOutcome::Fulfilled(Value::Undefined))
            }
            Err((name, reason)) => self.fail_batch(batch, name, &reason),
        }
    }
}

// all of the batch goes in, or none of it
fn store_batch(batch: &Batch) -> Result<(), (&'static str, String)> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut twice: Vec<String> = Vec::new();
    let mut bodies = Vec::new();
    for wanted in batch.wanted.take() {
        let Some(answer) = wanted.answer else {
            continue;
        };
        let entry = Entry {
            url: wanted.asked.url,
            headers: wanted.asked.headers,
            answer,
            body: Arc::new(Body::Memory(Vec::new())),
        };
        let known = entries
            .iter()
            .any(|known| known.url == entry.url && !known.varies_from(&entry.headers));
        if known && !twice.contains(&entry.url) {
            twice.push(entry.url.clone());
        }
        entries.push(entry);
        bodies.push(wanted.body);
    }
    if !twice.is_empty() {
        let twice = twice.join(", ");
        return Err((
            "InvalidStateError",
            format!("Cache.addAll(): duplicate requests ({twice})"),
        ));
    }
    let store = &batch.store;
    let size: u64 = bodies.iter().map(|body| body.len() as u64).sum();
    let fits = store.used().saturating_add(size) <= store.quota()
        // what the index could not hold is refused here, where the page can still hear of it
        && entries
            .iter()
            .all(|entry| entry.encode(&mut StorageWriter::new()).is_ok());
    if !fits {
        return Err(("QuotaExceededError", "Quota exceeded.".to_string()));
    }
    for (entry, body) in entries.iter_mut().zip(bodies) {
        entry.body = store
            .body(body)
            .map_err(|_| ("UnknownError", "Unexpected internal error.".to_string()))?;
    }
    store.put(&batch.cache, entries);
    Ok(())
}

fn first_hit(store: &CacheStore, cache: &CacheRef, query: &Query) -> Option<Value> {
    let found = locked(cache)
        .iter()
        .find(|entry| query.matches(entry))
        .cloned();
    response_of(store, &found?)
}

// nothing when the body's file went missing or was cut short
fn response_of(store: &CacheStore, entry: &Entry) -> Option<Value> {
    let answer = entry.answer.clone();
    if matches!(&*answer.response_type, "opaque" | "opaqueredirect") {
        return Some(cors::Filtered::opaque(
            answer.response_type,
            HiddenResponse {
                url: answer.url,
                status: answer.status,
                mime_type: answer.mime_type,
                headers: answer.headers,
                body: store.read(entry)?,
            },
        ));
    }
    Some(Value::Response(Rc::new(response_data(
        answer.url,
        answer.status,
        answer.status_text,
        answer.mime_type,
        headers_handle(answer.headers, true),
        Some(store.read(entry)?),
        ResponseMetadata {
            redirected: answer.redirected,
            response_type: answer.response_type,
        },
    ))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_in(runtime: &mut ScriptRuntime, source: &str) -> Vec<String> {
        runtime
            .evaluate_script(&format!(
                r#"
                (async () => {{
                    const text = async found => (await found)?.text() ?? "none";
                    const paths = list => list.map(item => new URL(item.url).pathname).join();
                    const failure = work => work.then(() => "fine", error => error.name + ": " + error.message);
                    {source}
                }})().catch(error => console.log("failed " + error));
                "#
            ))
            .unwrap();
        for _ in 0..10 {
            runtime.advance_time(3).unwrap();
        }
        runtime.logs().to_vec()
    }

    fn page(storage: Option<StorageHandle>, resources: ResourceBundle) -> ScriptRuntime {
        let document = Document::parse("<!DOCTYPE html><body></body>").unwrap();
        ScriptRuntime::with_context(
            Rc::new(RefCell::new(document)),
            Some(resources),
            None,
            Some(AppUrl::parse("https://app.ceri.invalid/").unwrap()),
            storage,
            None,
            None,
        )
    }

    fn run(source: &str) -> Vec<String> {
        let mut resources = ResourceBundle::default();
        for path in ["/one.txt", "/two.txt"] {
            resources
                .insert(path, "text/plain", path.as_bytes().to_vec())
                .unwrap();
        }
        run_in(&mut page(None, resources), source)
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("ceri-caches-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }

        fn page(&self) -> (ScriptRuntime, StorageHandle) {
            let storage: StorageHandle = Rc::new(RefCell::new(
                StorageData::load_from_directory(&self.0).unwrap(),
            ));
            (
                page(Some(storage.clone()), ResourceBundle::default()),
                storage,
            )
        }

        fn bodies(&self) -> usize {
            fs::read_dir(self.0.join("caches"))
                .unwrap()
                .filter(|file| {
                    let name = file.as_ref().unwrap().file_name();
                    uuid_like(&name.to_string_lossy())
                })
                .count()
        }
    }

    fn uuid_like(name: &str) -> bool {
        name.len() == 36 && !name.contains('.')
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_cache_matches_by_address_query_method_and_vary() {
        assert_eq!(
            run(r#"
                const cache = await caches.open("a");
                await cache.put("/x?a=1#top", new Response("one"));
                await cache.put("/x?a=2", new Response("two"));
                console.log(await text(cache.match("/x?a=1#other")), await text(cache.match("/x")));
                console.log(await text(cache.match("/x", { ignoreSearch: true })), (await cache.matchAll("/x", { ignoreSearch: true })).length);
                const post = new Request("/x?a=1", { method: "POST" });
                console.log(await text(cache.match(post)), await text(cache.match(post, { ignoreMethod: true })));
                const asking = lang => new Request("/v", { headers: { "accept-language": lang } });
                await cache.put(asking("de"), new Response("hallo", { headers: { vary: "Accept-Language" } }));
                console.log(await text(cache.match(asking("en"))), await text(cache.match(asking("de"))), await text(cache.match(asking("en"), { ignoreVary: true })));
                await cache.put("/x?a=1", new Response("again"));
                console.log(paths(await cache.keys()), await text(cache.match("/x", { ignoreSearch: true })));
                console.log(await cache.delete("/x", { ignoreSearch: true }), await cache.delete("/x?a=1"), paths(await cache.keys()));
            "#),
            [
                "one none",
                "one 2",
                "none one",
                "none hallo hallo",
                "/x,/v,/x two",
                "true false /v",
            ]
        );
    }

    #[test]
    fn adding_several_addresses_stores_all_of_them_or_none() {
        assert_eq!(
            run(r#"
                const cache = await caches.open("a");
                console.log(await failure(cache.addAll(["/one.txt", "/missing.txt"])), (await cache.keys()).length);
                console.log(await failure(cache.addAll(["/one.txt", "/one.txt"])), (await cache.keys()).length);
                await cache.addAll(["/one.txt", "/two.txt"]);
                console.log(paths(await cache.keys()), await text(caches.match("/two.txt")));
            "#),
            [
                "TypeError: Failed to execute 'addAll' on 'Cache': Request failed 0",
                "InvalidStateError: Failed to execute 'addAll' on 'Cache': Cache.addAll(): duplicate requests (https://app.ceri.invalid/one.txt) 0",
                "/one.txt,/two.txt /two.txt",
            ]
        );
    }

    #[test]
    fn storing_waits_for_a_streamed_body_and_refuses_a_used_one() {
        assert_eq!(
            run(r#"
                const cache = await caches.open("a");
                const stream = new ReadableStream({
                    async start(controller) {
                        controller.enqueue(new Uint8Array([104, 105]));
                        await new Promise(resolve => setTimeout(resolve, 2));
                        controller.enqueue(new Uint8Array([33]));
                        controller.close();
                    },
                });
                await cache.put("/s", new Response(stream));
                console.log(await text(cache.match("/s")));
                const broken = new ReadableStream({ start(controller) { controller.error(new Error("no")); } });
                console.log(await failure(cache.put("/b", new Response(broken))));
                const used = new Response("x");
                const first = cache.put("/u", used);
                console.log(used.bodyUsed, await failure(cache.put("/u", used)), await failure(first));
            "#),
            [
                "hi!",
                "NetworkError: Failed to execute 'put' on 'Cache': Cache.put() encountered a network error",
                "true TypeError: Failed to execute 'put' on 'Cache': Response body is already used fine",
            ]
        );
    }

    #[test]
    fn caches_come_back_from_disk_and_dropped_bodies_leave_it() {
        let folder = Folder::new("disk");
        {
            let (mut runtime, storage) = folder.page();
            let logs = run_in(
                &mut runtime,
                r#"
                await caches.open("empty");
                const cache = await caches.open("kept");
                await cache.put("/a", new Response("first"));
                await cache.put("/a", new Response("second", { status: 203, headers: { "x-kept": "yes" } }));
                await (await caches.open("gone")).put("/g", new Response("gone"));
                await caches.delete("gone");
                console.log("done");
                "#,
            );
            assert_eq!(logs, ["done"]);
            assert_eq!(folder.bodies(), 3);
            runtime.collect_garbage();
            storage.borrow().persist().unwrap();
            assert_eq!(folder.bodies(), 1);
        }
        let (mut runtime, _storage) = folder.page();
        assert_eq!(
            run_in(
                &mut runtime,
                r#"
                const found = await caches.match("/a");
                console.log(await caches.keys(), found.status, found.headers.get("x-kept"), await found.text());
                "#,
            )
            .len(),
            1
        );
        assert!(
            runtime.logs()[0].ends_with("203 yes second"),
            "{}",
            runtime.logs()[0]
        );
        assert!(runtime.logs()[0].contains("empty") && !runtime.logs()[0].contains("gone"));
    }

    #[test]
    fn pages_with_the_same_storage_directory_share_their_caches() {
        let folder = Folder::new("shared");
        let (mut first, _kept) = folder.page();
        let (mut second, _also) = folder.page();
        run_in(
            &mut first,
            r#"await (await caches.open("a")).put("/x", new Response("from the first"));"#,
        );
        assert_eq!(
            run_in(
                &mut second,
                r#"console.log(await text(caches.match("/x")));"#
            ),
            ["from the first"]
        );
    }

    // two processes have a store each over the same files
    #[test]
    fn stores_of_two_processes_see_what_the_other_one_keeps() {
        let folder = Folder::new("processes");
        let open = || Arc::new(CacheStore::read_from(folder.0.join("caches")).unwrap());
        let page = |store: &Arc<CacheStore>| {
            let mut runtime = page(None, ResourceBundle::default());
            runtime.expose_caches(store.clone());
            runtime
        };
        let (one, two) = (open(), open());
        let (mut first, mut second) = (page(&one), page(&two));
        run_in(
            &mut first,
            r#"globalThis.held = await caches.open("a"); await held.put("/x", new Response("one"));"#,
        );
        assert_eq!(
            run_in(
                &mut second,
                r#"
                console.log(await text(caches.match("/x")));
                await (await caches.open("a")).put("/y", new Response("two"));
                await (await caches.open("a")).delete("/x");
                "#
            ),
            ["one"]
        );
        assert_eq!(
            run_in(
                &mut first,
                r#"console.log(paths(await held.keys()), await text(held.match("/y")), await text(held.match("/x")));"#
            ),
            ["/y two none"]
        );
        run_in(&mut second, r#"await caches.delete("a");"#);
        assert_eq!(
            run_in(&mut first, r#"console.log((await caches.keys()).length);"#),
            ["/y two none", "0"]
        );
    }

    #[test]
    fn a_response_no_page_may_read_is_kept_whole_behind_its_mask() {
        let mut runtime = page(None, ResourceBundle::default());
        let hidden = HiddenResponse {
            url: "https://cdn.test/a.png".to_string(),
            status: 200,
            mime_type: "image/png".to_string(),
            headers: BTreeMap::from([("x-secret".to_string(), "1".to_string())]),
            body: b"pixels".to_vec(),
        };
        let opaque = cors::Filtered::opaque("opaque".to_string(), hidden);
        runtime
            .global
            .borrow_mut()
            .values
            .insert("opaque".to_string(), opaque);
        assert_eq!(
            run_in(
                &mut runtime,
                r#"
                const cache = await caches.open("a");
                await cache.put("/pic", opaque.clone());
                globalThis.back = await cache.match("/pic");
                console.log(back.type, back.status, back.url === "", [...back.headers].length, (await back.text()).length);
                "#
            ),
            ["opaque 0 true 0 0"]
        );
        let back = runtime.lookup_global("back");
        let Some(Value::Response(back)) = back.map(|back| back.resolve()) else {
            panic!("no response came back");
        };
        assert_eq!(back.hidden.as_ref().unwrap().body, b"pixels");
    }

    #[test]
    fn caches_from_the_old_storage_file_move_to_their_own() {
        let folder = Folder::new("old");
        fs::create_dir_all(&folder.0).unwrap();
        let mut file = encode_storage(&StorageData::new()).unwrap();
        // the two counts of an empty caches section end the file
        file.truncate(file.len() - 8);
        let mut old = StorageWriter::new();
        old.write_count(1, 1, "names").unwrap();
        old.write_string("shell", 99, "name").unwrap();
        old.write_count(1, 1, "caches").unwrap();
        old.write_string("shell", 99, "name").unwrap();
        old.write_count(1, 1, "order").unwrap();
        old.write_string("GET\nhttps://app.ceri.invalid/o", 99, "key")
            .unwrap();
        old.write_count(1, 1, "entries").unwrap();
        for text in [
            "GET\nhttps://app.ceri.invalid/o",
            "https://app.ceri.invalid/o",
            "GET",
        ] {
            old.write_string(text, 99, "request").unwrap();
        }
        write_headers(&mut old, &BTreeMap::new()).unwrap();
        old.write_string("https://app.ceri.invalid/o", 99, "url")
            .unwrap();
        old.write_u16(207);
        old.write_string("", 99, "status text").unwrap();
        old.write_string("text/plain", 99, "type").unwrap();
        write_headers(&mut old, &BTreeMap::new()).unwrap();
        old.write_bytes(b"kept", 99, "body").unwrap();
        old.write_bool(false);
        old.write_string("default", 99, "response type").unwrap();
        file.extend_from_slice(&old.bytes);
        fs::write(folder.0.join(STORAGE_FILE_NAME), &file).unwrap();

        let source = r#"
            const found = await caches.match("/o");
            console.log(found.status, await found.text(), (await caches.keys()).join());
        "#;
        {
            let (mut runtime, storage) = folder.page();
            assert_eq!(run_in(&mut runtime, source), ["207 kept shell"]);
            storage.borrow().persist().unwrap();
        }
        assert!(fs::read(folder.0.join(STORAGE_FILE_NAME)).unwrap().len() < file.len());
        let (mut runtime, _storage) = folder.page();
        assert_eq!(run_in(&mut runtime, source), ["207 kept shell"]);
    }
}
