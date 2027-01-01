// indexeddb's keys, key paths, stores and files, none of which run script

use super::super::*;
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::io::{Read, Seek, Write};
use std::ops::Bound;

pub(super) type DatabaseRef = Rc<RefCell<DatabaseData>>;
pub(super) type StoreRef = Rc<RefCell<StoreData>>;
pub(super) type IndexRef = Rc<RefCell<IndexData>>;
pub(super) type Pair = (Key, Key);

const FILE_MAGIC: &[u8] = b"CERI-IDB\0";
const FILE_VERSION: u32 = 1;
const MAX_FILE_BYTES: usize = 1024 * 1024 * 1024;
const MAX_FILE_ITEMS: usize = u32::MAX as usize;
const MAX_FILE_TEXT_BYTES: usize = 16 * 1024 * 1024;
// how much of a file is read for its name and version
const HEAD_BYTES: u64 = 64 * 1024;
// what a file may carry on top of twice its database before it is written anew
const FILE_SLACK_BYTES: usize = 1024 * 1024;
const MAX_DATABASE_BYTES: usize = 256 * 1024 * 1024;
pub(super) const MAX_GENERATED_KEY: u64 = 1 << 53;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Number(f64);

impl Eq for Number {}

impl PartialOrd for Number {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Number {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl Number {
    // adding zero turns -0 into 0, which are one key
    fn new(value: f64) -> Option<Self> {
        (!value.is_nan()).then_some(Self(value + 0.0))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Text(pub(super) String);

impl PartialOrd for Text {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Text {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.encode_utf16().cmp(other.0.encode_utf16())
    }
}

// the variants are in the order the types sort in; top is above every key and only bounds ranges
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Key {
    Number(Number),
    Date(Number),
    Text(Text),
    Binary(Vec<u8>),
    Array(Vec<Key>),
    Top,
}

impl Key {
    const LOWEST: Self = Self::Number(Number(f64::NEG_INFINITY));

    pub(super) fn generated(value: u64) -> Self {
        Self::Number(Number(value as f64))
    }

    pub(super) fn from_clone(value: &CloneValue) -> Option<Self> {
        let (root, nodes) = split_graph(value);
        Self::read(root, nodes, 0, &mut MAX_CLONE_NODES.clone())
    }

    fn read(
        value: &CloneValue,
        nodes: &[CloneValue],
        depth: usize,
        budget: &mut usize,
    ) -> Option<Self> {
        *budget = budget.checked_sub(1)?;
        if depth > MAX_CLONE_DEPTH {
            return None;
        }
        Some(match resolve(value, nodes) {
            CloneValue::Number(number) => Self::Number(Number::new(*number)?),
            CloneValue::Date(time) => Self::Date(Number::new(*time)?),
            CloneValue::String(text) => Self::Text(Text(text.clone())),
            CloneValue::Array(items) => Self::Array(
                items
                    .iter()
                    .map(|item| Self::read(item, nodes, depth + 1, budget))
                    .collect::<Option<_>>()?,
            ),
            // a key has every element up to its length
            CloneValue::SparseArray { length, properties } => Self::Array(
                (0..*length as usize)
                    .map(|index| {
                        let (name, item) = properties.get(index)?;
                        (*name == index.to_string())
                            .then(|| Self::read(item, nodes, depth + 1, budget))?
                    })
                    .collect::<Option<_>>()?,
            ),
            CloneValue::Bytes(bytes) | CloneValue::TypedArray(_, bytes) => {
                Self::Binary(bytes.clone())
            }
            CloneValue::TypedView {
                buffer,
                byte_offset,
                byte_length,
                ..
            }
            | CloneValue::DataView {
                buffer,
                byte_offset,
                byte_length,
            } => match resolve(buffer, nodes) {
                CloneValue::Bytes(bytes) => Self::Binary(
                    bytes
                        .get(*byte_offset..byte_offset.checked_add(*byte_length)?)?
                        .to_vec(),
                ),
                _ => return None,
            },
            _ => return None,
        })
    }

    pub(super) fn to_clone(&self) -> CloneValue {
        match self {
            Self::Number(number) => CloneValue::Number(number.0),
            Self::Date(time) => CloneValue::Date(time.0),
            Self::Text(text) => CloneValue::String(text.0.clone()),
            Self::Binary(bytes) => CloneValue::Bytes(bytes.clone()),
            Self::Array(items) => CloneValue::Array(items.iter().map(Self::to_clone).collect()),
            Self::Top => CloneValue::Undefined,
        }
    }

    pub(super) fn to_value(&self) -> Value {
        self.to_clone().into_value().unwrap_or(Value::Undefined)
    }

    // the generator's next number once this key was given explicitly
    pub(super) fn after(&self) -> Option<u64> {
        match self {
            Self::Number(number) if number.0 >= 1.0 => {
                Some((number.0.floor().min(MAX_GENERATED_KEY as f64) as u64) + 1)
            }
            _ => None,
        }
    }

    fn size(&self) -> usize {
        match self {
            Self::Number(_) | Self::Date(_) | Self::Top => 8,
            Self::Text(text) => text.0.len(),
            Self::Binary(bytes) => bytes.len(),
            Self::Array(items) => items.iter().map(|item| 8 + item.size()).sum(),
        }
    }
}

fn split_graph(value: &CloneValue) -> (&CloneValue, &[CloneValue]) {
    match value {
        CloneValue::Graph { nodes, root } => (root, nodes),
        other => (other, &[]),
    }
}

fn resolve<'a>(value: &'a CloneValue, nodes: &'a [CloneValue]) -> &'a CloneValue {
    match value {
        CloneValue::Ref(index) => nodes.get(*index).unwrap_or(value),
        other => other,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum KeyPath {
    One(String),
    Many(Vec<String>),
}

impl KeyPath {
    pub(super) fn is_valid(&self) -> bool {
        match self {
            Self::One(path) => valid_path(path),
            Self::Many(paths) => !paths.is_empty() && paths.iter().all(|path| valid_path(path)),
        }
    }

    // the key found at the path: none when a part is missing, an error when it is not a key
    pub(super) fn key(&self, value: &CloneValue) -> Result<Option<Key>, ()> {
        let (root, nodes) = split_graph(value);
        let one = |path: &str| -> Result<Option<Key>, ()> {
            let Some(found) = follow(root, nodes, path) else {
                return Ok(None);
            };
            Key::read(&found, nodes, 0, &mut MAX_CLONE_NODES.clone())
                .map(Some)
                .ok_or(())
        };
        match self {
            Self::One(path) => one(path),
            Self::Many(paths) => {
                let mut keys = Vec::with_capacity(paths.len());
                for path in paths {
                    let Some(key) = one(path)? else {
                        return Ok(None);
                    };
                    keys.push(key);
                }
                Ok(Some(Key::Array(keys)))
            }
        }
    }

    // whether a generated key can be written at the path
    pub(super) fn can_inject(&self, value: &CloneValue) -> bool {
        let Self::One(path) = self else {
            return false;
        };
        let (mut at, nodes) = split_graph(value);
        for name in path.split('.') {
            let CloneValue::Object(entries) = resolve(at, nodes) else {
                return false;
            };
            match entries.iter().find(|(key, _)| key == name) {
                Some((_, next)) => at = next,
                None => return true,
            }
        }
        true
    }

    pub(super) fn inject(&self, value: &mut CloneValue, key: &Key) {
        let Self::One(path) = self else {
            return;
        };
        let mut none = Vec::new();
        let (root, nodes) = match value {
            CloneValue::Graph { nodes, root } => (&mut **root, nodes),
            other => (other, &mut none),
        };
        let names: Vec<&str> = path.split('.').collect();
        let mut rest = &names[..];
        let mut start = None;
        // each reference restarts the walk at the node it names
        'node: loop {
            let mut at = match start {
                None => &mut *root,
                Some(index) => match nodes.get_mut(index) {
                    Some(node) => node,
                    None => return,
                },
            };
            loop {
                match at {
                    CloneValue::Ref(index) => {
                        start = Some(*index);
                        continue 'node;
                    }
                    CloneValue::Object(entries) => {
                        let position = entries
                            .iter()
                            .position(|(name, _)| name == rest[0])
                            .unwrap_or_else(|| {
                                entries.push((rest[0].to_string(), CloneValue::Object(Vec::new())));
                                entries.len() - 1
                            });
                        at = &mut entries[position].1;
                        rest = &rest[1..];
                        if rest.is_empty() {
                            *at = key.to_clone();
                            return;
                        }
                    }
                    _ => return,
                }
            }
        }
    }
}

fn valid_path(path: &str) -> bool {
    path.is_empty()
        || path.split('.').all(|name| {
            let mut characters = name.chars();
            characters
                .next()
                .is_some_and(|first| first.is_alphabetic() || matches!(first, '_' | '$'))
                && characters.all(|next| {
                    next.is_alphanumeric() || matches!(next, '_' | '$' | '\u{200c}' | '\u{200d}')
                })
        })
}

// the elements an array has, or none for anything else
fn array_items(value: &CloneValue) -> Option<Vec<&CloneValue>> {
    match value {
        CloneValue::Array(items) => Some(items.iter().collect()),
        CloneValue::SparseArray { properties, .. } => Some(
            properties
                .iter()
                .take_while(|(name, _)| super::super::object::array_index(name).is_some())
                .map(|(_, item)| item)
                .collect(),
        ),
        _ => None,
    }
}

fn follow<'a>(
    root: &'a CloneValue,
    nodes: &'a [CloneValue],
    path: &str,
) -> Option<std::borrow::Cow<'a, CloneValue>> {
    use std::borrow::Cow;
    let mut at = Cow::Borrowed(root);
    if path.is_empty() {
        return Some(at);
    }
    for name in path.split('.') {
        let Cow::Borrowed(value) = at else {
            return None;
        };
        at = match (resolve(value, nodes), name) {
            (CloneValue::SparseArray { length, .. }, "length") => {
                Cow::Owned(CloneValue::Number(f64::from(*length)))
            }
            (
                CloneValue::Object(entries)
                | CloneValue::SparseArray {
                    properties: entries,
                    ..
                },
                _,
            ) => Cow::Borrowed(&entries.iter().find(|(key, _)| key == name)?.1),
            (CloneValue::String(text), "length") => {
                Cow::Owned(CloneValue::Number(text.encode_utf16().count() as f64))
            }
            (CloneValue::Array(items), "length") => {
                Cow::Owned(CloneValue::Number(items.len() as f64))
            }
            (CloneValue::Blob { bytes, .. } | CloneValue::File { bytes, .. }, "size") => {
                Cow::Owned(CloneValue::Number(bytes.len() as f64))
            }
            (CloneValue::Blob { mime_type, .. } | CloneValue::File { mime_type, .. }, "type") => {
                Cow::Owned(CloneValue::String(mime_type.clone()))
            }
            (CloneValue::File { name, .. }, "name") => Cow::Owned(CloneValue::String(name.clone())),
            (CloneValue::File { last_modified, .. }, "lastModified") => {
                Cow::Owned(CloneValue::Number(*last_modified as f64))
            }
            _ => return None,
        };
    }
    Some(at)
}

pub(super) fn encode(value: &CloneValue) -> io::Result<Rc<[u8]>> {
    let mut writer = StorageWriter::new();
    write_clone_value(&mut writer, value, 0)?;
    Ok(writer.bytes.into())
}

pub(super) fn decode(bytes: &[u8]) -> io::Result<CloneValue> {
    read_clone_value(
        &mut StorageReader::new(bytes),
        &mut CloneReadContext::new(MAX_IDB_VALUE_BYTES),
        0,
    )
}

#[derive(Clone, Debug)]
pub(crate) struct KeyRange {
    pub(super) lower: Option<Key>,
    pub(super) upper: Option<Key>,
    pub(super) lower_open: bool,
    pub(super) upper_open: bool,
}

impl KeyRange {
    pub(super) const ALL: Self = Self {
        lower: None,
        upper: None,
        lower_open: true,
        upper_open: true,
    };

    pub(super) fn only(key: Key) -> Self {
        Self {
            lower: Some(key.clone()),
            upper: Some(key),
            lower_open: false,
            upper_open: false,
        }
    }

    pub(super) fn includes(&self, key: &Key) -> bool {
        let above = self
            .lower
            .as_ref()
            .is_none_or(|lower| match key.cmp(lower) {
                Ordering::Less => false,
                Ordering::Equal => !self.lower_open,
                Ordering::Greater => true,
            });
        above
            && self
                .upper
                .as_ref()
                .is_none_or(|upper| match key.cmp(upper) {
                    Ordering::Less => true,
                    Ordering::Equal => !self.upper_open,
                    Ordering::Greater => false,
                })
    }

    fn bounds(&self) -> (Bound<Pair>, Bound<Pair>) {
        let lower = match &self.lower {
            None => Bound::Unbounded,
            Some(key) if self.lower_open => Bound::Excluded((key.clone(), Key::Top)),
            Some(key) => Bound::Included((key.clone(), Key::LOWEST)),
        };
        let upper = match &self.upper {
            None => Bound::Unbounded,
            Some(key) if self.upper_open => Bound::Excluded((key.clone(), Key::LOWEST)),
            Some(key) => Bound::Included((key.clone(), Key::Top)),
        };
        (lower, upper)
    }
}

// btree ranges panic on bounds that cross
fn crossed<T: Ord>(lower: &Bound<T>, upper: &Bound<T>) -> bool {
    match (lower, upper) {
        (Bound::Excluded(low), Bound::Excluded(high)) => low >= high,
        (
            Bound::Included(low) | Bound::Excluded(low),
            Bound::Included(high) | Bound::Excluded(high),
        ) => low > high,
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Direction {
    pub(super) reverse: bool,
    pub(super) unique: bool,
}

impl Direction {
    pub(super) fn parse(name: &str) -> Option<Self> {
        let (reverse, unique) = match name {
            "next" => (false, false),
            "nextunique" => (false, true),
            "prev" => (true, false),
            "prevunique" => (true, true),
            _ => return None,
        };
        Some(Self { reverse, unique })
    }

    pub(super) fn name(self) -> &'static str {
        match (self.reverse, self.unique) {
            (false, false) => "next",
            (false, true) => "nextunique",
            (true, false) => "prev",
            (true, true) => "prevunique",
        }
    }
}

// records are read through pairs of key and primary key, which are the same key in a store
#[derive(Clone)]
pub(super) enum Source {
    Store(StoreRef),
    Index(StoreRef, IndexRef),
}

impl Source {
    pub(super) fn store(&self) -> &StoreRef {
        match self {
            Self::Store(store) | Self::Index(store, _) => store,
        }
    }

    fn first(&self, lower: Bound<Pair>, upper: Bound<Pair>, reverse: bool) -> Option<Pair> {
        match self {
            Self::Store(store) => {
                let (lower, upper) = (lower.map(|pair| pair.0), upper.map(|pair| pair.0));
                if crossed(&lower, &upper) {
                    return None;
                }
                let store = store.borrow();
                let mut range = store.records.range((lower, upper));
                let (key, _) = if reverse {
                    range.next_back()
                } else {
                    range.next()
                }?;
                Some((key.clone(), key.clone()))
            }
            Self::Index(_, index) => {
                if crossed(&lower, &upper) {
                    return None;
                }
                let index = index.borrow();
                let mut range = index.entries.as_ref()?.range((lower, upper));
                if reverse {
                    range.next_back()
                } else {
                    range.next()
                }
                .cloned()
            }
        }
    }

    pub(super) fn count(&self, range: &KeyRange) -> usize {
        let (lower, upper) = range.bounds();
        match self {
            Self::Store(store) => {
                let bounds = (lower.map(|pair| pair.0), upper.map(|pair| pair.0));
                if crossed(&bounds.0, &bounds.1) {
                    return 0;
                }
                store.borrow().records.range(bounds).count()
            }
            Self::Index(_, index) => {
                if crossed(&lower, &upper) {
                    return 0;
                }
                index
                    .borrow()
                    .entries
                    .as_ref()
                    .map_or(0, |entries| entries.range((lower, upper)).count())
            }
        }
    }

    // the next record after a position, or from a key and optionally a primary key on
    pub(super) fn seek(
        &self,
        range: &KeyRange,
        direction: Direction,
        position: Option<&Pair>,
        target: Option<(Key, Option<Key>)>,
    ) -> Option<Pair> {
        let (mut lower, mut upper) = range.bounds();
        let edge = if direction.reverse {
            Key::Top
        } else {
            Key::LOWEST
        };
        let start = match (target, position) {
            (Some((key, primary)), _) => Some(Bound::Included((key, primary.unwrap_or(edge)))),
            (None, Some((key, _))) if direction.unique => {
                let past = if direction.reverse {
                    Key::LOWEST
                } else {
                    Key::Top
                };
                Some(Bound::Excluded((key.clone(), past)))
            }
            (None, Some(pair)) => Some(Bound::Excluded(pair.clone())),
            (None, None) => None,
        };
        if let Some(start) = start {
            if direction.reverse {
                upper = start;
            } else {
                lower = start;
            }
        }
        let found = self.first(lower, upper, direction.reverse)?;
        if direction.reverse && direction.unique {
            let only = KeyRange::only(found.0.clone()).bounds();
            return self.first(only.0, only.1, false);
        }
        Some(found)
    }

    pub(super) fn bytes(&self, primary: &Key) -> Option<Rc<[u8]>> {
        self.store().borrow().records.get(primary).cloned()
    }
}

pub(super) struct IndexData {
    pub(super) name: String,
    pub(super) path: KeyPath,
    pub(super) unique: bool,
    pub(super) multi: bool,
    // none until the queued build has run
    pub(super) entries: Option<BTreeSet<Pair>>,
}

impl IndexData {
    fn keys(&self, value: &CloneValue) -> Vec<Key> {
        if self.multi
            && let KeyPath::One(path) = &self.path
        {
            let (root, nodes) = split_graph(value);
            let found = follow(root, nodes, path);
            if let Some(found) = &found
                && let Some(items) = array_items(resolve(found, nodes))
            {
                let mut budget = MAX_CLONE_NODES;
                let keys: BTreeSet<Key> = items
                    .into_iter()
                    .filter_map(|item| Key::read(item, nodes, 0, &mut budget))
                    .collect();
                return keys.into_iter().collect();
            }
        }
        self.path.key(value).ok().flatten().into_iter().collect()
    }

    fn taken_by_other(&self, key: &Key, primary: &Key) -> bool {
        let (lower, upper) = KeyRange::only(key.clone()).bounds();
        self.unique
            && self.entries.as_ref().is_some_and(|entries| {
                entries
                    .range((lower, upper))
                    .any(|(_, owner)| owner != primary)
            })
    }
}

pub(super) struct StoreData {
    pub(super) name: String,
    pub(super) path: Option<KeyPath>,
    pub(super) auto: bool,
    pub(super) next: u64,
    pub(super) records: BTreeMap<Key, Rc<[u8]>>,
    pub(super) bytes: usize,
    pub(super) indexes: Vec<IndexRef>,
}

impl StoreData {
    fn set(&mut self, key: Key, value: Option<Rc<[u8]>>) -> Option<Rc<[u8]>> {
        let key_size = key.size();
        let size = value.as_ref().map_or(0, |value| value.len() + key_size);
        let old = match value {
            Some(value) => self.records.insert(key, value),
            None => self.records.remove(&key),
        };
        let freed = old.as_ref().map_or(0, |value| value.len() + key_size);
        self.bytes = self.bytes + size - freed;
        old
    }

    // moves the index entries of a record from what it was to what it is
    fn index(&self, key: &Key, was: Option<&[u8]>, now: Option<&[u8]>) -> io::Result<()> {
        let was = was.map(decode).transpose()?;
        let now = now.map(decode).transpose()?;
        for index in &self.indexes {
            let keys = |value: &Option<CloneValue>| {
                value
                    .as_ref()
                    .map(|value| index.borrow().keys(value))
                    .unwrap_or_default()
            };
            let (old, new) = (keys(&was), keys(&now));
            if let Some(entries) = &mut index.borrow_mut().entries {
                for found in old {
                    entries.remove(&(found, key.clone()));
                }
                entries.extend(new.into_iter().map(|found| (found, key.clone())));
            }
        }
        Ok(())
    }

    fn is_like(&self, other: &Self) -> bool {
        self.name == other.name
            && self.path == other.path
            && self.auto == other.auto
            && self.indexes.len() == other.indexes.len()
            && self.indexes.iter().zip(&other.indexes).all(|(a, b)| {
                let (a, b) = (a.borrow(), b.borrow());
                a.name == b.name && a.path == b.path && a.unique == b.unique && a.multi == b.multi
            })
    }

    pub(super) fn new(name: String, path: Option<KeyPath>, auto: bool) -> StoreRef {
        Rc::new(RefCell::new(Self {
            name,
            path,
            auto,
            next: 1,
            records: BTreeMap::new(),
            bytes: 0,
            indexes: Vec::new(),
        }))
    }
}

pub(crate) struct DatabaseData {
    pub(super) name: String,
    pub(super) version: u64,
    pub(super) dirty: bool,
    saved: Option<Saved>,
    // which writing of the file this is when others use it too, and whether it was written anew
    // since they last could look
    writing: Option<u64>,
    rewritten: bool,
    pub(super) stores: Vec<StoreRef>,
    pub(super) connections: Vec<Weak<super::ConnectionState>>,
    transactions: Vec<Weak<Core>>,
}

impl DatabaseData {
    pub(super) fn new(name: String) -> DatabaseRef {
        Rc::new(RefCell::new(Self {
            name,
            version: 0,
            dirty: false,
            saved: None,
            writing: None,
            rewritten: false,
            stores: Vec::new(),
            connections: Vec::new(),
            transactions: Vec::new(),
        }))
    }

    pub(super) fn store(&self, name: &str) -> Option<StoreRef> {
        self.stores
            .iter()
            .find(|store| store.borrow().name == name)
            .cloned()
    }

    pub(super) fn bytes(&self) -> usize {
        self.stores.iter().map(|store| store.borrow().bytes).sum()
    }

    fn is_connected(database: &DatabaseRef) -> bool {
        (database.borrow().connections.iter())
            .filter_map(Weak::upgrade)
            .any(|connection| connection.is_open())
    }
}

// the file that holds a database, and the commits it does not have yet
struct Saved {
    size: usize,
    commits: Vec<u8>,
}

impl Saved {
    // gives the commits back where there is no file for them
    fn append(&mut self, path: Option<&Path>) -> io::Result<Vec<u8>> {
        if let Some(path) = path {
            let mut file = disk::open(
                path,
                disk::FileOpening {
                    append: true,
                    ..Default::default()
                },
            )?;
            if file.metadata()?.len() != self.size as u64 {
                return Err(storage_invalid("the database file changed"));
            }
            file.write_all(&self.commits)?;
        }
        self.size += self.commits.len();
        let added = std::mem::take(&mut self.commits);
        Ok(if path.is_some() { Vec::new() } else { added })
    }
}

fn read_after(path: &Path, from: usize) -> io::Result<Vec<u8>> {
    let mut file = disk::open(
        path,
        disk::FileOpening {
            read: true,
            ..Default::default()
        },
    )?;
    file.seek(io::SeekFrom::Start(from as u64))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

// the name and version a file begins with
fn read_head(path: &Path) -> io::Result<(String, u64)> {
    let file = disk::open(
        path,
        disk::FileOpening {
            read: true,
            ..Default::default()
        },
    )?;
    let mut bytes = Vec::new();
    file.take(HEAD_BYTES).read_to_end(&mut bytes)?;
    let mut reader = StorageReader::new(&bytes);
    if reader.take(FILE_MAGIC.len())? != FILE_MAGIC || reader.read_u32()? != FILE_VERSION {
        return Err(storage_invalid("not a database file of this version"));
    }
    let name = reader.read_string(MAX_FILE_TEXT_BYTES, "database name")?;
    Ok((name, reader.read_u64()?))
}

// one step of a transaction; applying it gives the step that takes it back
pub(super) enum Change {
    Version(u64),
    Stores(Vec<StoreRef>),
    StoreName(StoreRef, String),
    Next(StoreRef, u64),
    Record(StoreRef, Key, Option<Rc<[u8]>>),
    Records(StoreRef, BTreeMap<Key, Rc<[u8]>>),
    Indexes(StoreRef, Vec<IndexRef>),
    IndexName(IndexRef, String),
    Entries(IndexRef, Option<BTreeSet<Pair>>),
    Entry(IndexRef, Pair, bool),
}

impl Change {
    fn apply(self, database: &DatabaseRef) -> Self {
        use std::mem::replace;
        match self {
            Self::Version(version) => {
                Self::Version(replace(&mut database.borrow_mut().version, version))
            }
            Self::Stores(stores) => {
                Self::Stores(replace(&mut database.borrow_mut().stores, stores))
            }
            Self::StoreName(store, name) => {
                let old = replace(&mut store.borrow_mut().name, name);
                Self::StoreName(store, old)
            }
            Self::Next(store, next) => {
                let old = replace(&mut store.borrow_mut().next, next);
                Self::Next(store, old)
            }
            Self::Record(store, key, value) => {
                let old = store.borrow_mut().set(key.clone(), value);
                Self::Record(store, key, old)
            }
            Self::Records(store, records) => {
                let old = {
                    let mut data = store.borrow_mut();
                    data.bytes = records
                        .iter()
                        .map(|(key, value)| key.size() + value.len())
                        .sum();
                    replace(&mut data.records, records)
                };
                Self::Records(store, old)
            }
            Self::Indexes(store, indexes) => {
                let old = replace(&mut store.borrow_mut().indexes, indexes);
                Self::Indexes(store, old)
            }
            Self::IndexName(index, name) => {
                let old = replace(&mut index.borrow_mut().name, name);
                Self::IndexName(index, old)
            }
            Self::Entries(index, entries) => {
                let old = replace(&mut index.borrow_mut().entries, entries);
                Self::Entries(index, old)
            }
            Self::Entry(index, pair, present) => {
                let was = match &mut index.borrow_mut().entries {
                    Some(entries) if present => !entries.insert(pair.clone()),
                    Some(entries) => entries.remove(&pair),
                    None => false,
                };
                Self::Entry(index, pair, was)
            }
        }
    }
}

fn revert(log: Vec<Change>, database: &DatabaseRef) -> Vec<Change> {
    log.into_iter()
        .rev()
        .map(|change| change.apply(database))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    ReadOnly,
    ReadWrite,
    Upgrade,
}

// what a transaction locks and what it changed; dropped unfinished, it takes the changes back
pub(super) struct Core {
    pub(super) database: DatabaseRef,
    pub(super) mode: Mode,
    pub(super) scope: Vec<StoreRef>,
    log: RefCell<Vec<Change>>,
    finished: Cell<bool>,
}

pub(super) type Failure = (&'static str, &'static str);

impl Core {
    pub(super) fn new(database: DatabaseRef, mode: Mode, scope: Vec<StoreRef>) -> Rc<Self> {
        let core = Rc::new(Self {
            database: database.clone(),
            mode,
            scope,
            log: RefCell::default(),
            finished: Cell::new(false),
        });
        let mut data = database.borrow_mut();
        data.transactions.retain(|other| other.strong_count() > 0);
        data.transactions.push(Rc::downgrade(&core));
        core
    }

    // transactions that share a store run in the order they were made unless all only read
    pub(super) fn can_run(&self) -> bool {
        for other in &self.database.borrow().transactions {
            let Some(other) = other.upgrade() else {
                continue;
            };
            if std::ptr::eq(&*other, self) {
                return true;
            }
            let overlaps = self.mode == Mode::Upgrade
                || other.mode == Mode::Upgrade
                || self
                    .scope
                    .iter()
                    .any(|store| other.scope.iter().any(|theirs| Rc::ptr_eq(store, theirs)));
            let reading = self.mode == Mode::ReadOnly && other.mode == Mode::ReadOnly;
            if !other.finished.get() && overlaps && !reading {
                return false;
            }
        }
        true
    }

    pub(super) fn change(&self, change: Change) {
        let undo = change.apply(&self.database);
        self.log.borrow_mut().push(undo);
    }

    pub(super) fn changed(&self) -> bool {
        !self.log.borrow().is_empty()
    }

    pub(super) fn commit(&self, local: bool) {
        if self.finished.replace(true) {
            return;
        }
        let log = self.log.take();
        if !local || log.is_empty() {
            return;
        }
        let mut database = self.database.borrow_mut();
        database.dirty = true;
        let limit = database.bytes() * 2 + FILE_SLACK_BYTES;
        database.saved = database.saved.take().and_then(|mut saved| {
            saved.commits.extend(encode_commit(&log).ok()??);
            (saved.size + saved.commits.len() <= limit).then_some(saved)
        });
    }

    pub(super) fn roll_back(&self) {
        if !self.finished.replace(true) {
            revert(self.log.take(), &self.database);
        }
    }

    pub(super) fn put(
        &self,
        store: &StoreRef,
        key: Option<Key>,
        value: &mut CloneValue,
        mut bytes: Rc<[u8]>,
        overwrite: bool,
    ) -> Result<Key, Failure> {
        let (auto, next, path) = {
            let data = store.borrow();
            (data.auto, data.next, data.path.clone())
        };
        let key = match key {
            Some(key) => {
                if auto
                    && let Some(after) = key.after()
                    && after > next
                {
                    self.change(Change::Next(store.clone(), after));
                }
                key
            }
            None => {
                if next > MAX_GENERATED_KEY {
                    return Err((
                        "ConstraintError",
                        "The key generator has reached its highest number",
                    ));
                }
                self.change(Change::Next(store.clone(), next + 1));
                let key = Key::generated(next);
                if let Some(path) = &path {
                    path.inject(value, &key);
                    bytes = encode(value)
                        .map_err(|_| ("DataError", "The value could not be stored"))?;
                }
                key
            }
        };
        if !overwrite && store.borrow().records.contains_key(&key) {
            return Err((
                "ConstraintError",
                "A record with this key already exists in the object store",
            ));
        }
        let indexes = store.borrow().indexes.clone();
        let mut entries = Vec::new();
        for index in &indexes {
            let data = index.borrow();
            if data.entries.is_none() {
                continue;
            }
            for found in data.keys(value) {
                if data.taken_by_other(&found, &key) {
                    return Err((
                        "ConstraintError",
                        "A record in the index already has this key",
                    ));
                }
                entries.push((index.clone(), (found, key.clone())));
            }
        }
        let used = self.database.borrow().bytes();
        if used + bytes.len() + key.size() > MAX_DATABASE_BYTES {
            return Err(("QuotaExceededError", "The database is full"));
        }
        self.remove(store, &key);
        self.change(Change::Record(store.clone(), key.clone(), Some(bytes)));
        for (index, pair) in entries {
            self.change(Change::Entry(index, pair, true));
        }
        Ok(key)
    }

    pub(super) fn remove(&self, store: &StoreRef, key: &Key) {
        let (old, indexes) = {
            let data = store.borrow();
            let Some(old) = data.records.get(key) else {
                return;
            };
            (old.clone(), data.indexes.clone())
        };
        if !indexes.is_empty()
            && let Ok(value) = decode(&old)
        {
            for index in indexes {
                let keys = index.borrow().keys(&value);
                for found in keys {
                    self.change(Change::Entry(index.clone(), (found, key.clone()), false));
                }
            }
        }
        self.change(Change::Record(store.clone(), key.clone(), None));
    }

    pub(super) fn remove_range(&self, store: &StoreRef, range: &KeyRange) {
        let source = Source::Store(store.clone());
        let next = Direction {
            reverse: false,
            unique: false,
        };
        while let Some((key, _)) = source.seek(range, next, None, None) {
            self.remove(store, &key);
        }
    }

    pub(super) fn clear(&self, store: &StoreRef) {
        let indexes = store.borrow().indexes.clone();
        for index in indexes {
            if index.borrow().entries.is_some() {
                self.change(Change::Entries(index, Some(BTreeSet::new())));
            }
        }
        self.change(Change::Records(store.clone(), BTreeMap::new()));
    }

    pub(super) fn build(&self, store: &StoreRef, index: &IndexRef) -> Result<(), Failure> {
        let entries = build_entries(store, index)
            .map_err(|_| ("DataError", "A stored value could not be read"))?;
        let data = index.borrow();
        let repeated = entries
            .iter()
            .zip(entries.iter().skip(1))
            .any(|(one, other)| one.0 == other.0);
        if data.unique && repeated {
            return Err((
                "ConstraintError",
                "Two records have the same key in a unique index",
            ));
        }
        drop(data);
        self.change(Change::Entries(index.clone(), Some(entries)));
        Ok(())
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.roll_back();
    }
}

fn build_entries(store: &StoreRef, index: &IndexRef) -> io::Result<BTreeSet<Pair>> {
    let index = index.borrow();
    let mut entries = BTreeSet::new();
    for (primary, bytes) in &store.borrow().records {
        let value = decode(bytes)?;
        entries.extend(
            index
                .keys(&value)
                .into_iter()
                .map(|key| (key, primary.clone())),
        );
    }
    Ok(entries)
}

#[derive(Default)]
pub(crate) struct Databases {
    directory: Option<PathBuf>,
    pub(super) open: BTreeMap<String, DatabaseRef>,
    // opens and deletes of one name run in turn; a dead entry is a request that went away
    pub(super) queue: Vec<(String, Weak<()>)>,
    pub(super) deleted: RefCell<Vec<String>>,
}

impl Databases {
    pub(in crate::script) fn byte_size(&self) -> usize {
        let open: usize = self.open.values().map(|it| it.borrow().bytes()).sum();
        let names: BTreeSet<String> = self.open.keys().map(|name| file_name(name)).collect();
        let kept: u64 = (self.files())
            .filter(|entry| !entry.name.as_ref().is_some_and(|name| names.contains(name)))
            .map(|entry| entry.metadata.len())
            .sum();
        open + kept as usize
    }

    pub(super) fn is_turn(&mut self, name: &str, ticket: &Rc<()>) -> bool {
        self.queue.retain(|(_, waiting)| waiting.strong_count() > 0);
        self.queue
            .iter()
            .find(|(waiting, _)| waiting == name)
            .is_none_or(|(_, first)| std::ptr::eq(first.as_ptr(), Rc::as_ptr(ticket)))
    }

    // those a directory holds are read once they are asked for
    pub(in crate::script) fn keep_in(&mut self, directory: &Path) {
        self.directory = Some(directory.to_path_buf());
    }

    pub(in crate::script) fn directory(&self) -> Option<&Path> {
        self.directory.as_deref()
    }

    pub(in crate::script) fn persist(&self) -> io::Result<()> {
        if self.directory.is_none() {
            return Ok(());
        }
        self.remove_deleted()?;
        for name in self.open.keys() {
            self.save(name)?;
        }
        Ok(())
    }

    pub(super) fn remove_deleted(&self) -> io::Result<()> {
        let Some(directory) = &self.directory else {
            return Ok(());
        };
        let mut deleted = self.deleted.borrow_mut();
        while let Some(name) = deleted.last() {
            match disk::remove(&directory.join(file_name(name)), Removal::File) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
            deleted.pop();
        }
        Ok(())
    }

    // has the file hold all that was committed to a database. without one it gives what whoever
    // keeps the database in its place has to add, or to have instead
    pub(super) fn save(&self, name: &str) -> io::Result<Vec<u8>> {
        let Some(database) = (self.open.get(name)).filter(|database| database.borrow().dirty)
        else {
            return Ok(Vec::new());
        };
        let path = (self.directory.as_ref()).map(|directory| directory.join(file_name(name)));
        let appended = match &mut database.borrow_mut().saved {
            Some(saved) => saved.append(path.as_deref()).ok(),
            None => None,
        };
        if let Some(added) = appended {
            database.borrow_mut().dirty = false;
            return Ok(added);
        }
        let live: Vec<Rc<Core>> = database
            .borrow()
            .transactions
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|core| !core.finished.get())
            .collect();
        // what running transactions did so far is not on disk until they commit
        for core in live.iter().rev() {
            let log = core.log.take();
            *core.log.borrow_mut() = revert(log, database);
        }
        let bytes = encode_database(&database.borrow());
        for core in &live {
            let log = core.log.take();
            *core.log.borrow_mut() = revert(log, database);
        }
        let bytes = bytes?;
        let size = bytes.as_ref().map(Vec::len);
        let left = match (bytes, path) {
            (Some(bytes), Some(path)) => {
                atomic_write(&path, &bytes)?;
                Vec::new()
            }
            (bytes, _) => bytes.unwrap_or_default(),
        };
        let mut data = database.borrow_mut();
        if let Some(size) = size {
            data.saved = Some(Saved {
                size,
                commits: Vec::new(),
            });
            data.rewritten = true;
        }
        data.dirty = false;
        Ok(left)
    }

    // the same once others may go on with the database, which takes them to what is new in it:
    // whether it was written anew since they last could, and what is to be kept of it elsewhere
    pub(super) fn hand_over(&self, name: &str) -> io::Result<(bool, Vec<u8>)> {
        let left = self.save(name)?;
        let Some(database) = self.open.get(name) else {
            return Ok((false, left));
        };
        let mut data = database.borrow_mut();
        let anew = std::mem::take(&mut data.rewritten);
        if anew {
            data.writing = data.writing.map(|writing| writing + 1);
        }
        Ok((anew, left))
    }

    // which writing of a database this copy is of, and how much of it
    pub(super) fn known(&self, name: &str) -> Option<(u64, usize)> {
        let database = self.open.get(name)?.borrow();
        Some((database.writing?, database.saved.as_ref()?.size))
    }

    // takes in what others made of a database since. without a file what is new comes along, and
    // whether that is all of it
    pub(super) fn catch_up(
        &mut self,
        name: &str,
        writing: u64,
        sent: Option<(bool, Vec<u8>)>,
    ) -> io::Result<()> {
        let known = self.open.get(name).cloned();
        let path = (self.directory.as_ref()).map(|directory| directory.join(file_name(name)));
        let from = (self.known(name))
            .filter(|(known, _)| *known == writing && !matches!(sent, Some((true, _))));
        if let (Some(database), Some((_, from))) = (&known, from) {
            let more = match (sent, path) {
                (Some((_, bytes)), _) => bytes,
                (None, Some(path)) => read_after(&path, from)?,
                (None, None) => Vec::new(),
            };
            return take_commits(database, &more);
        }
        let bytes = match (sent, path) {
            (Some((_, bytes)), _) => bytes,
            (None, Some(path)) => match disk::read(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
                read => read?,
            },
            (None, None) => Vec::new(),
        };
        if bytes.is_empty() {
            self.open.remove(name);
            return Ok(());
        }
        let fresh = decode_database(&bytes)?;
        fresh.borrow_mut().writing = Some(writing);
        // what has it open goes on with the stores it knows
        match known.filter(DatabaseData::is_connected) {
            Some(known) => replace(&known, &fresh)?,
            None => {
                self.open.insert(name.to_string(), fresh);
            }
        }
        Ok(())
    }

    pub(super) fn version(&self, name: &str) -> u64 {
        self.open
            .get(name)
            .map_or(0, |database| database.borrow().version)
    }

    // a database that is open, or one that its file holds
    pub(super) fn find(&mut self, name: &str) -> io::Result<Option<DatabaseRef>> {
        if !self.open.contains_key(name)
            && let Some(directory) = &self.directory
            && !self.deleted.borrow().iter().any(|deleted| deleted == name)
        {
            match disk::read(&directory.join(file_name(name))) {
                // one damaged beyond reading is as good as gone
                Ok(bytes) => {
                    if let Ok(database) = decode_database(&bytes) {
                        self.open.insert(name.to_string(), database);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(self.open.get(name).cloned())
    }

    fn files(&self) -> impl Iterator<Item = disk::DirEntry> {
        let found = self.directory.as_ref().map(|it| disk::read_dir(it));
        found.into_iter().flatten().flatten().filter(|entry| {
            (entry.name.as_deref())
                .is_some_and(|name| name.starts_with("idb-") && name.ends_with(".bin"))
        })
    }

    // the names and versions of all there are. others may have changed what a copy here is of, but
    // for one that its file does not have yet
    pub(super) fn listed(&self) -> Vec<(String, u64)> {
        let deleted = self.deleted.borrow();
        let own = |database: &DatabaseRef| self.directory.is_none() || database.borrow().dirty;
        let mut all: BTreeMap<String, u64> = (self.files())
            .filter_map(|entry| read_head(&entry.path).ok())
            .filter(|(name, _)| !deleted.contains(name))
            .collect();
        for (name, database) in self.open.iter().filter(|(_, database)| own(database)) {
            all.insert(name.clone(), database.borrow().version);
        }
        all.into_iter()
            .filter(|(_, version)| *version > 0)
            .collect()
    }

    // databases that earlier versions kept inside the storage file
    pub(in crate::script) fn read_old(
        &mut self,
        reader: &mut StorageReader<'_>,
        json: bool,
    ) -> io::Result<()> {
        for _ in 0..reader.read_count(MAX_FILE_ITEMS, "database names")? {
            reader.read_string(MAX_FILE_TEXT_BYTES, "database name")?;
        }
        let mut parser = json.then(storage_json_runtime).transpose()?;
        for _ in 0..reader.read_count(MAX_FILE_ITEMS, "databases")? {
            let name = reader.read_string(MAX_FILE_TEXT_BYTES, "database name")?;
            let database = DatabaseData::new(name.clone());
            {
                let mut data = database.borrow_mut();
                data.dirty = true;
                data.version = reader.read_u64()?;
                for _ in 0..reader.read_count(MAX_FILE_ITEMS, "object store order")? {
                    reader.read_string(MAX_FILE_TEXT_BYTES, "object store name")?;
                }
                for _ in 0..reader.read_count(MAX_FILE_ITEMS, "object stores")? {
                    data.stores.push(read_old_store(reader, &mut parser)?);
                }
            }
            self.open.insert(name, database);
        }
        Ok(())
    }
}

fn read_old_store(
    reader: &mut StorageReader<'_>,
    parser: &mut Option<Box<ScriptRuntime>>,
) -> io::Result<StoreRef> {
    let name = reader.read_string(MAX_FILE_TEXT_BYTES, "object store name")?;
    let path = reader.read_optional_string(MAX_FILE_TEXT_BYTES, "object store key path")?;
    let auto = reader.read_bool()?;
    let store = StoreData::new(name, path.map(KeyPath::One), auto);
    {
        let mut data = store.borrow_mut();
        data.next = reader.read_u64()?.max(1);
        for _ in 0..reader.read_count(MAX_FILE_ITEMS, "record order")? {
            reader.read_string(MAX_FILE_TEXT_BYTES, "record key token")?;
        }
        for _ in 0..reader.read_count(MAX_FILE_ITEMS, "records")? {
            reader.read_string(MAX_FILE_TEXT_BYTES, "record key token")?;
            let mut read = || match parser.as_mut() {
                Some(parser) => {
                    let source = reader.read_string(MAX_FILE_TEXT_BYTES, "IndexedDB value")?;
                    let parsed = parser.parse_json(&source);
                    parsed
                        .and_then(|value| parser.clone_for_storage(&value))
                        .map_err(|error| storage_invalid(format!("invalid value: {error}")))
                }
                None => {
                    read_clone_value(reader, &mut CloneReadContext::new(MAX_IDB_VALUE_BYTES), 0)
                }
            };
            let key = Key::from_clone(&read()?).ok_or_else(|| storage_invalid("invalid key"))?;
            let value = encode(&read()?)?;
            data.bytes += key.size() + value.len();
            data.records.insert(key, value);
        }
    }
    Ok(store)
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

// the file holds the name itself
fn file_name(database: &str) -> String {
    format!("idb-{:016x}.bin", fnv1a(database.as_bytes()))
}

// what the records a commit touched are now; none if it changed more than records
fn encode_commit(log: &[Change]) -> io::Result<Option<Vec<u8>>> {
    let mut stores: BTreeMap<String, (StoreRef, bool, BTreeSet<&Key>)> = BTreeMap::new();
    for change in log {
        let store = match change {
            Change::Record(store, ..) | Change::Records(store, _) | Change::Next(store, _) => store,
            Change::Entry(..) | Change::Entries(..) => continue,
            _ => return Ok(None),
        };
        let (_, cleared, keys) = stores
            .entry(store.borrow().name.clone())
            .or_insert_with(|| (store.clone(), false, BTreeSet::new()));
        *cleared |= matches!(change, Change::Records(..));
        if let Change::Record(_, key, _) = change {
            keys.insert(key);
        }
    }
    let mut writer = StorageWriter::new();
    writer.write_count(stores.len(), MAX_FILE_ITEMS, "object stores")?;
    for (name, (store, cleared, keys)) in stores {
        let store = store.borrow();
        writer.write_string(&name, MAX_FILE_TEXT_BYTES, "object store name")?;
        writer.write_bool(cleared);
        writer.write_u64(store.next);
        writer.write_count(keys.len(), MAX_FILE_ITEMS, "records")?;
        for key in keys {
            write_key(&mut writer, key)?;
            let value = store.records.get(key);
            writer.write_bool(value.is_some());
            if let Some(value) = value {
                writer.write_bytes(value, MAX_FILE_BYTES, "record")?;
            }
        }
    }
    let commit = writer.bytes;
    let mut writer = StorageWriter::new();
    writer.write_u64(fnv1a(&commit));
    writer.write_bytes(&commit, MAX_FILE_BYTES, "commit")?;
    Ok(Some(writer.bytes))
}

// with its indexes, unless they are to be built once all is read
fn read_commit(
    reader: &mut StorageReader<'_>,
    stores: &[StoreRef],
    indexed: bool,
) -> io::Result<()> {
    let hash = reader.read_u64()?;
    let commit = reader.read_bytes(MAX_FILE_BYTES, "commit")?;
    if fnv1a(&commit) != hash {
        return Err(storage_invalid("a commit is damaged"));
    }
    let mut reader = StorageReader::new(&commit);
    for _ in 0..reader.read_count(MAX_FILE_ITEMS, "object stores")? {
        let name = reader.read_string(MAX_FILE_TEXT_BYTES, "object store name")?;
        let mut store = stores
            .iter()
            .find(|store| store.borrow().name == name)
            .ok_or_else(|| storage_invalid("a commit names an unknown object store"))?
            .borrow_mut();
        if reader.read_bool()? {
            store.records.clear();
            store.bytes = 0;
            for index in store.indexes.iter().filter(|_| indexed) {
                index.borrow_mut().entries = Some(BTreeSet::new());
            }
        }
        store.next = reader.read_u64()?.max(1);
        for _ in 0..reader.read_count(MAX_FILE_ITEMS, "records")? {
            let key = read_key(&mut reader, 0)?;
            let value = if reader.read_bool()? {
                Some(reader.read_bytes(MAX_FILE_BYTES, "record")?.into())
            } else {
                None
            };
            let now = value.clone();
            let was = store.set(key.clone(), value);
            if indexed && !store.indexes.is_empty() {
                store.index(&key, was.as_deref(), now.as_deref())?;
            }
        }
    }
    Ok(())
}

// what others committed to a file, for the copy of it that is open here
fn take_commits(database: &DatabaseRef, bytes: &[u8]) -> io::Result<()> {
    let mut reader = StorageReader::new(bytes);
    let stores = database.borrow().stores.clone();
    while !reader.is_exhausted() {
        if read_commit(&mut reader, &stores, true).is_err() {
            // one that was cut short ends the file, which whoever writes next replaces
            database.borrow_mut().saved = None;
            return Ok(());
        }
    }
    if let Some(saved) = &mut database.borrow_mut().saved {
        saved.size += bytes.len();
    }
    Ok(())
}

// another writing of a database in the place of the one that is open, whose object stores and
// indexes stay the ones that script holds
pub(super) fn replace(current: &DatabaseRef, updated: &DatabaseRef) -> io::Result<()> {
    let mut old = current.borrow_mut();
    let mut next = updated.borrow_mut();
    let same = old.version == next.version
        && old.stores.len() == next.stores.len()
        && (old.stores.iter().zip(&next.stores)).all(|(a, b)| a.borrow().is_like(&b.borrow()));
    if !same {
        return Err(storage_invalid(
            "the database changed its stores while it was open",
        ));
    }
    for (store, fresh) in old.stores.iter().zip(next.stores.drain(..)) {
        let mut a = store.borrow_mut();
        let mut b = fresh.borrow_mut();
        a.records = std::mem::take(&mut b.records);
        a.next = b.next;
        a.bytes = b.bytes;
        for (one, two) in a.indexes.iter().zip(&b.indexes) {
            one.borrow_mut().entries = two.borrow_mut().entries.take();
        }
    }
    old.saved = next.saved.take();
    old.writing = next.writing;
    old.dirty = false;
    Ok(())
}

fn write_key(writer: &mut StorageWriter, key: &Key) -> io::Result<()> {
    match key {
        Key::Number(number) => {
            writer.write_u8(0);
            writer.write_u64(number.0.to_bits());
        }
        Key::Date(time) => {
            writer.write_u8(1);
            writer.write_u64(time.0.to_bits());
        }
        Key::Text(text) => {
            writer.write_u8(2);
            writer.write_string(&text.0, MAX_FILE_TEXT_BYTES, "key")?;
        }
        Key::Binary(bytes) => {
            writer.write_u8(3);
            writer.write_bytes(bytes, MAX_FILE_TEXT_BYTES, "key")?;
        }
        Key::Array(items) => {
            writer.write_u8(4);
            writer.write_count(items.len(), MAX_CLONE_NODES, "key items")?;
            for item in items {
                write_key(writer, item)?;
            }
        }
        Key::Top => return Err(storage_invalid("a range bound is not a stored key")),
    }
    Ok(())
}

fn read_key(reader: &mut StorageReader<'_>, depth: usize) -> io::Result<Key> {
    let number = |reader: &mut StorageReader<'_>| -> io::Result<Number> {
        Number::new(f64::from_bits(reader.read_u64()?))
            .ok_or_else(|| storage_invalid("a stored key is not a number"))
    };
    Ok(match reader.read_u8()? {
        0 => Key::Number(number(reader)?),
        1 => Key::Date(number(reader)?),
        2 => Key::Text(Text(reader.read_string(MAX_FILE_TEXT_BYTES, "key")?)),
        3 => Key::Binary(reader.read_bytes(MAX_FILE_TEXT_BYTES, "key")?),
        4 if depth <= MAX_CLONE_DEPTH => {
            let count = reader.read_count(MAX_CLONE_NODES, "key items")?;
            Key::Array(
                (0..count)
                    .map(|_| read_key(reader, depth + 1))
                    .collect::<io::Result<_>>()?,
            )
        }
        _ => return Err(storage_invalid("a stored key has an unknown type")),
    })
}

fn write_path(writer: &mut StorageWriter, path: Option<&KeyPath>) -> io::Result<()> {
    let paths = match path {
        None => {
            writer.write_u8(0);
            return Ok(());
        }
        Some(KeyPath::One(path)) => {
            writer.write_u8(1);
            std::slice::from_ref(path)
        }
        Some(KeyPath::Many(paths)) => {
            writer.write_u8(2);
            paths
        }
    };
    writer.write_count(paths.len(), MAX_FILE_ITEMS, "key paths")?;
    for path in paths {
        writer.write_string(path, MAX_FILE_TEXT_BYTES, "key path")?;
    }
    Ok(())
}

fn read_path(reader: &mut StorageReader<'_>) -> io::Result<Option<KeyPath>> {
    let kind = reader.read_u8()?;
    if kind == 0 {
        return Ok(None);
    }
    let count = reader.read_count(MAX_FILE_ITEMS, "key paths")?;
    let mut paths = (0..count)
        .map(|_| reader.read_string(MAX_FILE_TEXT_BYTES, "key path"))
        .collect::<io::Result<Vec<_>>>()?;
    match (kind, paths.len()) {
        (1, 1) => Ok(paths.pop().map(KeyPath::One)),
        (2, _) => Ok(Some(KeyPath::Many(paths))),
        _ => Err(storage_invalid("a stored key path is damaged")),
    }
}

// none for a database whose first upgrade has not committed
pub(super) fn encode_database(database: &DatabaseData) -> io::Result<Option<Vec<u8>>> {
    if database.version == 0 {
        return Ok(None);
    }
    let mut writer = StorageWriter::new();
    writer.bytes.extend_from_slice(FILE_MAGIC);
    writer.write_u32(FILE_VERSION);
    writer.write_string(&database.name, MAX_FILE_TEXT_BYTES, "database name")?;
    writer.write_u64(database.version);
    writer.write_count(database.stores.len(), MAX_FILE_ITEMS, "object stores")?;
    for store in &database.stores {
        let store = store.borrow();
        writer.write_string(&store.name, MAX_FILE_TEXT_BYTES, "object store name")?;
        write_path(&mut writer, store.path.as_ref())?;
        writer.write_bool(store.auto);
        writer.write_u64(store.next);
        writer.write_count(store.indexes.len(), MAX_FILE_ITEMS, "indexes")?;
        for index in &store.indexes {
            let index = index.borrow();
            writer.write_string(&index.name, MAX_FILE_TEXT_BYTES, "index name")?;
            write_path(&mut writer, Some(&index.path))?;
            writer.write_bool(index.unique);
            writer.write_bool(index.multi);
        }
        writer.write_count(store.records.len(), MAX_FILE_ITEMS, "records")?;
        for (key, value) in &store.records {
            write_key(&mut writer, key)?;
            writer.write_bytes(value, MAX_FILE_BYTES, "record")?;
        }
    }
    Ok(Some(writer.bytes))
}

pub(super) fn decode_database(bytes: &[u8]) -> io::Result<DatabaseRef> {
    let mut reader = StorageReader::new(bytes);
    if reader.take(FILE_MAGIC.len())? != FILE_MAGIC || reader.read_u32()? != FILE_VERSION {
        return Err(storage_invalid("not a database file of this version"));
    }
    let name = reader.read_string(MAX_FILE_TEXT_BYTES, "database name")?;
    let database = DatabaseData::new(name);
    let version = reader.read_u64()?;
    let mut stores = Vec::new();
    for _ in 0..reader.read_count(MAX_FILE_ITEMS, "object stores")? {
        let name = reader.read_string(MAX_FILE_TEXT_BYTES, "object store name")?;
        let path = read_path(&mut reader)?;
        let store = StoreData::new(name, path, reader.read_bool()?);
        {
            let mut data = store.borrow_mut();
            data.next = reader.read_u64()?.max(1);
            for _ in 0..reader.read_count(MAX_FILE_ITEMS, "indexes")? {
                let name = reader.read_string(MAX_FILE_TEXT_BYTES, "index name")?;
                let path = read_path(&mut reader)?
                    .ok_or_else(|| storage_invalid("an index has no key path"))?;
                data.indexes.push(Rc::new(RefCell::new(IndexData {
                    name,
                    path,
                    unique: reader.read_bool()?,
                    multi: reader.read_bool()?,
                    entries: None,
                })));
            }
            for _ in 0..reader.read_count(MAX_FILE_ITEMS, "records")? {
                let key = read_key(&mut reader, 0)?;
                let value = reader.read_bytes(MAX_FILE_BYTES, "record")?;
                data.set(key, Some(value.into()));
            }
        }
        stores.push(store);
    }
    // a commit cut short by a crash is the last one, and the next write replaces the file
    let mut whole = true;
    while whole && !reader.is_exhausted() {
        whole = read_commit(&mut reader, &stores, false).is_ok();
    }
    for store in &stores {
        for index in &store.borrow().indexes {
            let entries = build_entries(store, index)?;
            index.borrow_mut().entries = Some(entries);
        }
    }
    {
        let mut data = database.borrow_mut();
        data.version = version;
        data.stores = stores;
        data.saved = whole.then(|| Saved {
            size: bytes.len(),
            commits: Vec::new(),
        });
    }
    Ok(database)
}
