// ordinary objects: insertion-ordered properties with attributes and accessors, a prototype
// link and an internal class slot for functions, boxed primitives and other exotic kinds

use super::Value;
pub(super) use super::heap::{ObjectHandle, ObjectWeak};
use super::lookups::Found;
use std::cell::{RefCell, UnsafeCell};
use std::rc::{Rc, Weak};

pub(super) const ATTR_ENUMERABLE: u8 = 1;
pub(super) const ATTR_WRITABLE: u8 = 2;
pub(super) const ATTR_CONFIGURABLE: u8 = 4;
pub(super) const ATTR_ACCESSOR: u8 = 8;
pub(super) const ATTR_DATA: u8 = ATTR_ENUMERABLE | ATTR_WRITABLE | ATTR_CONFIGURABLE;

// a property key hash a word at a time, far quicker than the standard one on the short keys
// scripts use, and seeded once per process so a page cannot line its keys up on purpose
#[derive(Clone, Copy)]
pub(super) struct KeyHasher(u64);

static KEY_SEED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cold]
#[inline(never)]
fn init_key_seed() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::Ordering;
    let fresh = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
        | 1;
    match KEY_SEED.compare_exchange(0, fresh, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => fresh,
        Err(existing) => existing,
    }
}

#[inline(always)]
fn key_seed() -> u64 {
    let s = KEY_SEED.load(std::sync::atomic::Ordering::Relaxed);
    if s != 0 { s } else { init_key_seed() }
}

impl Default for KeyHasher {
    #[inline(always)]
    fn default() -> Self {
        Self(key_seed())
    }
}

#[inline(always)]
fn key_hash_u64(key: &str) -> u64 {
    use std::hash::Hasher;
    let mut h = KeyHasher(key_seed());
    h.write(key.as_bytes());
    h.0
}

#[inline(always)]
fn key_hash32(key: &str) -> u32 {
    let h = key_hash_u64(key);
    ((h >> 32) ^ h) as u32
}

impl std::hash::Hasher for KeyHasher {
    #[inline(always)]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline(always)]
    fn write_u8(&mut self, byte: u8) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(byte)).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const MUL: u64 = 0x51_7c_c1_b7_27_22_0a_95;
        let mut h = self.0;
        let mut ptr = bytes.as_ptr();
        let mut len = bytes.len();
        unsafe {
            if len <= 8 {
                let tail = if len >= 4 {
                    u64::from(std::ptr::read_unaligned(ptr as *const u32))
                        | (u64::from(std::ptr::read_unaligned(ptr.add(len - 4) as *const u32))
                            << 32)
                } else if len >= 2 {
                    u64::from(std::ptr::read_unaligned(ptr as *const u16))
                        | (u64::from(*ptr.add(len - 1)) << 16)
                } else if len == 1 {
                    u64::from(*ptr)
                } else {
                    0
                };
                self.0 = (h.rotate_left(5) ^ tail ^ (len as u64)).wrapping_mul(MUL);
                return;
            }
            while len >= 8 {
                let word = std::ptr::read_unaligned(ptr as *const u64);
                h = (h.rotate_left(5) ^ word).wrapping_mul(MUL);
                ptr = ptr.add(8);
                len -= 8;
            }
            if len > 0 {
                let tail = std::ptr::read_unaligned(ptr.sub(8 - len) as *const u64);
                h = (h.rotate_left(5) ^ tail ^ (len as u64)).wrapping_mul(MUL);
            }
        }
        self.0 = h;
    }
}

#[inline(always)]
unsafe fn bytes_eq_same_len(a: *const u8, b: *const u8, len: usize) -> bool {
    unsafe {
        if a == b || len == 0 {
            return true;
        }
        if len <= 8 {
            if len >= 4 {
                return std::ptr::read_unaligned(a as *const u32)
                    == std::ptr::read_unaligned(b as *const u32)
                    && std::ptr::read_unaligned(a.add(len - 4) as *const u32)
                        == std::ptr::read_unaligned(b.add(len - 4) as *const u32);
            }
            if len >= 2 {
                return std::ptr::read_unaligned(a as *const u16)
                    == std::ptr::read_unaligned(b as *const u16)
                    && *a.add(len - 1) == *b.add(len - 1);
            }
            return *a == *b;
        }
        if len <= 16 {
            return std::ptr::read_unaligned(a as *const u64)
                == std::ptr::read_unaligned(b as *const u64)
                && std::ptr::read_unaligned(a.add(len - 8) as *const u64)
                    == std::ptr::read_unaligned(b.add(len - 8) as *const u64);
        }
        if std::ptr::read_unaligned(a as *const u64) != std::ptr::read_unaligned(b as *const u64) {
            return false;
        }
        std::slice::from_raw_parts(a.add(8), len - 8)
            == std::slice::from_raw_parts(b.add(8), len - 8)
    }
}

#[inline(always)]
pub(super) fn key_bloom_mask(key: &str) -> u64 {
    let bytes = key.as_bytes();
    let len = bytes.len();
    let mut h = len as u64;
    if len > 0 {
        let ptr = bytes.as_ptr();
        // safety: len > 0 guarantees indices 0, len - 1, and len >> 1 are in bounds
        unsafe {
            h ^= u64::from(*ptr) << 8;
            h ^= u64::from(*ptr.add(len - 1)) << 16;
            h ^= u64::from(*ptr.add(len >> 1)) << 24;
        }
    }
    let mixed = h.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (1u64 << (mixed >> 58)) | (1u64 << ((mixed >> 52) & 63))
}

pub(super) type KeyMap<V> =
    std::collections::HashMap<Rc<str>, V, std::hash::BuildHasherDefault<KeyHasher>>;

#[derive(Clone)]
pub(super) enum Slot {
    Data(Value),
    // boxed, as accessors are rare and a data slot then takes no more room than its value
    Accessor(Box<Accessors>),
}

#[derive(Clone)]
pub(super) struct Accessors {
    pub(super) get: Option<Value>,
    pub(super) set: Option<Value>,
}

impl Slot {
    pub(super) fn accessor(get: Option<Value>, set: Option<Value>) -> Self {
        Self::Accessor(Box::new(Accessors { get, set }))
    }

    #[inline]
    pub(super) fn value(&self) -> Option<&Value> {
        match self {
            Self::Data(value) => Some(value),
            Self::Accessor(_) => None,
        }
    }
}

#[derive(Clone)]
pub(super) struct Property {
    pub(super) slot: Slot,
    pub(super) enumerable: bool,
    pub(super) writable: bool,
    pub(super) configurable: bool,
}

impl Property {
    pub(super) fn data(value: Value) -> Self {
        Self {
            slot: Slot::Data(value),
            enumerable: true,
            writable: true,
            configurable: true,
        }
    }

    // builtin methods and class members are writable and configurable but not enumerable
    pub(super) fn hidden(value: Value) -> Self {
        Self {
            enumerable: false,
            ..Self::data(value)
        }
    }

    pub(super) fn attrs(&self) -> u8 {
        let mut bits = 0u8;
        if self.enumerable {
            bits |= ATTR_ENUMERABLE;
        }
        if self.writable {
            bits |= ATTR_WRITABLE;
        }
        if self.configurable {
            bits |= ATTR_CONFIGURABLE;
        }
        if matches!(self.slot, Slot::Accessor(_)) {
            bits |= ATTR_ACCESSOR;
        }
        bits
    }
}

#[derive(Clone, Copy)]
pub(super) struct PropertyRef<'a> {
    pub(super) slot: &'a Slot,
    pub(super) enumerable: bool,
    pub(super) writable: bool,
    pub(super) configurable: bool,
}

impl<'a> PropertyRef<'a> {
    #[inline]
    pub(super) fn value(&self) -> Option<&'a Value> {
        self.slot.value()
    }

    pub(super) fn to_property(self) -> Property {
        Property {
            slot: self.slot.clone(),
            enumerable: self.enumerable,
            writable: self.writable,
            configurable: self.configurable,
        }
    }
}

pub(super) struct ArrayIteration {
    pub(super) target: Value,
    pub(super) index: usize,
    pub(super) kind: ArrayIterationKind,
    pub(super) done: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ArrayIterationKind {
    Values,
    Keys,
    Entries,
}

// a DataView's buffer and the bytes it covers, boxed as a rare class kept narrow
#[derive(Clone)]
pub(super) struct DataViewRange {
    pub(super) buffer: super::BytesHandle,
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) tracking: bool,
}

#[derive(Clone)]
pub(super) struct MappedArguments {
    pub(super) scope: super::vm::ScopeRef,
    pub(super) slots: Vec<Option<u16>>,
}

impl MappedArguments {
    pub(super) fn slot_for(&self, key: &str) -> Option<(usize, u16)> {
        let index = array_index(key)? as usize;
        self.slots
            .get(index)
            .and_then(|slot| *slot)
            .map(|slot| (index, slot))
    }
}

// the internal kind of an object, which decides how it is called, printed and compared
#[derive(Clone, Default)]
pub(super) enum ObjectClass {
    #[default]
    Ordinary,
    Function(Rc<super::vm::Closure>),
    // boxed with the rest of the rare kinds kept small, as every object carries its class
    Bound(Box<BoundFunction>),
    Arguments(Option<Box<MappedArguments>>),
    // what JSON.rawJSON makes, which JSON.stringify writes out as its text
    RawJson,
    ModuleNamespace,
    DeferredModuleNamespace(Rc<String>),
    Locale(Rc<super::locale::LocaleTag>),
    DisplayNames(Rc<super::displaynames::DisplayOptions>),
    DurationFormat(Rc<super::durationformat::DurationOptions>),
    // an OffscreenCanvas and the canvas element it keeps alive
    Offscreen(Rc<super::offscreen::Offscreen>),
    Canvas2d(Rc<super::canvas::Context2d>),
    // an ElementInternals or CustomStateSet and the custom element it belongs to, held weakly
    // as the element usually keeps its internals in a property of its own
    Internals(std::rc::Weak<super::NodeHandle>),
    CustomStates(std::rc::Weak<super::NodeHandle>),
    UrlPattern(Rc<super::urlpattern::UrlPattern>),
    // an XPathResult, XPathExpression or XPathEvaluator
    XPath(Rc<super::xpath::XPathObject>),
    // a Typed OM value, variable reference, numeric array or style property map
    StyleOm(Rc<super::typed_om::StyleOm>),
    Gamepad(Rc<super::gamepad::GamepadObject>),
    CryptoKey(Rc<super::crypto_keys::CryptoKey>),
    MediaMetadata(Rc<super::media_session::Metadata>),
    // a NavigationDestination, NavigationTransition or NavigationActivation and its fields
    Navigation(Rc<(super::navigation_api::NavigationShape, ObjectHandle)>),
    // an object that is only its attributes: its interface, and what they read
    Record(Rc<super::records::Record>),
    // a WebGL context, one of its objects, or an extension, active info or precision format
    WebGl(Rc<super::webgl::GlObject>),
    // a value of one of the Temporal types
    Temporal(Rc<super::temporal::Temporal>),
    PerfObserver(Rc<super::perf_observers::PerfObserver>),
    // the entries a PerformanceObserver callback is handed
    PerfEntries(Rc<Vec<super::perf_entries::PerformanceEntry>>),
    PerfEntry(Rc<super::perf_entries::EntryData>),
    Boolean(bool),
    Number(f64),
    String(super::JsStr),
    Symbol(super::JsStr),
    BigInt(Rc<super::bigint::BigInt>),
    Error,
    Generator(Rc<RefCell<super::vm::GeneratorState>>),
    AsyncGenerator(Rc<RefCell<super::vm::AsyncGeneratorData>>),
    // a function implemented by the engine, such as Object.keys
    // behind a pointer, as the widest natives would otherwise widen every object
    Native(Rc<super::realm::Native>),
    RegExp(Rc<super::pattern::RegExpData>),
    Proxy(Rc<super::reflect::ProxyData>),
    Date(f64),
    Map(Rc<RefCell<super::collections::Collection>>),
    Set(Rc<RefCell<super::collections::Collection>>),
    Highlight(Rc<super::highlights::HighlightRecord>),
    FileSystem(Rc<super::filesystem::FileSystemObject>),
    Transfer(Rc<super::transfer::TransferObject>),
    HighlightRegistry(Rc<RefCell<super::collections::Collection>>),
    StaticRange(Rc<super::ranges::StaticRange>),
    WeakMap(Rc<RefCell<super::collections::Collection>>),
    WeakSet(Rc<RefCell<super::collections::Collection>>),
    WeakRef(Rc<super::collections::WeakTarget>),
    // an Array Iterator, which reads its target live on every step
    ArrayIterator(Rc<RefCell<ArrayIteration>>),
    // a regexp string iterator from matchall
    RegExpIterator(Rc<RefCell<super::regexp::RegExpIteratorState>>),
    // an object that holds event listeners, keyed by this id in the runtime's registry
    EventTarget(u32),
    SyncReader,
    // a Mutation, Resize or IntersectionObserver, keyed in the runtime's registry
    Observer(u32),
    // a live Map or Set iterator
    Cursor(Rc<RefCell<super::collections::Cursor>>),
    DataView(Box<DataViewRange>),
    TextDecoder(Rc<RefCell<super::encoding::DecoderState>>),
    Intl(Rc<super::intl::IntlState>),
    Url(Rc<RefCell<super::urls::UrlState>>),
    UrlSearchParams(Rc<RefCell<super::urls::ParamsState>>),
    // a TreeWalker or NodeIterator
    Walk(Rc<RefCell<super::traversal::WalkState>>),
    // the object of a promise value, which keeps its expandos and its prototype
    Promise,
    // an ImageData, whose width, height and pixels are its own properties
    ImageData,
    Registry(Rc<RefCell<super::collections::Registry>>),
    // a Path2D and the calls that made it
    Path(super::path2d::PathHandle),
    Matrix(Rc<RefCell<super::matrices::MatrixState>>),
    // a value an svg element's attribute is read and written through
    Svg(Rc<super::svg_dom::SvgValue>),
    FontFace(Rc<super::fontfaces::FaceState>),
    // a CSSStyleSheet, and a rule it lists
    Sheet(Rc<super::cssom::SheetState>),
    CssRule(Rc<super::cssom::RuleState>),
    // a CSSRuleList or StyleSheetList over its array, and the MediaList of a rule or sheet
    RuleList(super::ArrayHandle),
    MediaList(ObjectHandle),
    Attr(Rc<super::attributes::AttrRecord>),
    NamedNodeMap(super::ElementHandle),
    // an Intl.Segmenter, the segments of a string, or an iterator over them
    Segmenter(Rc<super::segmenter::SegmenterState>),
    DisposableStack(Rc<super::disposables::DisposableStack>),
    // a stream, its controller, a reader or an iterator over one
    Stream(super::streams::StreamHandle),
    // the object of a typed array of this kind, for its named properties and prototype
    TypedArray(super::typed::ElementKind),
    // wrapper allowing an array value to act as an ordinary object prototype
    ArrayProto(super::ArrayHandle),
    // wrapper allowing a typed array value to act as an ordinary object prototype
    TypedArrayProto(super::TypedArrayHandle),
    // what an iterator helper such as map or take hands back
    IteratorHelper(Rc<RefCell<super::iterator_helpers::HelperState>>),
    Wasm(Rc<super::wasm_api::WasmObject>),
    WebGpu(Rc<super::webgpu::WebGpuObject>),
    WebCodecs(Rc<super::webcodecs::WebCodecsObject>),
    IndexedDb(Box<super::indexeddb::Item>),
    Caches(Box<super::caches::Item>),
    ImageBitmap(super::canvas::ImageBitmapHandle),
}

#[derive(Clone)]
struct ShapeIndex {
    // open-addressed (hash32, key_slot) table; u32::MAX marks an empty bucket
    entries: Vec<(u32, u32)>,
    count: usize,
}

impl ShapeIndex {
    fn from_keys(keys: &[Rc<str>]) -> Self {
        let cap = (keys.len() * 2).next_power_of_two().max(16);
        let mut idx = Self {
            entries: vec![(0, u32::MAX); cap],
            count: 0,
        };
        for (pos, key) in keys.iter().enumerate() {
            idx.insert_hash(key_hash32(key), pos as u32);
        }
        idx
    }

    #[inline]
    fn insert(&mut self, key: &str, pos: usize) {
        if (self.count + 1) * 4 >= self.entries.len() * 3 {
            self.grow();
        }
        self.insert_hash(key_hash32(key), pos as u32);
    }

    #[inline(always)]
    fn insert_hash(&mut self, hash32: u32, pos: u32) {
        let mask = self.entries.len() - 1;
        let mut slot = (hash32 as usize) & mask;
        loop {
            let entry = unsafe { self.entries.get_unchecked_mut(slot) };
            if entry.1 == u32::MAX {
                *entry = (hash32, pos);
                self.count += 1;
                return;
            }
            slot = (slot + 1) & mask;
        }
    }

    // forgets the key at a place, which every key after it moves down by one to fill
    fn remove(&mut self, key: &str, pos: usize) {
        let mask = self.entries.len() - 1;
        let pos = pos as u32;
        let mut hole = (key_hash32(key) as usize) & mask;
        while self.entries[hole].1 != pos {
            hole = (hole + 1) & mask;
        }
        let mut next = hole;
        loop {
            next = (next + 1) & mask;
            let (hash32, at) = self.entries[next];
            if at == u32::MAX {
                break;
            }
            // an entry may stand in the hole unless its search begins after it
            let home = (hash32 as usize) & mask;
            if next.wrapping_sub(home) & mask >= next.wrapping_sub(hole) & mask {
                self.entries[hole] = (hash32, at);
                hole = next;
            }
        }
        self.entries[hole] = (0, u32::MAX);
        self.count -= 1;
        for (_, at) in &mut self.entries {
            if *at > pos && *at != u32::MAX {
                *at -= 1;
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        let new_cap = (self.entries.len() * 2).max(16);
        let mask = new_cap - 1;
        let mut next = vec![(0, u32::MAX); new_cap];
        for &(hash32, pos) in &self.entries {
            if pos == u32::MAX {
                continue;
            }
            let mut slot = (hash32 as usize) & mask;
            while unsafe { next.get_unchecked(slot).1 } != u32::MAX {
                slot = (slot + 1) & mask;
            }
            unsafe {
                *next.get_unchecked_mut(slot) = (hash32, pos);
            }
        }
        self.entries = next;
    }

    #[inline(always)]
    fn lookup(&self, keys: &[Rc<str>], key: &str, hash32: u32) -> Option<usize> {
        let mask = self.entries.len() - 1;
        let mut slot = (hash32 as usize) & mask;
        let key_bytes = key.as_bytes();
        let key_len = key_bytes.len();
        let key_ptr = key_bytes.as_ptr();
        loop {
            let (entry_hash, pos) = unsafe { *self.entries.get_unchecked(slot) };
            if pos == u32::MAX {
                return None;
            }
            if entry_hash == hash32 {
                let candidate = unsafe { keys.get_unchecked(pos as usize) };
                let cb = candidate.as_bytes();
                if cb.len() == key_len
                    && unsafe { bytes_eq_same_len(cb.as_ptr(), key_ptr, key_len) }
                {
                    return Some(pos as usize);
                }
            }
            slot = (slot + 1) & mask;
        }
    }
}

type AttrTransitions = Vec<(Rc<str>, u8, Weak<Shape>)>;

#[derive(Default)]
enum DataTransitions {
    #[default]
    Empty,
    One(Rc<str>, Weak<Shape>),
    Small(Vec<(Rc<str>, Weak<Shape>)>),
    Map(KeyMap<Weak<Shape>>),
}

impl DataTransitions {
    fn prune_dead(&mut self) {
        match self {
            Self::Empty => {}
            Self::One(_, weak) => {
                if weak.strong_count() == 0 {
                    *self = Self::Empty;
                }
            }
            Self::Small(entries) => {
                entries.retain(|(_, weak)| weak.strong_count() > 0);
                if entries.is_empty() {
                    *self = Self::Empty;
                }
            }
            Self::Map(map) => {
                map.retain(|_, weak| weak.strong_count() > 0);
                if map.is_empty() {
                    *self = Self::Empty;
                }
            }
        }
    }

    #[inline]
    fn get(&self, key: &str) -> Option<&Weak<Shape>> {
        let key_bytes = key.as_bytes();
        let key_len = key_bytes.len();
        let key_ptr = key_bytes.as_ptr();
        match self {
            Self::Empty => None,
            Self::One(existing, weak) => {
                let eb = existing.as_bytes();
                (eb.len() == key_len && unsafe { bytes_eq_same_len(eb.as_ptr(), key_ptr, key_len) })
                    .then_some(weak)
            }
            Self::Small(entries) => entries.iter().find_map(|(existing, weak)| {
                let eb = existing.as_bytes();
                (eb.len() == key_len && unsafe { bytes_eq_same_len(eb.as_ptr(), key_ptr, key_len) })
                    .then_some(weak)
            }),
            Self::Map(map) => map.get(key),
        }
    }
}

// the keys and attributes of an object in insertion order. objects that gained the same keys
// with the same attributes in the same order share one, so each keeps only compact 16-byte slots
pub(super) struct Shape {
    pub(super) id: u32,
    // 2-bit bloom filter over shape keys to reject property misses without probing keys or index
    key_bloom: u64,
    pub(super) keys: Vec<Rc<str>>,
    attrs: Vec<u8>,
    // built once a shape grows past a handful of keys
    index: Option<ShapeIndex>,
    // the shapes one key longer with default data attributes, while some object still has them
    transitions: RefCell<DataTransitions>,
    // shapes one key longer with non-default attributes (hidden, accessor, read-only)
    attr_transitions: RefCell<AttrTransitions>,
    // the shape one key shorter, kept alive so the next object to take the same keys finds
    // the same path
    _parent: Option<Rc<Shape>>,
    // the most keys any shape grown from this one has, so an object that must grow its
    // properties can make room for as many as objects made like it ended up with
    longest: std::cell::Cell<usize>,
    // a shape of one object's own, changed in place
    own: bool,
    // true if any non-symbol non-private key on this shape is enumerable
    has_enumerable: bool,
    // true if any key on this shape is an array index
    has_integer_key: bool,
    // lazily cached spec-ordered own string keys for immutable shared shapes
    string_keys_cache: std::cell::OnceCell<Box<[super::jsstr::JsStr]>>,
    enum_keys_cache: std::cell::OnceCell<Rc<[super::jsstr::JsStr]>>,
}

thread_local! {
    static NEXT_ID: std::cell::Cell<u32> = const { std::cell::Cell::new(1) };
    // moves on when an object that remembered lookups went through changes
    static CHAIN_EPOCH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

pub(super) fn chain_epoch() -> u32 {
    CHAIN_EPOCH.get()
}

// an id for a shape only one object has, which can take one after every change and so must
// leave half of them to shared shapes
fn spare_shape_id() -> Option<u32> {
    (NEXT_ID.get() < 1 << 31)
        .then(next_shape_id)
        .filter(|id| *id != 0)
}

fn next_shape_id() -> u32 {
    NEXT_ID.with(|cell| {
        let id = cell.get();
        if id == 0 {
            return 0;
        }
        cell.set(id.wrapping_add(1));
        id
    })
}

impl std::fmt::Debug for Shape {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Shape")
    }
}

// keys past which an object stops sharing its shape, so one used as a map makes no chain of
// shapes as long as itself
pub(super) const SHARED_KEYS: usize = 64;

impl Shape {
    pub(super) fn root() -> Rc<Self> {
        thread_local! {
            static ROOT: Rc<Shape> = Rc::new(Shape {
                id: next_shape_id(),
                key_bloom: 0,
                keys: Vec::new(),
                attrs: Vec::new(),
                index: None,
                transitions: RefCell::default(),
                attr_transitions: RefCell::default(),
                _parent: None,
                longest: std::cell::Cell::new(0),
                own: false,
                has_enumerable: false,
                has_integer_key: false,
                string_keys_cache: std::cell::OnceCell::new(),
                enum_keys_cache: std::cell::OnceCell::new(),
            });
        }
        ROOT.with(Rc::clone)
    }

    pub(super) fn from_keys(keys: &[&str]) -> Rc<Self> {
        let mut shape = Self::root();
        for key in keys {
            shape = shape.with_key_attrs(key, ATTR_DATA);
        }
        shape
    }

    pub(super) fn len(&self) -> usize {
        self.keys.len()
    }

    pub(super) fn prune_transitions(&self) {
        if let Ok(mut transitions) = self.transitions.try_borrow_mut() {
            transitions.prune_dead();
        }
        if let Ok(mut list) = self.attr_transitions.try_borrow_mut()
            && !list.is_empty()
        {
            list.retain(|(_, _, weak)| weak.strong_count() > 0);
            if list.is_empty() {
                list.shrink_to_fit();
            }
        }
    }

    #[inline]
    pub(super) fn longest(&self) -> usize {
        self.longest.get()
    }

    #[inline]
    pub(super) fn key_position(&self, key: &str) -> Option<usize> {
        self.position(key)
    }

    // advances to an existing shared data-property child shape without allocating a key
    #[inline]
    pub(super) fn transition_data_existing(&self, key: &str) -> Option<Rc<Self>> {
        self.transitions.borrow().get(key).and_then(Weak::upgrade)
    }

    #[inline]
    pub(super) fn transition_data(self: &Rc<Self>, key: &str) -> Rc<Self> {
        self.with_key_attrs(key, ATTR_DATA)
    }

    fn own_copy(&self) -> Self {
        Self {
            id: 0,
            key_bloom: self.key_bloom,
            keys: self.keys.clone(),
            attrs: self.attrs.clone(),
            index: self.index.clone(),
            transitions: RefCell::default(),
            attr_transitions: RefCell::default(),
            _parent: None,
            longest: std::cell::Cell::new(self.keys.len()),
            own: true,
            has_enumerable: self.has_enumerable,
            has_integer_key: self.has_integer_key,
            string_keys_cache: std::cell::OnceCell::new(),
            enum_keys_cache: std::cell::OnceCell::new(),
        }
    }

    #[inline(always)]
    fn position(&self, key: &str) -> Option<usize> {
        if self.key_bloom == 0 {
            return None;
        }
        self.position_with_mask(key, key_bloom_mask(key))
    }

    #[inline(always)]
    fn position_with_mask(&self, key: &str, mask: u64) -> Option<usize> {
        if (self.key_bloom & mask) != mask {
            return None;
        }
        self.position_matched(key, 0)
    }

    #[inline(always)]
    fn position_with_mask_hash(&self, key: &str, mask: u64, hash32: &mut u32) -> Option<usize> {
        if (self.key_bloom & mask) != mask {
            return None;
        }
        if self.index.is_some() && *hash32 == 0 {
            *hash32 = key_hash32(key);
        }
        self.position_matched(key, *hash32)
    }

    #[inline]
    fn position_matched(&self, key: &str, hash32: u32) -> Option<usize> {
        match &self.index {
            Some(index) => {
                let h = if hash32 != 0 { hash32 } else { key_hash32(key) };
                index.lookup(&self.keys, key, h)
            }
            None => {
                let key_bytes = key.as_bytes();
                let key_len = key_bytes.len();
                let key_ptr = key_bytes.as_ptr();
                for (i, name) in self.keys.iter().enumerate() {
                    let nb = name.as_bytes();
                    if nb.len() == key_len
                        && unsafe { bytes_eq_same_len(nb.as_ptr(), key_ptr, key_len) }
                    {
                        return Some(i);
                    }
                }
                None
            }
        }
    }

    fn reindex(&mut self) {
        self.index = (self.keys.len() > INDEX_THRESHOLD).then(|| ShapeIndex::from_keys(&self.keys));
    }

    fn recompute_flags(&mut self) {
        self.has_enumerable = self.keys.iter().zip(&self.attrs).any(|(key, &attr)| {
            (attr & ATTR_ENUMERABLE) != 0 && !is_symbol_key(key) && !is_private_key(key)
        });
        self.has_integer_key = self.keys.iter().any(|key| array_index(key).is_some());
        self.key_bloom = self
            .keys
            .iter()
            .fold(0u64, |bloom, key| bloom | key_bloom_mask(key));
    }

    // the filter over the keys may keep the bits of one that is gone, as it only ever rules out
    fn remove_own(&mut self, position: usize) {
        let key = self.keys.remove(position);
        self.attrs.remove(position);
        if self.keys.len() <= INDEX_THRESHOLD {
            self.index = None;
        } else if let Some(index) = &mut self.index {
            index.remove(&key, position);
        }
        self.has_enumerable = self.has_enumerable
            && self.keys.iter().zip(&self.attrs).any(|(key, &attrs)| {
                (attrs & ATTR_ENUMERABLE) != 0 && !is_symbol_key(key) && !is_private_key(key)
            });
        self.has_integer_key =
            self.has_integer_key && self.keys.iter().any(|key| array_index(key).is_some());
    }

    fn push_own(&mut self, key: Rc<str>, attrs: u8) {
        self.key_bloom |= key_bloom_mask(&key);
        if (attrs & ATTR_ENUMERABLE) != 0 && !is_symbol_key(&key) && !is_private_key(&key) {
            self.has_enumerable = true;
        }
        if !self.has_integer_key && array_index(&key).is_some() {
            self.has_integer_key = true;
        }
        if let Some(index) = &mut self.index {
            index.insert(&key, self.keys.len());
        }
        self.keys.push(key);
        self.attrs.push(attrs);
        if self.index.is_none() && self.keys.len() > INDEX_THRESHOLD {
            self.reindex();
        }
    }

    // the shared shape with one key more, made once and found again by every object after
    pub(super) fn with_key_attrs(self: &Rc<Self>, key: &str, attrs: u8) -> Rc<Self> {
        let key_bytes = key.as_bytes();
        let key_len = key_bytes.len();
        let key_ptr = key_bytes.as_ptr();
        if attrs == ATTR_DATA {
            let mut transitions = self.transitions.borrow_mut();
            match &mut *transitions {
                DataTransitions::Empty => {}
                DataTransitions::One(existing, weak) => {
                    let eb = existing.as_bytes();
                    if eb.len() == key_len
                        && unsafe { bytes_eq_same_len(eb.as_ptr(), key_ptr, key_len) }
                        && let Some(next) = weak.upgrade()
                    {
                        return next;
                    }
                }
                DataTransitions::Small(entries) => {
                    for (existing, weak) in entries.iter() {
                        let eb = existing.as_bytes();
                        if eb.len() == key_len
                            && unsafe { bytes_eq_same_len(eb.as_ptr(), key_ptr, key_len) }
                            && let Some(next) = weak.upgrade()
                        {
                            return next;
                        }
                    }
                }
                DataTransitions::Map(map) => {
                    if let Some(next) = map.get(key).and_then(Weak::upgrade) {
                        return next;
                    }
                    if map.len() >= 16 {
                        map.retain(|_, next| next.strong_count() > 0);
                    }
                }
            }
            let key: Rc<str> = Rc::from(key);
            let mut next = Shape {
                id: next_shape_id(),
                key_bloom: self.key_bloom,
                keys: self.keys.clone(),
                attrs: self.attrs.clone(),
                index: self.index.clone(),
                transitions: RefCell::default(),
                attr_transitions: RefCell::default(),
                _parent: Some(self.clone()),
                longest: std::cell::Cell::new(self.keys.len() + 1),
                own: false,
                has_enumerable: self.has_enumerable,
                has_integer_key: self.has_integer_key,
                string_keys_cache: std::cell::OnceCell::new(),
                enum_keys_cache: std::cell::OnceCell::new(),
            };
            next.push_own(key.clone(), attrs);
            let next = Rc::new(next);
            let weak_next = Rc::downgrade(&next);
            match &mut *transitions {
                DataTransitions::Empty => {
                    *transitions = DataTransitions::One(key, weak_next);
                }
                DataTransitions::One(existing, existing_weak) => {
                    if existing_weak.strong_count() == 0 || *existing == key {
                        *existing = key;
                        *existing_weak = weak_next;
                    } else {
                        let prev = std::mem::take(&mut *transitions);
                        if let DataTransitions::One(prev_key, prev_weak) = prev {
                            *transitions = DataTransitions::Small(vec![
                                (prev_key, prev_weak),
                                (key, weak_next),
                            ]);
                        }
                    }
                }
                DataTransitions::Small(entries) => {
                    entries.retain(|(k, w)| w.strong_count() > 0 && *k != key);
                    if entries.len() < 6 {
                        entries.push((key, weak_next));
                    } else {
                        let mut map =
                            KeyMap::with_capacity_and_hasher(entries.len() + 2, Default::default());
                        for (k, w) in entries.drain(..) {
                            map.insert(k, w);
                        }
                        map.insert(key, weak_next);
                        *transitions = DataTransitions::Map(map);
                    }
                }
                DataTransitions::Map(map) => {
                    map.insert(key, weak_next);
                }
            }
            let length = next.keys.len();
            let mut shape = Some(self);
            while let Some(ancestor) = shape {
                ancestor.longest.set(ancestor.longest.get().max(length));
                shape = ancestor._parent.as_ref();
            }
            return next;
        }
        let mut transitions = self.attr_transitions.borrow_mut();
        for (existing_key, existing_attrs, weak) in transitions.iter() {
            let eb = existing_key.as_bytes();
            if *existing_attrs == attrs
                && eb.len() == key_len
                && unsafe { bytes_eq_same_len(eb.as_ptr(), key_ptr, key_len) }
                && let Some(next) = weak.upgrade()
            {
                return next;
            }
        }
        if transitions.len() >= 16 {
            transitions.retain(|(_, _, weak)| weak.strong_count() > 0);
        }
        let key: Rc<str> = Rc::from(key);
        let mut next = Shape {
            id: next_shape_id(),
            key_bloom: self.key_bloom,
            keys: self.keys.clone(),
            attrs: self.attrs.clone(),
            index: self.index.clone(),
            transitions: RefCell::default(),
            attr_transitions: RefCell::default(),
            _parent: Some(self.clone()),
            longest: std::cell::Cell::new(self.keys.len() + 1),
            own: false,
            has_enumerable: self.has_enumerable,
            has_integer_key: self.has_integer_key,
            string_keys_cache: std::cell::OnceCell::new(),
            enum_keys_cache: std::cell::OnceCell::new(),
        };
        next.push_own(key.clone(), attrs);
        let next = Rc::new(next);
        transitions.push((key, attrs, Rc::downgrade(&next)));
        let length = next.keys.len();
        let mut shape = Some(self);
        while let Some(ancestor) = shape {
            ancestor.longest.set(ancestor.longest.get().max(length));
            shape = ancestor._parent.as_ref();
        }
        next
    }
}

// what Function.prototype.bind made
#[derive(Clone)]
pub(super) struct BoundFunction {
    pub(super) target: Value,
    pub(super) this: Value,
    pub(super) arguments: Vec<Value>,
}

const PIC_SIZE: usize = 8;

// the prototypes a cached lookup follows, enough to reach the end from an element
const MOST_PROTOTYPES: usize = 9;

// keeps a shape allocation pinned so its raw address stays unique while enabling single-cmp IC checks
struct ShapePin {
    _weak: Weak<Shape>,
    ptr: *const Shape,
    id: u32,
}

impl ShapePin {
    #[inline(always)]
    fn new(shape: &Rc<Shape>) -> Self {
        Self {
            ptr: Rc::as_ptr(shape),
            _weak: Rc::downgrade(shape),
            id: shape.id,
        }
    }

    #[inline(always)]
    fn matches(&self, shape_ptr: *const Shape) -> bool {
        self.ptr == shape_ptr
    }

    #[inline(always)]
    fn upgrade(&self) -> Option<Rc<Shape>> {
        self._weak.upgrade()
    }
}

pub(super) const MONO_EMPTY: u8 = 0;
pub(super) const MONO_OWN_DATA: u8 = 1;
pub(super) const MONO_PROTO_DATA: u8 = 2;
pub(super) const MONO_MISSING: u8 = 3;
pub(super) const MONO_ARRAY_METHOD: u8 = 4;
pub(super) const MONO_STRING_METHOD: u8 = 5;
pub(super) const MONO_OWN_GETTER: u8 = 6;
pub(super) const MONO_PROTO_GETTER: u8 = 7;
pub(super) const MONO_ARRAY_LENGTH: u8 = 8;
pub(super) const MONO_STRING_LENGTH: u8 = 9;

pub(super) const MONO_COUNT: usize = 4;

// compact inline fast-path entry mirrored from entries[0..MONO_COUNT] for direct JIT checks
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct MonoEntry {
    pub(super) shape_id: u32,
    pub(super) proto_shape_id: u32,
    pub(super) index: u16,
    pub(super) kind: u8,
    pub(super) writable: u8,
    pub(super) _pad: u32,
}

impl MonoEntry {
    const EMPTY: Self = Self {
        shape_id: 0,
        proto_shape_id: 0,
        index: 0,
        kind: MONO_EMPTY,
        writable: 0,
        _pad: 0,
    };

    #[inline]
    fn from_ic_entry(entry: &IcEntry) -> Self {
        match entry {
            IcEntry::OwnData {
                shape,
                index,
                writable,
            } if shape.id != 0 => Self {
                shape_id: shape.id,
                proto_shape_id: 0,
                index: *index,
                kind: MONO_OWN_DATA,
                writable: u8::from(*writable),
                _pad: 0,
            },
            IcEntry::OwnAccessor { shape, index } if shape.id != 0 => Self {
                shape_id: shape.id,
                proto_shape_id: 0,
                index: *index,
                kind: MONO_OWN_GETTER,
                writable: 0,
                _pad: 0,
            },
            IcEntry::ProtoData {
                receiver: Some(recv),
                holder_shape,
                index,
                ..
            } if recv.id != 0 && holder_shape.id != 0 => Self {
                shape_id: recv.id,
                proto_shape_id: holder_shape.id,
                index: *index,
                kind: MONO_PROTO_DATA,
                writable: 0,
                _pad: 0,
            },
            IcEntry::ProtoData {
                receiver: None,
                holder_shape,
                index,
                ..
            } if holder_shape.id != 0 => Self {
                shape_id: 0,
                proto_shape_id: holder_shape.id,
                index: *index,
                kind: MONO_ARRAY_METHOD,
                writable: 0,
                _pad: 0,
            },
            IcEntry::ProtoAccessor {
                receiver,
                holder_shape,
                index,
                ..
            } if receiver.id != 0 && holder_shape.id != 0 => Self {
                shape_id: receiver.id,
                proto_shape_id: holder_shape.id,
                index: *index,
                kind: MONO_PROTO_GETTER,
                writable: 0,
                _pad: 0,
            },
            IcEntry::StringMethod {
                holder_shape,
                index,
                ..
            } if holder_shape.id != 0 => Self {
                shape_id: 0,
                proto_shape_id: holder_shape.id,
                index: *index,
                kind: MONO_STRING_METHOD,
                writable: 0,
                _pad: 0,
            },
            IcEntry::Missing { receiver, proto } if receiver.id != 0 => match proto {
                None => Self {
                    shape_id: receiver.id,
                    proto_shape_id: 0,
                    index: 0,
                    kind: MONO_MISSING,
                    writable: 0,
                    _pad: 0,
                },
                Some(guard) if guard.shape.id != 0 => Self {
                    shape_id: receiver.id,
                    proto_shape_id: guard.shape.id,
                    index: 0,
                    kind: MONO_MISSING,
                    writable: 0,
                    _pad: 0,
                },
                _ => Self::EMPTY,
            },
            IcEntry::ArrayLength => Self {
                shape_id: 0,
                proto_shape_id: 0,
                index: 0,
                kind: MONO_ARRAY_LENGTH,
                writable: 0,
                _pad: 0,
            },
            IcEntry::StringLength => Self {
                shape_id: 0,
                proto_shape_id: 0,
                index: 0,
                kind: MONO_STRING_LENGTH,
                writable: 0,
                _pad: 0,
            },
            _ => Self::EMPTY,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct MonoIc {
    pub(super) entries: [MonoEntry; MONO_COUNT],
}

impl MonoIc {
    const EMPTY: Self = Self {
        entries: [MonoEntry::EMPTY; MONO_COUNT],
    };
}

// per-site 8-entry polymorphic inline cache for GetProp and SetProp; holds shapes weakly so
// their addresses stay unique while referenced
#[repr(transparent)]
pub(super) struct PropIc(UnsafeCell<PropIcInner>);

#[repr(C)]
struct PropIcInner {
    mono: MonoIc,
    entries: Option<Box<[IcEntry; PIC_SIZE]>>,
    // the name read here, once lookups are remembered for it
    key: u32,
    next: u8,
}

impl Default for PropIc {
    fn default() -> Self {
        Self(UnsafeCell::new(PropIcInner {
            mono: MonoIc::EMPTY,
            entries: None,
            key: 0,
            next: 0,
        }))
    }
}

pub(super) enum IcGetHit {
    Value(Value),
    Getter(Value),
    Missing,
}

struct DeepProtoChain {
    skipped: Vec<(ObjectWeak, ShapePin)>,
    holder: ObjectWeak,
    holder_shape: ShapePin,
    index: u16,
    accessor: bool,
}

struct DeepMissingChain {
    // full prototype chain from immediate prototype through the terminal null-proto object
    chain: Vec<(ObjectWeak, ShapePin)>,
}

struct ProtoGuard {
    holder: ObjectWeak,
    shape: ShapePin,
}

enum IcEntry {
    Empty,
    OwnData {
        shape: ShapePin,
        index: u16,
        writable: bool,
    },
    OwnAccessor {
        shape: ShapePin,
        index: u16,
    },
    OwnAdd {
        from: ShapePin,
        to: ShapePin,
        // the whole prototype chain, none of it holding the key
        chain: Box<[(ObjectWeak, ShapePin)]>,
    },
    ProtoData {
        receiver: Option<ShapePin>,
        holder: ObjectWeak,
        holder_shape: ShapePin,
        index: u16,
    },
    ProtoAccessor {
        receiver: ShapePin,
        holder: ObjectWeak,
        holder_shape: ShapePin,
        index: u16,
    },
    DeepProto {
        receiver: ShapePin,
        chain: Box<DeepProtoChain>,
    },
    StringMethod {
        holder: ObjectWeak,
        holder_shape: ShapePin,
        index: u16,
    },
    Missing {
        receiver: ShapePin,
        proto: Option<Box<ProtoGuard>>,
    },
    DeepMissing {
        receiver: ShapePin,
        chain: Box<DeepMissingChain>,
    },
    ArrayLength,
    StringLength,
}

impl PropIc {
    #[inline]
    fn sync_mono(inner: &mut PropIcInner) {
        if let Some(entries) = inner.entries.as_deref() {
            for (mono, entry) in inner.mono.entries.iter_mut().zip(&entries[..MONO_COUNT]) {
                *mono = MonoEntry::from_ic_entry(entry);
            }
        }
    }

    pub(super) fn trim(&self) {
        // safety: only invoked between turns when no VM frame references this cache
        let inner = unsafe { &mut *self.0.get() };
        inner.mono = MonoIc::EMPTY;
        inner.entries = None;
        inner.next = 0;
    }

    #[inline(always)]
    pub(super) fn is_megamorphic(&self) -> bool {
        // safety: single-threaded VM read of eviction counter
        unsafe { (*self.0.get()).next >= 32 }
    }

    #[inline(always)]
    pub(super) fn note_uncacheable(&self) {
        // safety: single-threaded vm update of eviction counter
        unsafe {
            let inner = &mut *self.0.get();
            inner.next = inner.next.saturating_add(1);
        }
    }

    fn replace_or_insert(&self, matches_existing: impl Fn(&IcEntry) -> bool, entry: IcEntry) {
        // safety: single-threaded VM, never re-entered during mutation
        let inner = unsafe { &mut *self.0.get() };
        let entries = inner
            .entries
            .get_or_insert_with(|| Box::new([const { IcEntry::Empty }; PIC_SIZE]));
        for (i, slot) in entries.iter_mut().enumerate() {
            if matches_existing(slot) {
                *slot = entry;
                if i < MONO_COUNT {
                    Self::sync_mono(inner);
                }
                return;
            }
        }
        for (i, slot) in entries.iter_mut().enumerate() {
            if matches!(slot, IcEntry::Empty) {
                *slot = entry;
                if i < MONO_COUNT {
                    Self::sync_mono(inner);
                }
                return;
            }
        }
        if inner.next >= 32 {
            return;
        }
        let slot = inner.next as usize % PIC_SIZE;
        inner.next = inner.next.saturating_add(1);
        entries[slot] = entry;
        if slot < MONO_COUNT {
            Self::sync_mono(inner);
        }
    }

    #[inline]
    pub(super) fn is_array_length(&self) -> bool {
        let inner = unsafe { &*self.0.get() };
        if inner.mono.entries[0].kind == MONO_ARRAY_LENGTH {
            return true;
        }
        inner.entries.as_deref().is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| matches!(entry, IcEntry::ArrayLength))
        })
    }

    #[inline]
    pub(super) fn mono_own_data0(&self) -> Option<(u32, u16)> {
        let entry = unsafe { (*self.0.get()).mono.entries[0] };
        if entry.kind == MONO_OWN_DATA && entry.shape_id != 0 {
            Some((entry.shape_id, entry.index))
        } else {
            None
        }
    }

    #[inline]
    pub(super) fn is_string_length(&self) -> bool {
        let inner = unsafe { &*self.0.get() };
        if inner.mono.entries[0].kind == MONO_STRING_LENGTH {
            return true;
        }
        inner.entries.as_deref().is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| matches!(entry, IcEntry::StringLength))
        })
    }

    pub(super) fn record_array_length(&self) {
        self.replace_or_insert(
            |entry| matches!(entry, IcEntry::ArrayLength),
            IcEntry::ArrayLength,
        );
    }

    pub(super) fn record_string_length(&self) {
        self.replace_or_insert(
            |entry| matches!(entry, IcEntry::StringLength),
            IcEntry::StringLength,
        );
    }
}

impl std::fmt::Debug for PropIc {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PropIc")
    }
}

// sentinel capacities indicating ptr/len came from Rc<[Slot]>::into_raw rather than an owned Vec;
// shared primitive capacity marks all slots as gc-leaf primitives so gc can skip scanning them
pub(super) const SHARED_PRIMITIVE_CAP: u32 = u32::MAX - 1;
pub(super) const SHARED_CAP: u32 = u32::MAX;

#[inline]
fn slot_is_gc_leaf(slot: &Slot) -> bool {
    matches!(
        slot,
        Slot::Data(
            Value::Undefined
                | Value::Uninitialized
                | Value::Null
                | Value::Bool(_)
                | Value::Number(_)
                | Value::String(_)
                | Value::Symbol(_)
        )
    )
}

// compact 16-byte slot storage: either an owned Vec<Slot> buffer or a shared Rc<[Slot]>
// until mutated, keeping JsObject entries compact with branchless reads
#[repr(C)]
pub(super) struct Properties {
    pub(super) ptr: std::ptr::NonNull<Slot>,
    pub(super) len: u32,
    pub(super) cap: u32,
}

impl Default for Properties {
    fn default() -> Self {
        Self {
            ptr: std::ptr::NonNull::dangling(),
            len: 0,
            cap: 0,
        }
    }
}

impl Drop for Properties {
    fn drop(&mut self) {
        if self.cap >= SHARED_PRIMITIVE_CAP {
            let raw =
                std::ptr::slice_from_raw_parts(self.ptr.as_ptr() as *const Slot, self.len as usize);
            // safety: shared cap entries were created from Rc::<[Slot]>::into_raw
            drop(unsafe { Rc::from_raw(raw) });
        } else if self.cap != 0 {
            let ptr = self.ptr.as_ptr();
            let len = self.len as usize;
            let cap = self.cap as usize;
            self.len = 0;
            self.cap = 0;
            // safety: owned entries came from Vec::<Slot>; drop only non-copy slots then free buffer
            unsafe {
                for i in 0..len {
                    let slot = ptr.add(i);
                    let tag = *(slot as *const u8);
                    if tag <= super::VALUE_TAG_ARRAY_ITER {
                        continue;
                    }
                    if tag == super::VALUE_TAG_STRING {
                        if let Slot::Data(Value::String(s)) = std::ptr::read(slot) {
                            drop(s);
                        }
                    } else {
                        std::ptr::drop_in_place(slot);
                    }
                }
                drop(Vec::from_raw_parts(ptr, 0, cap));
            }
        }
    }
}

impl Clone for Properties {
    fn clone(&self) -> Self {
        if self.cap >= SHARED_PRIMITIVE_CAP {
            let raw =
                std::ptr::slice_from_raw_parts(self.ptr.as_ptr() as *const Slot, self.len as usize);
            // safety: self owns one strong count on raw
            unsafe { Rc::increment_strong_count(raw) };
            Self {
                ptr: self.ptr,
                len: self.len,
                cap: self.cap,
            }
        } else {
            Self::from_vec(self.to_vec())
        }
    }
}

impl std::ops::Deref for Properties {
    type Target = [Slot];

    #[inline(always)]
    fn deref(&self) -> &[Slot] {
        // safety: ptr is valid and aligned for len initialized Slot elements (or dangling when len == 0)
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len as usize) }
    }
}

impl Properties {
    #[inline(always)]
    pub(super) fn recycle_into(&mut self, heap: &super::heap::Heap) {
        if self.cap != 4 {
            return;
        }
        let ptr = self.ptr.as_ptr();
        let len = self.len as usize;
        // safety: owned cap-4 buffer; drop non-copy slots before recycling raw storage
        unsafe {
            for i in 0..len {
                let slot = ptr.add(i);
                let tag = *(slot as *const u8);
                if tag <= super::VALUE_TAG_ARRAY_ITER {
                    continue;
                }
                if tag == super::VALUE_TAG_STRING {
                    if let Slot::Data(Value::String(s)) = std::ptr::read(slot) {
                        drop(s);
                    }
                } else {
                    std::ptr::drop_in_place(slot);
                }
            }
        }
        self.len = 0;
        if heap.recycle_prop_slot4(ptr) {
            self.cap = 0;
        }
    }

    #[inline(always)]
    pub(super) unsafe fn fill4(heap: &super::heap::Heap, fill: impl FnOnce(*mut Slot)) -> Self {
        let ptr = heap.pop_prop_slot4();
        fill(ptr.as_ptr());
        Self {
            ptr,
            len: 4,
            cap: 4,
        }
    }

    #[inline(always)]
    unsafe fn from_raw_values_up_to4(
        heap: &super::heap::Heap,
        src: *const Value,
        count: usize,
    ) -> Self {
        debug_assert!(count <= 4);
        if count == 0 {
            return Self::default();
        }
        let ptr = heap.pop_prop_slot4();
        let base = ptr.as_ptr();
        for i in 0..count {
            unsafe {
                base.add(i).write(Slot::Data(std::ptr::read(src.add(i))));
            }
        }
        Self {
            ptr,
            len: count as u32,
            cap: 4,
        }
    }

    fn from_vec(vec: Vec<Slot>) -> Self {
        let len = vec.len();
        let cap = vec.capacity();
        assert!(
            cap < SHARED_PRIMITIVE_CAP as usize,
            "object property count overflow"
        );
        let mut vec = std::mem::ManuallyDrop::new(vec);
        let ptr = std::ptr::NonNull::new(vec.as_mut_ptr()).expect("vec pointer is non-null");
        Self {
            ptr,
            len: len as u32,
            cap: cap as u32,
        }
    }

    fn from_shared(shared: Rc<[Slot]>, all_primitive: bool) -> Self {
        let len = shared.len();
        assert!(
            len < SHARED_PRIMITIVE_CAP as usize,
            "shared property count overflow"
        );
        let raw = Rc::into_raw(shared);
        let ptr = std::ptr::NonNull::new(raw as *mut Slot).expect("rc pointer is non-null");
        Self {
            ptr,
            len: len as u32,
            cap: if all_primitive {
                SHARED_PRIMITIVE_CAP
            } else {
                SHARED_CAP
            },
        }
    }

    fn make_owned(&mut self) {
        if self.cap >= SHARED_PRIMITIVE_CAP {
            let owned = self.to_vec();
            *self = Self::from_vec(owned);
        }
    }

    #[inline]
    pub(super) fn as_mut_slice(&mut self) -> &mut [Slot] {
        self.make_owned();
        // safety: now uniquely owned with len initialized Slot elements
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len as usize) }
    }

    fn with_vec<R>(&mut self, body: impl FnOnce(&mut Vec<Slot>) -> R) -> R {
        self.make_owned();
        let old = std::mem::take(self);
        let vec = if old.cap == 0 {
            Vec::new()
        } else {
            let old = std::mem::ManuallyDrop::new(old);
            // safety: old was an owned buffer taken out of self
            unsafe { Vec::from_raw_parts(old.ptr.as_ptr(), old.len as usize, old.cap as usize) }
        };
        struct WriteBack<'a> {
            target: &'a mut Properties,
            vec: std::mem::ManuallyDrop<Vec<Slot>>,
        }
        impl Drop for WriteBack<'_> {
            fn drop(&mut self) {
                // safety: drop runs once and moves the Vec back into target
                let vec = unsafe { std::mem::ManuallyDrop::take(&mut self.vec) };
                *self.target = Properties::from_vec(vec);
            }
        }
        let mut guard = WriteBack {
            target: self,
            vec: std::mem::ManuallyDrop::new(vec),
        };
        body(&mut guard.vec)
    }

    #[inline(always)]
    fn push(&mut self, slot: Slot) {
        if self.cap < SHARED_PRIMITIVE_CAP && self.len < self.cap {
            // safety: owned buffer with spare capacity at self.len
            unsafe {
                self.ptr.as_ptr().add(self.len as usize).write(slot);
            }
            self.len += 1;
            return;
        }
        self.push_slow(slot);
    }

    #[cold]
    #[inline(never)]
    fn push_slow(&mut self, slot: Slot) {
        self.with_vec(|vec| vec.push(slot));
    }

    fn reserve_exact(&mut self, additional: usize) {
        self.with_vec(|vec| vec.reserve_exact(additional));
    }

    #[inline]
    fn reserve_exact_in(&mut self, heap: &super::heap::Heap, additional: usize) {
        if self.cap == 0 && additional <= 4 {
            if additional > 0 {
                self.ptr = heap.pop_prop_slot4();
                self.cap = 4;
            }
            return;
        }
        self.with_vec(|vec| vec.reserve_exact(additional));
    }

    fn remove(&mut self, index: usize) -> Slot {
        self.with_vec(|vec| vec.remove(index))
    }

    fn share(&mut self) -> (Rc<[Slot]>, bool) {
        if self.cap >= SHARED_PRIMITIVE_CAP {
            let raw =
                std::ptr::slice_from_raw_parts(self.ptr.as_ptr() as *const Slot, self.len as usize);
            let all_primitive = self.cap == SHARED_PRIMITIVE_CAP;
            // safety: self owns one strong count; bump before handing out a clone
            unsafe {
                Rc::increment_strong_count(raw);
                (Rc::from_raw(raw), all_primitive)
            }
        } else {
            let shared: Rc<[Slot]> = Rc::from(&**self);
            let all_primitive = shared.iter().all(slot_is_gc_leaf);
            *self = Self::from_shared(shared.clone(), all_primitive);
            (shared, all_primitive)
        }
    }

    fn capacity(&self) -> usize {
        if self.cap >= SHARED_PRIMITIVE_CAP {
            self.len as usize
        } else {
            self.cap as usize
        }
    }
}

// the keys and values objects made alike start with, which each takes without copying
pub(super) struct ObjectTemplate {
    shape: Rc<Shape>,
    properties: Rc<[Slot]>,
    all_primitive: bool,
}

impl ObjectTemplate {
    pub(super) fn slots(&self) -> &[Slot] {
        &self.properties
    }
}

impl std::fmt::Debug for ObjectTemplate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ObjectTemplate")
    }
}

pub(super) const JIT_FLAG_ORDINARY: u8 = 1;
pub(super) const JIT_FLAG_PROXY: u8 = 2;
pub(super) const JIT_FLAG_NO_PROTO_IC: u8 = 4;
// objects built by host code without a realm at hand inherit from Object.prototype
const JIT_FLAG_ORPHAN: u8 = 8;
// remembered lookups went through the object as a prototype
const JIT_FLAG_WATCHED: u8 = 16;
const ORPHAN_FLAGS: u8 = JIT_FLAG_ORPHAN | JIT_FLAG_NO_PROTO_IC;

#[inline(always)]
fn class_jit_flags(class: &ObjectClass) -> u8 {
    match class {
        ObjectClass::Ordinary => JIT_FLAG_ORDINARY,
        // an ImageData keeps its fields as plain own properties
        ObjectClass::ImageData => JIT_FLAG_ORDINARY,
        ObjectClass::Proxy(_) => JIT_FLAG_PROXY | JIT_FLAG_NO_PROTO_IC,
        ObjectClass::String(_)
        | ObjectClass::ArrayProto(_)
        | ObjectClass::TypedArrayProto(_)
        | ObjectClass::ModuleNamespace
        | ObjectClass::DeferredModuleNamespace(_)
        | ObjectClass::Svg(_)
        | ObjectClass::Transfer(_)
        | ObjectClass::CssRule(_)
        | ObjectClass::RuleList(_)
        | ObjectClass::MediaList(_)
        | ObjectClass::NamedNodeMap(_)
        | ObjectClass::Arguments(Some(_)) => JIT_FLAG_NO_PROTO_IC,
        _ => 0,
    }
}

#[repr(C)]
#[derive(Clone)]
pub(super) struct JsObject {
    pub(super) shape: Rc<Shape>,
    // the values of the shape's keys, in the same order
    pub(super) properties: Properties,
    pub(super) prototype: Option<ObjectHandle>,
    // cached shape id and class flags sit in existing padding for inline JIT checks
    pub(super) shape_id: u32,
    pub(super) jit_flags: u8,
    pub(super) extensible: bool,
    // the realm a function calls into, zero for the page's own
    pub(super) realm: u16,
    pub(super) class: ObjectClass,
}

const INDEX_THRESHOLD: usize = 8;

impl Default for JsObject {
    fn default() -> Self {
        Self::new()
    }
}

impl FromIterator<(String, Value)> for JsObject {
    fn from_iter<I: IntoIterator<Item = (String, Value)>>(iterator: I) -> Self {
        let mut object = Self::new();
        for (key, value) in iterator {
            object.insert(key, value);
        }
        object
    }
}

// an integer key orders before string keys, as own property enumeration requires
pub(super) fn array_index(key: &str) -> Option<u32> {
    if key == "0" {
        return Some(0);
    }
    if key.is_empty()
        || key.len() > 10
        || !key.as_bytes()[0].is_ascii_digit()
        || key.starts_with('0')
    {
        return None;
    }
    key.parse::<u32>().ok().filter(|index| *index != u32::MAX)
}

impl JsObject {
    #[inline(always)]
    fn set_shape(&mut self, shape: Rc<Shape>) {
        self.leave_chains();
        self.shape_id = shape.id;
        self.shape = shape;
    }

    #[inline(always)]
    pub(super) fn set_class(&mut self, class: ObjectClass) {
        self.leave_chains();
        self.jit_flags = class_jit_flags(&class) | if self.is_orphan() { ORPHAN_FLAGS } else { 0 };
        self.class = class;
    }

    pub(super) fn new() -> Self {
        let shape = Shape::root();
        let shape_id = shape.id;
        Self {
            shape,
            properties: Properties::default(),
            prototype: None,
            shape_id,
            jit_flags: JIT_FLAG_ORDINARY | ORPHAN_FLAGS,
            extensible: true,
            realm: 0,
            class: ObjectClass::Ordinary,
        }
    }

    pub(super) fn with_prototype(prototype: Option<ObjectHandle>, class: ObjectClass) -> Self {
        let jit_flags = class_jit_flags(&class);
        Self {
            prototype,
            jit_flags,
            class,
            ..Self::new()
        }
    }

    // an object built straight from a shared shape and pre-sized slots
    pub(super) fn from_shape(
        shape: Rc<Shape>,
        slots: Vec<Slot>,
        prototype: Option<ObjectHandle>,
    ) -> Self {
        debug_assert_eq!(shape.keys.len(), slots.len());
        let shape_id = shape.id;
        Self {
            shape,
            properties: Properties::from_vec(slots),
            prototype,
            shape_id,
            jit_flags: JIT_FLAG_ORDINARY,
            extensible: true,
            realm: 0,
            class: ObjectClass::Ordinary,
        }
    }

    pub(super) fn from_shape_with_class(
        shape: Rc<Shape>,
        slots: Vec<Slot>,
        prototype: Option<ObjectHandle>,
        class: ObjectClass,
    ) -> Self {
        Self {
            jit_flags: class_jit_flags(&class),
            class,
            ..Self::from_shape(shape, slots, prototype)
        }
    }

    #[inline]
    pub(super) fn from_shape_filled4(
        shape: Rc<Shape>,
        properties: Properties,
        prototype: Option<ObjectHandle>,
    ) -> Self {
        debug_assert_eq!(shape.keys.len(), 4);
        let shape_id = shape.id;
        Self {
            shape,
            properties,
            prototype,
            shape_id,
            jit_flags: JIT_FLAG_ORDINARY,
            extensible: true,
            realm: 0,
            class: ObjectClass::Ordinary,
        }
    }

    #[inline]
    pub(super) unsafe fn from_shape_raw_up_to4(
        heap: &super::heap::Heap,
        shape: Rc<Shape>,
        src: *const Value,
        prototype: Option<ObjectHandle>,
    ) -> Self {
        let count = shape.keys.len();
        debug_assert!(count <= 4);
        let shape_id = shape.id;
        let properties = unsafe { Properties::from_raw_values_up_to4(heap, src, count) };
        Self {
            shape,
            properties,
            prototype,
            shape_id,
            jit_flags: JIT_FLAG_ORDINARY,
            extensible: true,
            realm: 0,
            class: ObjectClass::Ordinary,
        }
    }

    #[inline]
    pub(super) unsafe fn from_shape_raw_values(
        heap: &super::heap::Heap,
        shape: Rc<Shape>,
        src: *const Value,
        count: usize,
        prototype: Option<ObjectHandle>,
    ) -> Self {
        debug_assert_eq!(shape.keys.len(), count);
        let shape_id = shape.id;
        let properties = if count <= 4 {
            unsafe { Properties::from_raw_values_up_to4(heap, src, count) }
        } else {
            let mut slots = Vec::with_capacity(count);
            for i in 0..count {
                slots.push(Slot::Data(unsafe { std::ptr::read(src.add(i)) }));
            }
            Properties::from_vec(slots)
        };
        Self {
            shape,
            properties,
            prototype,
            shape_id,
            jit_flags: JIT_FLAG_ORDINARY,
            extensible: true,
            realm: 0,
            class: ObjectClass::Ordinary,
        }
    }

    #[inline(always)]
    pub(super) fn is_orphan(&self) -> bool {
        self.jit_flags & JIT_FLAG_ORPHAN != 0
    }

    pub(super) fn from_shape_orphan(shape: Rc<Shape>, slots: Vec<Slot>) -> Self {
        debug_assert_eq!(shape.keys.len(), slots.len());
        let shape_id = shape.id;
        Self {
            shape,
            properties: Properties::from_vec(slots),
            prototype: None,
            shape_id,
            jit_flags: JIT_FLAG_ORDINARY | ORPHAN_FLAGS,
            extensible: true,
            realm: 0,
            class: ObjectClass::Ordinary,
        }
    }

    // an object with another's keys, prototype and class and these properties in the same
    // order, which shares the other's shape instead of building one key by key
    pub(super) fn with_shape_of(template: &JsObject, properties: Vec<Property>) -> Self {
        debug_assert_eq!(template.properties.len(), properties.len());
        if template.shape.attrs.len() == properties.len()
            && template
                .shape
                .attrs
                .iter()
                .zip(&properties)
                .all(|(&attr, property)| attr == property.attrs())
        {
            return Self {
                shape: template.shape.clone(),
                properties: Properties::from_vec(
                    properties
                        .into_iter()
                        .map(|property| property.slot)
                        .collect(),
                ),
                prototype: template.prototype.clone(),
                shape_id: template.shape.id,
                jit_flags: template.jit_flags,
                extensible: template.extensible,
                realm: 0,
                class: template.class.clone(),
            };
        }
        let shape = Shape::root();
        let shape_id = shape.id;
        let mut object = Self {
            shape,
            properties: Properties::from_vec(Vec::with_capacity(properties.len())),
            prototype: template.prototype.clone(),
            shape_id,
            jit_flags: template.jit_flags,
            extensible: template.extensible,
            realm: 0,
            class: template.class.clone(),
        };
        for (key, property) in template.shape.keys.iter().zip(properties) {
            object.define_key(key, property);
        }
        object
    }

    pub(super) fn shape_handle(&self) -> Option<Rc<Shape>> {
        (!self.shape.own).then(|| self.shape.clone())
    }

    #[inline]
    pub(super) fn own_data_or_missing(&self, heap: &super::heap::Heap, key: &str) -> Option<Value> {
        match self.own_data_or_getter_or_missing(heap, key)? {
            IcGetHit::Value(val) => Some(val),
            IcGetHit::Missing => Some(Value::Undefined),
            IcGetHit::Getter(_) => None,
        }
    }

    pub(super) fn own_data_or_getter_or_missing(
        &self,
        heap: &super::heap::Heap,
        key: &str,
    ) -> Option<IcGetHit> {
        self.read_found(heap, &self.find_plain(heap, key)?)
    }

    fn find_plain(&self, heap: &super::heap::Heap, key: &str) -> Option<Found> {
        if (self.jit_flags & JIT_FLAG_NO_PROTO_IC) != 0 {
            return None;
        }
        let mask = key_bloom_mask(key);
        let mut hash32 = 0u32;
        if let Some(index) = self.shape.position_with_mask_hash(key, mask, &mut hash32) {
            return Some(Found::Own(index as u32));
        }
        let mut proto = self.prototype.as_ref();
        for _ in 0..MOST_PROTOTYPES {
            let Some(handle) = proto else {
                return Some(Found::Missing);
            };
            // safety: non-reentrant read of plain prototype chain objects inside run_fast
            let borrowed = unsafe { heap.object_ref(handle)? };
            if (borrowed.jit_flags & JIT_FLAG_NO_PROTO_IC) != 0 {
                return None;
            }
            if let Some(index) = borrowed
                .shape
                .position_with_mask_hash(key, mask, &mut hash32)
            {
                return Some(Found::Held(handle.clone(), index as u32));
            }
            proto = borrowed.prototype.as_ref();
        }
        None
    }

    #[inline(always)]
    fn read_found(&self, heap: &super::heap::Heap, found: &Found) -> Option<IcGetHit> {
        let slot = match found {
            Found::Own(index) => self.properties.get(*index as usize)?,
            // safety: as above, and a prototype chain keeps what is on it alive
            Found::Held(holder, index) => unsafe { heap.object_ref(holder)? }
                .properties
                .get(*index as usize)?,
            Found::Missing => return Some(IcGetHit::Missing),
        };
        Some(match slot {
            Slot::Data(value) => IcGetHit::Value(value.resolve()),
            Slot::Accessor(accessors) => match &accessors.get {
                Some(getter) => IcGetHit::Getter(getter.clone()),
                None => IcGetHit::Value(Value::Undefined),
            },
        })
    }

    // a read at a place that sees too many shapes to cache them itself
    pub(super) fn read_remembered(
        handle: &ObjectHandle,
        heap: &super::heap::Heap,
        key: &str,
        ic: &PropIc,
    ) -> Option<IcGetHit> {
        // safety: single-threaded VM, and nothing below runs script
        let object = unsafe { heap.object_ref(handle)? };
        if (object.jit_flags & JIT_FLAG_NO_PROTO_IC) != 0 {
            return None;
        }
        let lookups = unsafe { &mut *heap.lookups() };
        // safety: single-threaded VM, never re-entered during mutation
        let inner = unsafe { &mut *ic.0.get() };
        if inner.key == 0 {
            inner.key = lookups.key(key);
        }
        let prototype = object.prototype.as_ref();
        let epoch = CHAIN_EPOCH.get();
        if object.shape_id != 0
            && let Some(found) = lookups.find(object.shape_id, inner.key, prototype, epoch)
        {
            return object.read_found(heap, found);
        }
        let found = object.find_plain(heap, key)?;
        let hit = object.read_found(heap, &found);
        if object.shape_id == 0 {
            if let Some(object) = unsafe { heap.object_mut(handle) } {
                object.name_unshared_shape();
            }
            return hit;
        }
        let watched = match &found {
            Found::Own(_) => Some(epoch),
            Found::Held(holder, _) => Self::watch_chain(heap, prototype, Some(holder)),
            Found::Missing => Self::watch_chain(heap, prototype, None),
        };
        if watched.is_none() {
            return hit;
        }
        lookups.remember(object.shape_id, inner.key, prototype, epoch, found);
        hit
    }

    // marks the objects a lookup went through, whose change makes it stale. none when one is
    // borrowed and cannot be marked
    fn watch_chain(
        heap: &super::heap::Heap,
        first: Option<&ObjectHandle>,
        last: Option<&ObjectHandle>,
    ) -> Option<u32> {
        let mut next = first.cloned();
        while let Some(handle) = next {
            // safety: single-threaded VM, no other reference to the object is held here
            let object = unsafe { heap.object_mut(&handle) }?;
            object.jit_flags |= JIT_FLAG_WATCHED;
            next = object.prototype.clone().filter(|_| last != Some(&handle));
        }
        Some(CHAIN_EPOCH.get())
    }

    pub(super) fn watch_way(
        heap: &super::heap::Heap,
        first: &ObjectHandle,
        last: &ObjectHandle,
    ) -> Option<u32> {
        Self::watch_chain(heap, Some(first), Some(last))
    }

    pub(super) fn plain_slot(&self, index: usize) -> Option<Value> {
        self.properties
            .get(index)?
            .value()
            .filter(|value| !matches!(value, Value::Uninitialized))
            .map(Value::resolve)
    }

    // adds a property as an assignment to a new name would, where the object has no other way
    pub(super) fn add_plain_data(&mut self, key: &str, value: &Value) -> bool {
        let adds = self.keeps_plain_writes()
            && self.extensible
            && !is_symbol_key(key)
            && !self.contains_key(key);
        if adds {
            self.define_key(key, Property::data(value.clone()));
        }
        adds
    }

    // the value of a property of its own whose write does no more than store another
    pub(super) fn plain_value_mut(&mut self, key: &str) -> Option<&mut Value> {
        let index = self.position(key)?;
        self.plain_write_slot(index)
    }

    pub(super) fn plain_write_slot(&mut self, index: usize) -> Option<&mut Value> {
        if !self.keeps_plain_writes()
            || self
                .shape
                .attrs
                .get(index)
                .is_none_or(|attrs| attrs & (ATTR_ACCESSOR | ATTR_WRITABLE) != ATTR_WRITABLE)
        {
            return None;
        }
        match self.properties.as_mut_slice().get_mut(index) {
            Some(Slot::Data(slot))
                if !matches!(
                    slot,
                    Value::Binding(_) | Value::ConstBinding(_) | Value::Uninitialized
                ) =>
            {
                Some(slot)
            }
            _ => None,
        }
    }

    #[inline(always)]
    fn leave_chains(&mut self) {
        if self.jit_flags & JIT_FLAG_WATCHED != 0 {
            self.jit_flags &= !JIT_FLAG_WATCHED;
            CHAIN_EPOCH.set(CHAIN_EPOCH.get().wrapping_add(1));
        }
    }

    // lets lookups in an object with a shape of its own be remembered until it changes
    fn name_unshared_shape(&mut self) {
        if let Some(shape) = Rc::get_mut(&mut self.shape)
            && shape.own
            && let Some(id) = spare_shape_id()
        {
            shape.id = id;
            self.shape_id = id;
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn record_get_ic_fast(&self, heap: &super::heap::Heap, key: &str, ic: &PropIc) {
        if ic.is_megamorphic() {
            return;
        }
        if self.shape.own || (self.jit_flags & JIT_FLAG_NO_PROTO_IC) != 0 {
            ic.note_uncacheable();
            return;
        }
        let shape_ptr = Rc::as_ptr(&self.shape);
        let mask = key_bloom_mask(key);
        if let Some(index) = self.shape.position_with_mask(key, mask) {
            let Ok(index_u16) = u16::try_from(index) else {
                ic.note_uncacheable();
                return;
            };
            let attrs = self.shape.attrs[index];
            let entry = if (attrs & ATTR_ACCESSOR) != 0 {
                IcEntry::OwnAccessor {
                    shape: ShapePin::new(&self.shape),
                    index: index_u16,
                }
            } else {
                IcEntry::OwnData {
                    shape: ShapePin::new(&self.shape),
                    index: index_u16,
                    writable: (attrs & ATTR_WRITABLE) != 0,
                }
            };
            ic.replace_or_insert(
                |existing| match existing {
                    IcEntry::OwnData { shape, .. } | IcEntry::OwnAccessor { shape, .. } => {
                        shape.matches(shape_ptr)
                    }
                    _ => false,
                },
                entry,
            );
            return;
        }
        if matches!(self.class, ObjectClass::String(_)) {
            ic.note_uncacheable();
            return;
        }
        let Some(first_proto) = self.prototype.clone() else {
            if !self.is_orphan() {
                ic.replace_or_insert(
                    |existing| {
                        matches!(existing, IcEntry::Missing { receiver, .. } if receiver.matches(shape_ptr))
                    },
                    IcEntry::Missing {
                        receiver: ShapePin::new(&self.shape),
                        proto: None,
                    },
                );
            } else {
                ic.note_uncacheable();
            }
            return;
        };
        let mut skipped: [Option<(ObjectWeak, ShapePin)>; MOST_PROTOTYPES] =
            [const { None }; MOST_PROTOTYPES];
        let mut current = first_proto;
        for depth in 0..MOST_PROTOTYPES {
            // safety: non-reentrant read of prototype chain inside leaf helper
            let Some(object) = (unsafe { heap.object_ref(&current) }) else {
                return;
            };
            if (object.jit_flags & JIT_FLAG_NO_PROTO_IC) != 0 {
                ic.note_uncacheable();
                return;
            }
            if let Some(index) = object.shape.position_with_mask(key, mask) {
                let Ok(index_u16) = u16::try_from(index) else {
                    ic.note_uncacheable();
                    return;
                };
                let accessor = (object.shape.attrs[index] & ATTR_ACCESSOR) != 0;
                let entry = if depth == 0 {
                    if accessor {
                        IcEntry::ProtoAccessor {
                            receiver: ShapePin::new(&self.shape),
                            holder: current.downgrade(),
                            holder_shape: ShapePin::new(&object.shape),
                            index: index_u16,
                        }
                    } else {
                        IcEntry::ProtoData {
                            receiver: Some(ShapePin::new(&self.shape)),
                            holder: current.downgrade(),
                            holder_shape: ShapePin::new(&object.shape),
                            index: index_u16,
                        }
                    }
                } else {
                    let hops = skipped[..depth]
                        .iter_mut()
                        .filter_map(Option::take)
                        .collect();
                    IcEntry::DeepProto {
                        receiver: ShapePin::new(&self.shape),
                        chain: Box::new(DeepProtoChain {
                            skipped: hops,
                            holder: current.downgrade(),
                            holder_shape: ShapePin::new(&object.shape),
                            index: index_u16,
                            accessor,
                        }),
                    }
                };
                ic.replace_or_insert(
                    |existing| match existing {
                        IcEntry::ProtoData {
                            receiver: Some(receiver),
                            ..
                        }
                        | IcEntry::ProtoAccessor { receiver, .. }
                        | IcEntry::DeepProto { receiver, .. }
                        | IcEntry::Missing { receiver, .. }
                        | IcEntry::DeepMissing { receiver, .. } => receiver.matches(shape_ptr),
                        _ => false,
                    },
                    entry,
                );
                return;
            }
            if object.prototype.is_none() {
                if !object.is_orphan() && !self.is_orphan() {
                    let entry = if depth == 0 {
                        IcEntry::Missing {
                            receiver: ShapePin::new(&self.shape),
                            proto: Some(Box::new(ProtoGuard {
                                holder: current.downgrade(),
                                shape: ShapePin::new(&object.shape),
                            })),
                        }
                    } else {
                        let mut hops: Vec<(ObjectWeak, ShapePin)> = Vec::with_capacity(depth + 1);
                        for slot in &mut skipped[..depth] {
                            if let Some(pair) = slot.take() {
                                hops.push(pair);
                            }
                        }
                        hops.push((current.downgrade(), ShapePin::new(&object.shape)));
                        IcEntry::DeepMissing {
                            receiver: ShapePin::new(&self.shape),
                            chain: Box::new(DeepMissingChain { chain: hops }),
                        }
                    };
                    ic.replace_or_insert(
                        |existing| match existing {
                            IcEntry::ProtoData {
                                receiver: Some(receiver),
                                ..
                            }
                            | IcEntry::ProtoAccessor { receiver, .. }
                            | IcEntry::DeepProto { receiver, .. }
                            | IcEntry::Missing { receiver, .. }
                            | IcEntry::DeepMissing { receiver, .. } => receiver.matches(shape_ptr),
                            _ => false,
                        },
                        entry,
                    );
                } else {
                    ic.note_uncacheable();
                }
                return;
            }
            if object.is_orphan() {
                ic.note_uncacheable();
                return;
            }
            skipped[depth] = Some((current.downgrade(), ShapePin::new(&object.shape)));
            let Some(next) = object.prototype.clone() else {
                return;
            };
            current = next;
        }
        ic.note_uncacheable();
    }

    #[inline]
    pub(super) fn array_iterator_intact(&self, expected: &Value) -> bool {
        let Value::Object(expected_obj) = expected else {
            return false;
        };
        // realm creates Array.prototype with "values" at 0 and "@@iterator" at 1
        let index = if self
            .shape
            .keys
            .get(1)
            .is_some_and(|k| &**k == symbol_key!(iterator))
        {
            1
        } else {
            let Some(pos) = self.shape.position(symbol_key!(iterator)) else {
                return false;
            };
            pos
        };
        matches!(
            self.properties.get(index),
            Some(Slot::Data(Value::Object(actual))) if ObjectHandle::ptr_eq(actual, expected_obj)
        )
    }

    #[inline]
    pub(super) fn regexp_split_intact(&self, heap: &super::heap::Heap) -> bool {
        // realm installs REGEXP_METHODS in order, placing "@@split" at slot 7
        let index = if self
            .shape
            .keys
            .get(7)
            .is_some_and(|k| &**k == symbol_key!(split))
        {
            7
        } else {
            let Some(pos) = self.shape.position(symbol_key!(split)) else {
                return false;
            };
            pos
        };
        let Some(Slot::Data(Value::Object(method_obj))) = self.properties.get(index) else {
            return false;
        };
        let Some(borrowed) = (unsafe { heap.object_ref(method_obj) }) else {
            return false;
        };
        matches!(
            &borrowed.class,
            ObjectClass::Native(native)
                if matches!(**native, super::realm::Native::RegExp(super::regexp::RegExpMethod::Split))
        )
    }

    #[inline]
    pub(super) fn string_split_intact(&self, heap: &super::heap::Heap) -> bool {
        // realm installs toString, valueOf, then STRING_METHODS, placing "split" at slot 23
        let index = if self.shape.keys.get(23).is_some_and(|k| &**k == "split") {
            23
        } else {
            let Some(pos) = self.shape.position("split") else {
                return false;
            };
            pos
        };
        let Some(Slot::Data(Value::Object(method_obj))) = self.properties.get(index) else {
            return false;
        };
        let Some(borrowed) = (unsafe { heap.object_ref(method_obj) }) else {
            return false;
        };
        matches!(
            &borrowed.class,
            ObjectClass::Native(native)
                if matches!(**native, super::realm::Native::String(super::strings::StringMethod::Split))
        )
    }

    #[inline]
    pub(super) fn array_pop_intact(&self, heap: &super::heap::Heap) -> bool {
        // realm installs values, @@iterator, keys, entries, then ARRAY_METHODS, placing "pop" at slot 22
        let index = if self.shape.keys.get(22).is_some_and(|k| &**k == "pop") {
            22
        } else {
            let Some(pos) = self.shape.position("pop") else {
                return false;
            };
            pos
        };
        let Some(Slot::Data(Value::Object(method_obj))) = self.properties.get(index) else {
            return false;
        };
        let Some(borrowed) = (unsafe { heap.object_ref(method_obj) }) else {
            return false;
        };
        matches!(
            &borrowed.class,
            ObjectClass::Native(native)
                if matches!(**native, super::realm::Native::Array(super::arrays::ArrayMethod::Pop))
        )
    }

    #[inline]
    pub(super) fn has_no_indexed_keys(&self) -> bool {
        !self.shape.has_integer_key
    }

    #[inline(always)]
    pub(super) fn regexp_split_intact_fast(
        &self,
        heap: &super::heap::Heap,
        expected_shape: u32,
        slot_idx: usize,
        expected_fn: ObjectWeak,
    ) -> bool {
        if self.shape_id == expected_shape {
            return matches!(
                self.properties.get(slot_idx),
                Some(Slot::Data(Value::Object(method_obj))) if expected_fn.matches(method_obj)
            );
        }
        self.regexp_split_intact(heap)
    }

    #[inline(always)]
    pub(super) fn string_split_intact_fast(
        &self,
        heap: &super::heap::Heap,
        expected_shape: u32,
        slot_idx: usize,
        expected_fn: ObjectWeak,
    ) -> bool {
        if self.shape_id == expected_shape {
            return matches!(
                self.properties.get(slot_idx),
                Some(Slot::Data(Value::Object(method_obj))) if expected_fn.matches(method_obj)
            );
        }
        self.string_split_intact(heap)
    }

    #[inline(always)]
    pub(super) fn array_pop_intact_fast(
        &self,
        heap: &super::heap::Heap,
        expected_shape: u32,
        slot_idx: usize,
        expected_fn: ObjectWeak,
    ) -> bool {
        if self.shape_id == expected_shape {
            return matches!(
                self.properties.get(slot_idx),
                Some(Slot::Data(Value::Object(method_obj))) if expected_fn.matches(method_obj)
            );
        }
        self.array_pop_intact(heap)
    }

    #[inline(always)]
    pub(super) fn shape_id(&self) -> u32 {
        self.shape_id
    }

    #[inline]
    pub(super) fn shape_keys(&self) -> &[Rc<str>] {
        &self.shape.keys
    }

    #[inline]
    pub(super) fn has_no_accessors(&self) -> bool {
        self.shape.attrs.iter().all(|&a| (a & ATTR_ACCESSOR) == 0)
    }

    #[inline]
    pub(super) fn is_slot_enumerable(&self, index: usize) -> bool {
        (self.shape.attrs[index] & ATTR_ENUMERABLE) != 0
    }

    #[inline]
    pub(super) fn is_plain_regexp_own(&self) -> bool {
        self.shape.keys.len() == 1 && &*self.shape.keys[0] == "lastIndex"
    }

    #[inline]
    pub(super) fn plain_writable_last_index(&self) -> Option<f64> {
        if self.is_plain_regexp_own()
            && (self.shape.attrs[0] & (ATTR_ACCESSOR | ATTR_WRITABLE)) == ATTR_WRITABLE
            && let Some(Slot::Data(Value::Number(n))) = self.properties.first()
        {
            Some(*n)
        } else {
            None
        }
    }

    #[inline]
    pub(super) fn set_plain_last_index(&mut self, index: usize) -> bool {
        if self.is_plain_regexp_own()
            && (self.shape.attrs[0] & (ATTR_ACCESSOR | ATTR_WRITABLE)) == ATTR_WRITABLE
            && let Some(Slot::Data(slot)) = self.properties.as_mut_slice().first_mut()
        {
            *slot = Value::Number(index as f64);
            true
        } else {
            false
        }
    }

    #[inline]
    pub(super) fn array_constructor_intact(&self, heap: &super::heap::Heap) -> bool {
        let index = match self.shape.keys.len().checked_sub(1) {
            Some(last) if &*self.shape.keys[last] == "constructor" => last,
            _ => {
                let Some(pos) = self.shape.position("constructor") else {
                    return false;
                };
                pos
            }
        };
        let Some(Slot::Data(Value::Object(ctor_obj))) = self.properties.get(index) else {
            return false;
        };
        let Some(borrowed) = (unsafe { heap.object_ref(ctor_obj) }) else {
            return false;
        };
        matches!(
            &borrowed.class,
            ObjectClass::Native(native) if matches!(**native, super::realm::Native::ArrayConstructor)
        )
    }

    // whether writing a property here does no more than store it
    #[inline(always)]
    fn keeps_plain_writes(&self) -> bool {
        matches!(self.class, ObjectClass::Ordinary | ObjectClass::Function(_))
    }

    #[inline]
    pub(super) fn set_own_plain_data_or_add(
        &mut self,
        receiver: &ObjectHandle,
        heap: &super::heap::Heap,
        object_proto: &ObjectHandle,
        object_proto_shape: u32,
        key: &str,
        value: Value,
    ) -> Result<(), Value> {
        if !self.keeps_plain_writes() {
            return Err(value);
        }
        let mask = key_bloom_mask(key);
        let mut hash32 = 0u32;
        if let Some(index) = self.shape.position_with_mask_hash(key, mask, &mut hash32) {
            let attrs = self.shape.attrs[index];
            if (attrs & ATTR_ACCESSOR) != 0 || (attrs & ATTR_WRITABLE) == 0 {
                return Err(value);
            }
            let plain = matches!(
                self.properties.get(index),
                Some(Slot::Data(current))
                    if !matches!(current, Value::Binding(_) | Value::ConstBinding(_))
            );
            if !plain {
                return Err(value);
            }
            if let Slot::Data(slot) = &mut self.properties.as_mut_slice()[index] {
                let old = std::mem::replace(slot, value);
                old.fast_drop();
            }
            return Ok(());
        }
        if !self.extensible || self.is_orphan() {
            return Err(value);
        }
        let mut next = self.prototype.as_ref();
        while let Some(proto) = next {
            if ObjectHandle::ptr_eq(receiver, proto) {
                return Err(value);
            }
            // safety: receiver != proto and non-reentrant inside run_fast
            let Some(borrowed) = (unsafe { heap.object_ref(proto) }) else {
                return Err(value);
            };
            if ObjectHandle::ptr_eq(proto, object_proto) && borrowed.shape_id == object_proto_shape
            {
                if key == "__proto__" {
                    return Err(value);
                }
            } else if (borrowed.jit_flags & JIT_FLAG_NO_PROTO_IC) != 0 {
                return Err(value);
            } else if let Some(index) =
                borrowed
                    .shape
                    .position_with_mask_hash(key, mask, &mut hash32)
            {
                // plain data that may be written lets the receiver have one of its own
                if borrowed.shape.attrs[index] & (ATTR_ACCESSOR | ATTR_WRITABLE) != ATTR_WRITABLE {
                    return Err(value);
                }
                break;
            }
            next = borrowed.prototype.as_ref();
        }
        if self.shape.own || self.properties.len() >= SHARED_KEYS {
            self.own_shape().push_own(Rc::from(key), ATTR_DATA);
        } else {
            let next = self.shape.with_key_attrs(key, ATTR_DATA);
            self.set_shape(next);
            let length = self.properties.len();
            if length == self.properties.capacity() {
                let doubled = (length * 2).max(4);
                let wanted = self.shape.longest.get().clamp(length + 1, doubled);
                self.properties.reserve_exact_in(heap, wanted - length);
            }
        }
        self.properties.push(Slot::Data(value));
        Ok(())
    }

    #[inline]
    pub(super) fn ic_get_fast(&self, heap: &super::heap::Heap, ic: &PropIc) -> Option<IcGetHit> {
        if matches!(
            self.class,
            ObjectClass::Proxy(_) | ObjectClass::ArrayProto(_) | ObjectClass::TypedArrayProto(_)
        ) {
            return None;
        }
        let shape_ptr = Rc::as_ptr(&self.shape);
        // safety: single-threaded VM, entries are read without re-entering PropIc
        let inner = unsafe { &*ic.0.get() };
        let entries = inner.entries.as_deref()?;
        for entry in entries {
            match entry {
                IcEntry::Empty => break,
                IcEntry::OwnData { shape, index, .. } => {
                    if shape.matches(shape_ptr)
                        && let Some(Slot::Data(value)) = self.properties.get(*index as usize)
                    {
                        return Some(IcGetHit::Value(value.resolve()));
                    }
                }
                IcEntry::OwnAccessor { shape, index } => {
                    if shape.matches(shape_ptr)
                        && let Some(Slot::Accessor(accessors)) =
                            self.properties.get(*index as usize)
                    {
                        return Some(match &accessors.get {
                            Some(getter) => IcGetHit::Getter(getter.clone()),
                            None => IcGetHit::Value(Value::Undefined),
                        });
                    }
                }
                IcEntry::ProtoData {
                    receiver: Some(receiver),
                    holder,
                    holder_shape,
                    index,
                } => {
                    if receiver.matches(shape_ptr)
                        && !matches!(self.class, ObjectClass::String(_))
                        && let Some(prototype) = &self.prototype
                        && holder.matches(prototype)
                        && let Some(value) =
                            Self::held_data_fast(heap, prototype, holder_shape, *index as usize)
                    {
                        return Some(IcGetHit::Value(value));
                    }
                }
                IcEntry::ProtoAccessor {
                    receiver,
                    holder,
                    holder_shape,
                    index,
                } => {
                    if receiver.matches(shape_ptr)
                        && !matches!(self.class, ObjectClass::String(_))
                        && let Some(prototype) = &self.prototype
                        && holder.matches(prototype)
                        && let Some(hit) =
                            Self::held_accessor_fast(heap, prototype, holder_shape, *index as usize)
                    {
                        return Some(hit);
                    }
                }
                IcEntry::DeepProto { receiver, chain } => {
                    if receiver.matches(shape_ptr)
                        && !matches!(self.class, ObjectClass::String(_))
                        && let Some(prototype) = &self.prototype
                        && let Some(hit) = Self::check_chain_fast(
                            heap,
                            prototype,
                            &chain.skipped,
                            &chain.holder,
                            &chain.holder_shape,
                            chain.index as usize,
                            chain.accessor,
                        )
                    {
                        return Some(hit);
                    }
                }
                IcEntry::Missing { receiver, proto }
                    if receiver.matches(shape_ptr)
                        && !matches!(self.class, ObjectClass::String(_))
                        && !self.is_orphan()
                        && Self::check_missing_proto_fast(
                            heap,
                            &self.prototype,
                            proto.as_deref(),
                        ) =>
                {
                    return Some(IcGetHit::Missing);
                }
                IcEntry::DeepMissing { receiver, chain } => {
                    if receiver.matches(shape_ptr)
                        && !matches!(self.class, ObjectClass::String(_))
                        && !self.is_orphan()
                        && let Some(prototype) = &self.prototype
                        && Self::check_deep_missing_fast(heap, prototype, &chain.chain)
                    {
                        return Some(IcGetHit::Missing);
                    }
                }
                _ => {}
            }
        }
        None
    }

    #[inline]
    pub(super) fn ic_set_fast(
        &mut self,
        heap: &super::heap::Heap,
        ic: &PropIc,
        value: Value,
    ) -> Result<(), Value> {
        if !self.keeps_plain_writes() {
            return Err(value);
        }
        let shape_ptr = Rc::as_ptr(&self.shape);
        // safety: single-threaded VM, entries are read without re-entering PropIc
        let inner = unsafe { &*ic.0.get() };
        let Some(entries) = inner.entries.as_deref() else {
            return Err(value);
        };
        for entry in entries {
            match entry {
                IcEntry::Empty => break,
                IcEntry::OwnData {
                    shape,
                    index,
                    writable: true,
                } => {
                    if shape.matches(shape_ptr) {
                        let index = *index as usize;
                        let plain = matches!(
                            self.properties.get(index),
                            Some(Slot::Data(current))
                                if !matches!(current, Value::Binding(_) | Value::ConstBinding(_))
                        );
                        if !plain {
                            return Err(value);
                        }
                        if let Slot::Data(slot) = &mut self.properties.as_mut_slice()[index] {
                            let old = std::mem::replace(slot, value);
                            old.fast_drop();
                        }
                        return Ok(());
                    }
                }
                IcEntry::OwnAdd { from, to, chain } => {
                    if from.matches(shape_ptr)
                        && self.extensible
                        && !self.is_orphan()
                        && match &self.prototype {
                            None => chain.is_empty(),
                            Some(prototype) => {
                                !chain.is_empty()
                                    && Self::check_deep_missing_fast(heap, prototype, chain)
                            }
                        }
                        && let Some(next_shape) = to.upgrade()
                    {
                        let length = self.properties.len();
                        self.set_shape(next_shape);
                        if length == self.properties.capacity() {
                            let doubled = (length * 2).max(4);
                            let wanted = self.shape.longest.get().clamp(length + 1, doubled);
                            self.properties.reserve_exact_in(heap, wanted - length);
                        }
                        self.properties.push(Slot::Data(value));
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        Err(value)
    }

    #[inline]
    pub(super) fn ic_array_get_fast(
        heap: &super::heap::Heap,
        prototype: &ObjectHandle,
        ic: &PropIc,
    ) -> Option<Value> {
        let inner = unsafe { &*ic.0.get() };
        let entries = inner.entries.as_deref()?;
        for entry in entries {
            match entry {
                IcEntry::Empty => break,
                IcEntry::ProtoData {
                    receiver: None,
                    holder,
                    holder_shape,
                    index,
                } if holder.matches(prototype) => {
                    if let Some(value) =
                        Self::held_data_fast(heap, prototype, holder_shape, *index as usize)
                    {
                        return Some(value);
                    }
                }
                _ => {}
            }
        }
        None
    }

    #[inline]
    pub(super) fn ic_string_get_fast(
        heap: &super::heap::Heap,
        prototype: &ObjectHandle,
        ic: &PropIc,
    ) -> Option<Value> {
        let inner = unsafe { &*ic.0.get() };
        let entries = inner.entries.as_deref()?;
        for entry in entries {
            match entry {
                IcEntry::Empty => break,
                IcEntry::StringMethod {
                    holder,
                    holder_shape,
                    index,
                } if holder.matches(prototype) => {
                    if let Some(value) =
                        Self::held_data_fast(heap, prototype, holder_shape, *index as usize)
                    {
                        return Some(value);
                    }
                }
                _ => {}
            }
        }
        None
    }

    #[inline]
    fn check_missing_proto_fast(
        heap: &super::heap::Heap,
        prototype: &Option<ObjectHandle>,
        guard: Option<&ProtoGuard>,
    ) -> bool {
        match (prototype, guard) {
            (None, None) => true,
            (Some(proto), Some(guard)) => {
                if !guard.holder.matches(proto) {
                    return false;
                }
                let Some(borrowed) = (unsafe { heap.object_ref(proto) }) else {
                    return false;
                };
                borrowed.prototype.is_none()
                    && !borrowed.is_orphan()
                    && !matches!(
                        borrowed.class,
                        ObjectClass::Proxy(_)
                            | ObjectClass::String(_)
                            | ObjectClass::ArrayProto(_)
                            | ObjectClass::TypedArrayProto(_)
                    )
                    && guard.shape.matches(Rc::as_ptr(&borrowed.shape))
            }
            _ => false,
        }
    }

    #[inline]
    fn check_deep_missing_fast(
        heap: &super::heap::Heap,
        current: &ObjectHandle,
        chain: &[(ObjectWeak, ShapePin)],
    ) -> bool {
        let mut cursor = current;
        let last = chain.len() - 1;
        for (i, (expected, shape)) in chain.iter().enumerate() {
            if !expected.matches(cursor) {
                return false;
            }
            let Some(borrowed) = (unsafe { heap.object_ref(cursor) }) else {
                return false;
            };
            if borrowed.is_orphan()
                || matches!(
                    borrowed.class,
                    ObjectClass::Proxy(_)
                        | ObjectClass::String(_)
                        | ObjectClass::ArrayProto(_)
                        | ObjectClass::TypedArrayProto(_)
                )
                || !shape.matches(Rc::as_ptr(&borrowed.shape))
            {
                return false;
            }
            if i == last {
                return borrowed.prototype.is_none();
            }
            let Some(next) = borrowed.prototype.as_ref() else {
                return false;
            };
            cursor = next;
        }
        false
    }

    #[inline]
    fn held_data_fast(
        heap: &super::heap::Heap,
        holder: &ObjectHandle,
        shape: &ShapePin,
        index: usize,
    ) -> Option<Value> {
        let holder = unsafe { heap.object_ref(holder)? };
        if matches!(
            holder.class,
            ObjectClass::Proxy(_) | ObjectClass::ArrayProto(_) | ObjectClass::TypedArrayProto(_)
        ) || !shape.matches(Rc::as_ptr(&holder.shape))
        {
            return None;
        }
        holder.properties.get(index)?.value().map(Value::resolve)
    }

    #[inline]
    fn held_accessor_fast(
        heap: &super::heap::Heap,
        holder: &ObjectHandle,
        shape: &ShapePin,
        index: usize,
    ) -> Option<IcGetHit> {
        let holder = unsafe { heap.object_ref(holder)? };
        if matches!(
            holder.class,
            ObjectClass::Proxy(_) | ObjectClass::ArrayProto(_) | ObjectClass::TypedArrayProto(_)
        ) || !shape.matches(Rc::as_ptr(&holder.shape))
        {
            return None;
        }
        match holder.properties.get(index)? {
            Slot::Accessor(accessors) => Some(match &accessors.get {
                Some(getter) => IcGetHit::Getter(getter.clone()),
                None => IcGetHit::Value(Value::Undefined),
            }),
            Slot::Data(_) => None,
        }
    }

    fn check_chain_fast(
        heap: &super::heap::Heap,
        current: &ObjectHandle,
        skipped: &[(ObjectWeak, ShapePin)],
        holder: &ObjectWeak,
        holder_shape: &ShapePin,
        index: usize,
        accessor: bool,
    ) -> Option<IcGetHit> {
        let mut cursor = current;
        for (expected, shape) in skipped {
            if !expected.matches(cursor) {
                return None;
            }
            let borrowed = unsafe { heap.object_ref(cursor)? };
            if matches!(
                borrowed.class,
                ObjectClass::Proxy(_)
                    | ObjectClass::String(_)
                    | ObjectClass::ArrayProto(_)
                    | ObjectClass::TypedArrayProto(_)
            ) || !shape.matches(Rc::as_ptr(&borrowed.shape))
            {
                return None;
            }
            cursor = borrowed.prototype.as_ref()?;
        }
        if !holder.matches(cursor) {
            return None;
        }
        if accessor {
            Self::held_accessor_fast(heap, cursor, holder_shape, index)
        } else {
            Self::held_data_fast(heap, cursor, holder_shape, index).map(IcGetHit::Value)
        }
    }

    #[inline(always)]
    pub(super) fn can_record_get_ic(&self) -> bool {
        !self.shape.own && (self.jit_flags & JIT_FLAG_NO_PROTO_IC) == 0
    }

    pub(super) fn record_get_ic(&self, key: &str, ic: &PropIc) {
        if ic.is_megamorphic() {
            return;
        }
        if self.shape.own || (self.jit_flags & JIT_FLAG_NO_PROTO_IC) != 0 {
            ic.note_uncacheable();
            return;
        }
        let shape_ptr = Rc::as_ptr(&self.shape);
        if let Some(index) = self.shape.position(key) {
            let Ok(index_u16) = u16::try_from(index) else {
                ic.note_uncacheable();
                return;
            };
            let attrs = self.shape.attrs[index];
            let entry = if (attrs & ATTR_ACCESSOR) != 0 {
                IcEntry::OwnAccessor {
                    shape: ShapePin::new(&self.shape),
                    index: index_u16,
                }
            } else {
                IcEntry::OwnData {
                    shape: ShapePin::new(&self.shape),
                    index: index_u16,
                    writable: (attrs & ATTR_WRITABLE) != 0,
                }
            };
            ic.replace_or_insert(
                |existing| match existing {
                    IcEntry::OwnData { shape, .. } | IcEntry::OwnAccessor { shape, .. } => {
                        shape.matches(shape_ptr)
                    }
                    _ => false,
                },
                entry,
            );
            return;
        }
        if matches!(self.class, ObjectClass::String(_)) {
            ic.note_uncacheable();
            return;
        }
        let Some(first_proto) = self.prototype.clone() else {
            if !self.is_orphan() {
                ic.replace_or_insert(
                    |existing| {
                        matches!(existing, IcEntry::Missing { receiver, .. } if receiver.matches(shape_ptr))
                    },
                    IcEntry::Missing {
                        receiver: ShapePin::new(&self.shape),
                        proto: None,
                    },
                );
            } else {
                ic.note_uncacheable();
            }
            return;
        };
        // walk up to 6 prototype hops (covers HTML* -> Element -> Node -> EventTarget -> Object)
        // using a stack buffer so uncacheable chains allocate nothing
        let mut skipped: [Option<(ObjectWeak, ShapePin)>; MOST_PROTOTYPES] =
            [const { None }; MOST_PROTOTYPES];
        let mut current = first_proto;
        for depth in 0..MOST_PROTOTYPES {
            let Ok(object) = current.try_borrow() else {
                return;
            };
            if (object.jit_flags & JIT_FLAG_NO_PROTO_IC) != 0 {
                ic.note_uncacheable();
                return;
            }
            if let Some(index) = object.shape.position(key) {
                let Ok(index_u16) = u16::try_from(index) else {
                    return;
                };
                let accessor = (object.shape.attrs[index] & ATTR_ACCESSOR) != 0;
                let entry = if depth == 0 {
                    if accessor {
                        IcEntry::ProtoAccessor {
                            receiver: ShapePin::new(&self.shape),
                            holder: current.downgrade(),
                            holder_shape: ShapePin::new(&object.shape),
                            index: index_u16,
                        }
                    } else {
                        IcEntry::ProtoData {
                            receiver: Some(ShapePin::new(&self.shape)),
                            holder: current.downgrade(),
                            holder_shape: ShapePin::new(&object.shape),
                            index: index_u16,
                        }
                    }
                } else {
                    let hops = skipped[..depth]
                        .iter_mut()
                        .filter_map(Option::take)
                        .collect();
                    IcEntry::DeepProto {
                        receiver: ShapePin::new(&self.shape),
                        chain: Box::new(DeepProtoChain {
                            skipped: hops,
                            holder: current.downgrade(),
                            holder_shape: ShapePin::new(&object.shape),
                            index: index_u16,
                            accessor,
                        }),
                    }
                };
                ic.replace_or_insert(
                    |existing| match existing {
                        IcEntry::ProtoData {
                            receiver: Some(receiver),
                            ..
                        }
                        | IcEntry::ProtoAccessor { receiver, .. }
                        | IcEntry::DeepProto { receiver, .. }
                        | IcEntry::Missing { receiver, .. }
                        | IcEntry::DeepMissing { receiver, .. } => receiver.matches(shape_ptr),
                        _ => false,
                    },
                    entry,
                );
                return;
            }
            if object.prototype.is_none() {
                if !object.is_orphan() && !self.is_orphan() {
                    let entry = if depth == 0 {
                        IcEntry::Missing {
                            receiver: ShapePin::new(&self.shape),
                            proto: Some(Box::new(ProtoGuard {
                                holder: current.downgrade(),
                                shape: ShapePin::new(&object.shape),
                            })),
                        }
                    } else {
                        let mut hops: Vec<(ObjectWeak, ShapePin)> = Vec::with_capacity(depth + 1);
                        for slot in &mut skipped[..depth] {
                            if let Some(pair) = slot.take() {
                                hops.push(pair);
                            }
                        }
                        hops.push((current.downgrade(), ShapePin::new(&object.shape)));
                        IcEntry::DeepMissing {
                            receiver: ShapePin::new(&self.shape),
                            chain: Box::new(DeepMissingChain { chain: hops }),
                        }
                    };
                    ic.replace_or_insert(
                        |existing| {
                            matches!(
                                existing,
                                IcEntry::Missing { receiver, .. }
                                    | IcEntry::DeepMissing { receiver, .. }
                                    if receiver.matches(shape_ptr)
                            )
                        },
                        entry,
                    );
                } else {
                    ic.note_uncacheable();
                }
                return;
            }
            if object.is_orphan() {
                ic.note_uncacheable();
                return;
            }
            let next = object.prototype.clone().expect("checked above");
            skipped[depth] = Some((current.downgrade(), ShapePin::new(&object.shape)));
            drop(object);
            current = next;
        }
        ic.note_uncacheable();
    }

    // the prototype chain when nothing on it keeps the key from being added below: no property
    // of that name, or first one that is plain writable data. adding it then needs only the
    // same chain again
    fn chain_to_add_below(&self, key: &str) -> Option<Box<[(ObjectWeak, ShapePin)]>> {
        let mut chain = Vec::new();
        let mut found = false;
        let mut next = self.prototype.clone();
        while let Some(prototype) = next {
            let borrowed = prototype.try_borrow().ok()?;
            if chain.len() == MOST_PROTOTYPES
                || borrowed.is_orphan()
                || matches!(
                    borrowed.class,
                    ObjectClass::Proxy(_)
                        | ObjectClass::String(_)
                        | ObjectClass::ArrayProto(_)
                        | ObjectClass::TypedArrayProto(_)
                )
            {
                return None;
            }
            if !found && let Some(index) = borrowed.shape.position(key) {
                if borrowed.shape.attrs[index] & (ATTR_ACCESSOR | ATTR_WRITABLE) != ATTR_WRITABLE {
                    return None;
                }
                found = true;
            }
            chain.push((prototype.downgrade(), ShapePin::new(&borrowed.shape)));
            next = borrowed.prototype.clone();
        }
        Some(chain.into())
    }

    pub(super) fn record_set_ic(&self, key: &str, from_shape: Option<Rc<Shape>>, ic: &PropIc) {
        if self.shape.own || !self.keeps_plain_writes() {
            return;
        }
        let Some(index) = self.shape.position(key) else {
            return;
        };
        let Ok(index_u16) = u16::try_from(index) else {
            return;
        };
        let attrs = self.shape.attrs[index];
        if (attrs & ATTR_ACCESSOR) != 0 || (attrs & ATTR_WRITABLE) == 0 {
            return;
        }
        if let Some(from) = from_shape
            && !from.own
            && !Rc::ptr_eq(&from, &self.shape)
            && self.shape.keys.len() == from.keys.len() + 1
            && index == from.keys.len()
            && attrs == ATTR_DATA
            && !self.is_orphan()
            && let Some(chain) = self.chain_to_add_below(key)
        {
            let from_ptr = Rc::as_ptr(&from);
            ic.replace_or_insert(
                |existing| {
                    matches!(existing, IcEntry::OwnAdd { from, .. } if from.matches(from_ptr))
                },
                IcEntry::OwnAdd {
                    from: ShapePin::new(&from),
                    to: ShapePin::new(&self.shape),
                    chain,
                },
            );
            return;
        }
        let shape_ptr = Rc::as_ptr(&self.shape);
        ic.replace_or_insert(
            |existing| {
                matches!(existing, IcEntry::OwnData { shape, .. } if shape.matches(shape_ptr))
            },
            IcEntry::OwnData {
                shape: ShapePin::new(&self.shape),
                index: index_u16,
                writable: true,
            },
        );
    }

    pub(super) fn record_array_method_ic(prototype: &ObjectHandle, key: &str, ic: &PropIc) {
        Self::name_own_shape(prototype);
        let Ok(object) = prototype.try_borrow() else {
            return;
        };
        if matches!(object.class, ObjectClass::Proxy(_)) {
            return;
        }
        if let Some(index) = object.shape.position(key)
            && (object.shape.attrs[index] & ATTR_ACCESSOR) == 0
            && let Ok(index_u16) = u16::try_from(index)
        {
            ic.replace_or_insert(
                |existing| matches!(existing, IcEntry::ProtoData { receiver: None, .. }),
                IcEntry::ProtoData {
                    receiver: None,
                    holder: prototype.downgrade(),
                    holder_shape: ShapePin::new(&object.shape),
                    index: index_u16,
                },
            );
        }
    }

    pub(super) fn record_string_method_ic(prototype: &ObjectHandle, key: &str, ic: &PropIc) {
        Self::name_own_shape(prototype);
        let Ok(object) = prototype.try_borrow() else {
            return;
        };
        if matches!(object.class, ObjectClass::Proxy(_)) {
            return;
        }
        if let Some(index) = object.shape.position(key)
            && (object.shape.attrs[index] & ATTR_ACCESSOR) == 0
            && let Ok(index_u16) = u16::try_from(index)
        {
            ic.replace_or_insert(
                |existing| matches!(existing, IcEntry::StringMethod { .. }),
                IcEntry::StringMethod {
                    holder: prototype.downgrade(),
                    holder_shape: ShapePin::new(&object.shape),
                    index: index_u16,
                },
            );
        }
    }

    // the keys and values this object has, for others made alike to start from; it then holds
    // its values in common with them, and an object with a shape of its own makes none
    pub(super) fn template(&mut self) -> Option<ObjectTemplate> {
        if self.shape.own {
            return None;
        }
        let (shared, all_primitive) = self.properties.share();
        Some(ObjectTemplate {
            shape: self.shape.clone(),
            properties: shared,
            all_primitive,
        })
    }

    pub(super) fn from_template(
        template: &ObjectTemplate,
        prototype: Option<ObjectHandle>,
        class: ObjectClass,
    ) -> Self {
        let jit_flags = class_jit_flags(&class);
        Self {
            shape: template.shape.clone(),
            properties: Properties::from_shared(
                template.properties.clone(),
                template.all_primitive,
            ),
            prototype,
            shape_id: template.shape.id,
            jit_flags,
            extensible: true,
            realm: 0,
            class,
        }
    }

    #[inline]
    pub(super) fn from_template_with_slot(
        heap: &super::heap::Heap,
        template: &ObjectTemplate,
        prototype: Option<ObjectHandle>,
        class: ObjectClass,
        slot_index: usize,
        value: Value,
    ) -> Self {
        let count = template.properties.len();
        debug_assert!(count <= 4 && slot_index < count);
        let ptr = heap.pop_prop_slot4();
        let base = ptr.as_ptr();
        for (i, slot) in template.properties.iter().enumerate() {
            let written = if i == slot_index {
                Slot::Data(value.clone())
            } else {
                slot.clone()
            };
            unsafe { base.add(i).write(written) };
        }
        drop(value);
        let jit_flags = class_jit_flags(&class);
        Self {
            shape: template.shape.clone(),
            properties: Properties {
                ptr,
                len: count as u32,
                cap: 4,
            },
            prototype,
            shape_id: template.shape.id,
            jit_flags,
            extensible: true,
            realm: 0,
            class,
        }
    }

    // whether the object's own keys are these, in this order
    pub(super) fn has_keys<'a>(&self, keys: impl ExactSizeIterator<Item = &'a str>) -> bool {
        keys.len() == self.shape.keys.len()
            && keys.zip(&self.shape.keys).all(|(key, own)| key == &**own)
    }
    // room for exactly this many properties, for objects whose properties are known when made
    pub(super) fn reserve(&mut self, properties: usize) {
        self.properties.reserve_exact(properties);
    }

    // the prototype, defaulting host-built objects to the intrinsic their class implies
    #[inline(always)]
    pub(super) fn prototype_or(
        &self,
        intrinsics: &super::realm::Intrinsics,
    ) -> Option<ObjectHandle> {
        if (self.jit_flags & JIT_FLAG_NO_PROTO_IC) == 0 {
            return self.prototype.clone();
        }
        self.prototype_or_slow(intrinsics)
    }

    #[cold]
    #[inline(never)]
    fn prototype_or_slow(&self, intrinsics: &super::realm::Intrinsics) -> Option<ObjectHandle> {
        if let ObjectClass::ArrayProto(array) = &self.class {
            return match array.borrow().prototype() {
                None => {
                    (self.prototype.clone()).or_else(|| Some(intrinsics.array_prototype.clone()))
                }
                Some(prototype) => prototype.clone(),
            };
        }
        if let ObjectClass::TypedArrayProto(array) = &self.class {
            let borrowed = array.borrow();
            if let Some(object) = &borrowed.object {
                return object.borrow().prototype_or(intrinsics);
            }
            let index = super::typed::ELEMENT_KINDS
                .iter()
                .position(|(candidate, _)| *candidate == borrowed.kind)
                .unwrap_or(0);
            return Some(intrinsics.typed_prototypes[index].clone());
        }
        match &self.prototype {
            Some(prototype) => Some(prototype.clone()),
            None if self.is_orphan() => Some(match &self.class {
                ObjectClass::FileSystem(object) => object.prototype(&intrinsics.file_system),
                ObjectClass::Transfer(object) => intrinsics.hosts[object.interface()].clone(),
                ObjectClass::CryptoKey(_) => intrinsics.navigator_apis.crypto_key.clone(),
                ObjectClass::Map(_) => intrinsics.map_prototype.clone(),
                ObjectClass::Set(_) => intrinsics.set_prototype.clone(),
                ObjectClass::Date(_) => intrinsics.date_prototype.clone(),
                ObjectClass::RegExp(_) => intrinsics.regexp_prototype.clone(),
                ObjectClass::DataView(_) => intrinsics.data_view_prototype.clone(),
                ObjectClass::Boolean(_) => intrinsics.boolean_prototype.clone(),
                ObjectClass::Number(_) => intrinsics.number_prototype.clone(),
                ObjectClass::String(_) => intrinsics.string_prototype.clone(),
                ObjectClass::BigInt(_) => intrinsics.bigint_prototype.clone(),
                ObjectClass::Promise => intrinsics.promise_prototype.clone(),
                ObjectClass::ImageData => intrinsics.dom.prototype("ImageData"),
                ObjectClass::ImageBitmap(_) => intrinsics.hosts["ImageBitmap"].clone(),
                ObjectClass::Wasm(object) => match object.as_ref() {
                    super::wasm_api::WasmObject::Module { .. } => intrinsics.wasm.module.clone(),
                    super::wasm_api::WasmObject::Memory(_) => intrinsics.wasm.memory.clone(),
                    _ => intrinsics.object_prototype.clone(),
                },
                ObjectClass::TypedArray(kind) => {
                    let index = super::typed::ELEMENT_KINDS
                        .iter()
                        .position(|(candidate, _)| candidate == kind)
                        .unwrap_or(0);
                    intrinsics.typed_prototypes[index].clone()
                }
                _ => intrinsics.object_prototype.clone(),
            }),
            None => None,
        }
    }

    // a host-built object of a class, whose prototype comes from the realm that reads it
    pub(super) fn with_class(class: ObjectClass) -> Self {
        let jit_flags = class_jit_flags(&class) | ORPHAN_FLAGS;
        Self {
            jit_flags,
            class,
            ..Self::new()
        }
    }

    // the prototype link as stored, without the Object.prototype default of host objects
    pub(super) fn explicit_prototype(&self) -> Option<ObjectHandle> {
        self.prototype.clone()
    }

    pub(super) fn set_prototype(&mut self, prototype: Option<ObjectHandle>) {
        self.leave_chains();
        self.prototype = prototype;
        self.jit_flags = class_jit_flags(&self.class);
    }

    fn position(&self, key: &str) -> Option<usize> {
        self.shape.position(key)
    }

    // the object's own shape, made from the shared one the first time it is changed in place
    fn own_shape(&mut self) -> &mut Shape {
        self.leave_chains();
        // a cloned object holds the same own shape until one of the two changes it, and one a
        // cache has noted changes into a copy at a new address, so the cache sees it is not
        // the shape it noted
        if !self.shape.own || Rc::strong_count(&self.shape) > 1 || Rc::weak_count(&self.shape) > 0 {
            self.shape = Rc::new(self.shape.own_copy());
        }
        // compiled code goes by the id alone, so a changed shape gives up the one it had
        self.shape_id = 0;
        let shape = Rc::get_mut(&mut self.shape).expect("an own shape has no other holder");
        shape.id = 0;
        shape
    }

    // gives a prototype's own shape an id, by which compiled code knows it until it changes
    fn name_own_shape(holder: &ObjectHandle) {
        let unnamed = |object: &JsObject| object.shape.own && object.shape_id == 0;
        if !holder.try_borrow().is_ok_and(|object| unnamed(&object)) {
            return;
        }
        let mut object = holder.borrow_mut();
        let mut shape = object.shape.own_copy();
        shape.id = next_shape_id();
        object.set_shape(Rc::new(shape));
    }

    #[inline]
    pub(super) fn slot_position(&self, key: &str) -> Option<usize> {
        self.shape.position(key)
    }

    #[inline(always)]
    pub(super) fn slot_ref(&self, key: &str) -> Option<&Slot> {
        let position = self.position(key)?;
        self.properties.get(position)
    }

    #[inline(always)]
    pub(super) fn slot_ref_with_mask(&self, key: &str, mask: u64) -> Option<&Slot> {
        let position = self.shape.position_with_mask(key, mask)?;
        self.properties.get(position)
    }

    #[inline]
    pub(super) fn property(&self, key: &str) -> Option<PropertyRef<'_>> {
        let position = self.position(key)?;
        let attrs = self.shape.attrs[position];
        Some(PropertyRef {
            slot: &self.properties[position],
            enumerable: (attrs & ATTR_ENUMERABLE) != 0,
            writable: (attrs & ATTR_WRITABLE) != 0,
            configurable: (attrs & ATTR_CONFIGURABLE) != 0,
        })
    }

    pub(super) fn slot_mut(&mut self, key: &str) -> Option<&mut Slot> {
        self.position(key)
            .map(move |position| &mut self.properties.as_mut_slice()[position])
    }

    // defines or replaces a property with exact attributes
    // makes every member but the named ones and symbols enumerable, as a web interface has them
    pub(super) fn expose_members(&mut self, hidden: &[&str]) {
        let exposed = |key: &str, attrs: u8| {
            if is_symbol_key(key) || hidden.contains(&key) {
                attrs
            } else {
                attrs | ATTR_ENUMERABLE
            }
        };
        let shape = &self.shape;
        if (shape.keys.iter().zip(&shape.attrs)).all(|(key, &attrs)| exposed(key, attrs) == attrs) {
            return;
        }
        if shape.own {
            let shape = self.own_shape();
            for (key, attrs) in shape.keys.iter().zip(&mut shape.attrs) {
                *attrs = exposed(key, *attrs);
            }
            shape.recompute_flags();
            return;
        }
        // a shared shape is what lets lookups through a prototype be cached
        let next = (shape.keys.iter().zip(&shape.attrs))
            .fold(Shape::root(), |next, (key, &attrs)| {
                next.with_key_attrs(key, exposed(key, attrs))
            });
        self.set_shape(next);
    }

    pub(super) fn define(&mut self, key: String, property: Property) {
        self.define_key(&key, property);
    }

    // the same with a borrowed key, which a shared shape that already has it never copies
    pub(super) fn define_key(&mut self, key: &str, property: Property) {
        let attrs = property.attrs();
        if let Some(position) = self.position(key) {
            if self.shape.attrs[position] != attrs {
                let shape = self.own_shape();
                shape.attrs[position] = attrs;
                shape.recompute_flags();
            }
            self.properties.as_mut_slice()[position] = property.slot;
            return;
        }
        if self.shape.own || self.properties.len() >= SHARED_KEYS {
            self.own_shape().push_own(Rc::from(key), attrs);
        } else {
            let next = self.shape.with_key_attrs(key, attrs);
            self.set_shape(next);
            let length = self.properties.len();
            if length == self.properties.capacity() {
                // never more than doubling would take, so a shape shared by unlike objects only
                // ever saves room
                let doubled = (length * 2).max(4);
                let wanted = self.shape.longest.get().clamp(length + 1, doubled);
                self.properties.reserve_exact(wanted - length);
            }
        }
        self.properties.push(property.slot);
    }

    // takes on the enumerable properties of a plain object, as a spread does. false, with
    // nothing done, when what the source holds can only be read by running script
    pub(super) fn spread_plain(&mut self, heap: &super::heap::Heap, source: &Self) -> bool {
        let is_data = |slot: &Slot| {
            matches!(slot, Slot::Data(value)
                if !matches!(value, Value::Binding(_) | Value::ConstBinding(_)))
        };
        let from = &source.shape;
        if !matches!(source.class, ObjectClass::Ordinary)
            || source.is_orphan()
            || from.has_integer_key
            || !source.slots().iter().all(is_data)
        {
            return false;
        }
        if self.properties.is_empty()
            && !self.shape.own
            && !from.own
            && from.attrs.iter().all(|&attrs| attrs == ATTR_DATA)
            && !from.keys.iter().any(|key| is_private_key(key))
        {
            self.set_shape(from.clone());
            self.properties
                .reserve_exact_in(heap, source.properties.len());
            for slot in source.slots() {
                self.properties.push(slot.clone());
            }
            return true;
        }
        for ((key, attrs), slot) in from.keys.iter().zip(&from.attrs).zip(source.slots()) {
            if let Slot::Data(value) = slot
                && attrs & ATTR_ENUMERABLE != 0
                && !is_private_key(key)
            {
                self.define_key(key, Property::data(value.clone()));
            }
        }
        true
    }

    // single-lookup accessor merge used by object literals and class definitions
    #[inline]
    pub(super) fn merge_accessor_fast(
        &mut self,
        key: &str,
        getter: Option<Value>,
        setter: Option<Value>,
        enumerable: bool,
    ) -> Result<(), ()> {
        let attrs =
            ATTR_ACCESSOR | ATTR_CONFIGURABLE | if enumerable { ATTR_ENUMERABLE } else { 0 };
        if let Some(position) = self.position(key) {
            let existing_attrs = self.shape.attrs[position];
            if (existing_attrs & ATTR_CONFIGURABLE) == 0 {
                return Err(());
            }
            if existing_attrs != attrs {
                let shape = self.own_shape();
                shape.attrs[position] = attrs;
                shape.recompute_flags();
            }
            let slot = &mut self.properties.as_mut_slice()[position];
            match slot {
                Slot::Accessor(existing) => {
                    if let Some(g) = getter {
                        existing.get = Some(g);
                    }
                    if let Some(s) = setter {
                        existing.set = Some(s);
                    }
                }
                Slot::Data(_) => {
                    *slot = Slot::accessor(getter, setter);
                }
            }
            return Ok(());
        }
        if self.shape.own || self.properties.len() >= SHARED_KEYS {
            self.own_shape().push_own(Rc::from(key), attrs);
        } else {
            let next = self.shape.with_key_attrs(key, attrs);
            self.set_shape(next);
            let length = self.properties.len();
            if length == self.properties.capacity() {
                let doubled = (length * 2).max(4);
                let wanted = self.shape.longest.get().clamp(length + 1, doubled);
                self.properties.reserve_exact(wanted - length);
            }
        }
        self.properties.push(Slot::accessor(getter, setter));
        Ok(())
    }

    // extract an ordinary descriptor object in one pass when its prototype is clean Object.prototype or null
    #[inline]
    pub(super) fn extract_plain_descriptor(
        &self,
        heap: &super::heap::Heap,
    ) -> Option<(Property, [bool; 6])> {
        let mut present = [false; 6];
        let mut enumerable = false;
        let mut configurable = false;
        let mut writable = false;
        let mut data: Option<Value> = None;
        let mut get: Option<Value> = None;
        let mut set: Option<Value> = None;
        for (idx, key) in self.shape.keys.iter().enumerate() {
            let slot_idx = match key.len() {
                3 => match &**key {
                    "get" => 4,
                    "set" => 5,
                    _ => continue,
                },
                5 if &**key == "value" => 2,
                8 if &**key == "writable" => 3,
                10 if &**key == "enumerable" => 0,
                12 if &**key == "configurable" => 1,
                _ => continue,
            };
            let Slot::Data(val) = &self.properties[idx] else {
                return None;
            };
            if matches!(val, Value::Binding(_) | Value::ConstBinding(_)) {
                return None;
            }
            present[slot_idx] = true;
            match slot_idx {
                0 => enumerable = val.truthy(),
                1 => configurable = val.truthy(),
                2 => data = Some(val.clone()),
                3 => writable = val.truthy(),
                4 => get = Some(val.clone()),
                5 => set = Some(val.clone()),
                _ => unreachable!(),
            }
        }
        let is_accessor = present[4] || present[5];
        if is_accessor && (present[2] || present[3]) {
            return None;
        }
        for acc in [&get, &set].into_iter().flatten() {
            if !matches!(acc, Value::Undefined) {
                let callable = match acc {
                    Value::Builtin(_) => true,
                    Value::Object(h) => unsafe { heap.object_ref(h) }.is_some_and(|o| {
                        matches!(
                            o.class,
                            ObjectClass::Function(_)
                                | ObjectClass::Native(_)
                                | ObjectClass::Bound(_)
                        )
                    }),
                    _ => false,
                };
                if !callable {
                    return None;
                }
            }
        }
        let slot = if is_accessor {
            Slot::accessor(
                get.filter(|v| !matches!(v, Value::Undefined)),
                set.filter(|v| !matches!(v, Value::Undefined)),
            )
        } else {
            Slot::Data(data.unwrap_or(Value::Undefined))
        };
        Some((
            Property {
                slot,
                enumerable,
                writable,
                configurable,
            },
            present,
        ))
    }

    // apply a validated descriptor directly on an ordinary non-orphan object
    #[inline]
    pub(super) fn define_descriptor_fast(
        &mut self,
        key: &str,
        mut property: Property,
        present: [bool; 6],
    ) -> Result<(), ()> {
        if let Some(position) = self.position(key) {
            let existing_attrs = self.shape.attrs[position];
            if (existing_attrs & ATTR_CONFIGURABLE) == 0 {
                return Err(());
            }
            if !present[0] {
                property.enumerable = (existing_attrs & ATTR_ENUMERABLE) != 0;
            }
            if !present[1] {
                property.configurable = true;
            }
            let cur_writable = (existing_attrs & ATTR_WRITABLE) != 0;
            match (&self.properties[position], &mut property.slot) {
                (Slot::Data(old), Slot::Data(new)) if !(present[4] || present[5]) => {
                    if !present[2] {
                        *new = old.clone();
                    }
                    if !present[3] {
                        property.writable = cur_writable;
                    }
                }
                (Slot::Accessor(old), Slot::Accessor(new)) => {
                    if !present[4] {
                        new.get = old.get.clone();
                    }
                    if !present[5] {
                        new.set = old.set.clone();
                    }
                }
                (Slot::Accessor(_), Slot::Data(_)) if !(present[2] || present[3]) => {
                    property.slot = self.properties[position].clone();
                }
                _ => {}
            }
            let new_attrs = property.attrs();
            if existing_attrs != new_attrs {
                let shape = self.own_shape();
                shape.attrs[position] = new_attrs;
                shape.recompute_flags();
            }
            self.properties.as_mut_slice()[position] = property.slot;
            return Ok(());
        }
        if !self.extensible {
            return Err(());
        }
        let attrs = property.attrs();
        if self.shape.own || self.properties.len() >= SHARED_KEYS {
            self.own_shape().push_own(Rc::from(key), attrs);
        } else {
            let next = self.shape.with_key_attrs(key, attrs);
            self.set_shape(next);
            let length = self.properties.len();
            if length == self.properties.capacity() {
                let doubled = (length * 2).max(4);
                let wanted = self.shape.longest.get().clamp(length + 1, doubled);
                self.properties.reserve_exact(wanted - length);
            }
        }
        self.properties.push(property.slot);
        Ok(())
    }

    // the data value of an own property; accessors read as absent for host code
    pub(super) fn get(&self, key: &str) -> Option<&Value> {
        let position = self.position(key)?;
        self.properties[position].value()
    }

    pub(super) fn contains_key(&self, key: &str) -> bool {
        self.position(key).is_some()
    }

    // sets a data value, keeping the attributes of an existing property
    pub(super) fn insert(&mut self, key: String, value: Value) -> Option<Value> {
        if let Some(position) = self.position(&key) {
            if (self.shape.attrs[position] & ATTR_ACCESSOR) != 0 {
                let shape = self.own_shape();
                shape.attrs[position] &= !ATTR_ACCESSOR;
            }
            let slot = &mut self.properties.as_mut_slice()[position];
            let previous = slot.value().cloned();
            *slot = Slot::Data(value);
            return previous;
        }
        self.define(key, Property::data(value));
        None
    }

    pub(super) fn remove(&mut self, key: &str) -> Option<Value> {
        let position = self.position(key)?;
        let slot = self.properties.remove(position);
        self.own_shape().remove_own(position);
        slot.value().cloned()
    }

    fn build_string_jsstr_keys(&self, enumerable_only: bool) -> Vec<super::jsstr::JsStr> {
        if enumerable_only && !self.shape.has_enumerable {
            return Vec::new();
        }
        if !self.shape.has_integer_key {
            let mut out = Vec::with_capacity(self.shape.keys.len());
            if enumerable_only {
                for (key, &attrs) in self.shape.keys.iter().zip(&self.shape.attrs) {
                    if (attrs & ATTR_ENUMERABLE) != 0 && !is_private_key(key) && !is_symbol_key(key)
                    {
                        out.push(super::jsstr::JsStr::new(key));
                    }
                }
            } else {
                for key in &self.shape.keys {
                    if !is_private_key(key) && !is_symbol_key(key) {
                        out.push(super::jsstr::JsStr::new(key));
                    }
                }
            }
            return out;
        }
        let mut integers: Vec<(u32, &str)> = Vec::new();
        let mut strings: Vec<&str> = Vec::new();
        for (key, &attrs) in self.shape.keys.iter().zip(&self.shape.attrs) {
            if enumerable_only && (attrs & ATTR_ENUMERABLE) == 0 {
                continue;
            }
            if is_private_key(key) || is_symbol_key(key) {
                continue;
            }
            match array_index(key) {
                Some(index) => integers.push((index, key)),
                None => strings.push(key),
            }
        }
        integers.sort_unstable_by_key(|(index, _)| *index);
        let mut out = Vec::with_capacity(integers.len() + strings.len());
        for (_, key) in integers {
            out.push(super::jsstr::JsStr::new(key));
        }
        for key in strings {
            out.push(super::jsstr::JsStr::new(key));
        }
        out
    }

    // own non-symbol non-private string keys as Values in spec order, cached on shared shapes
    pub(super) fn own_string_key_values(&self) -> Vec<Value> {
        if !self.shape.own {
            let cached = self
                .shape
                .string_keys_cache
                .get_or_init(|| self.build_string_jsstr_keys(false).into_boxed_slice());
            return cached
                .iter()
                .map(|key| Value::String(key.clone()))
                .collect();
        }
        self.build_string_jsstr_keys(false)
            .into_iter()
            .map(Value::String)
            .collect()
    }

    // own enumerable string keys as Values in spec order, cached on shared shapes
    pub(super) fn own_enumerable_string_key_values(&self) -> Vec<Value> {
        if !self.shape.has_enumerable {
            return Vec::new();
        }
        if !self.shape.own {
            let cached = self
                .shape
                .enum_keys_cache
                .get_or_init(|| Rc::from(self.build_string_jsstr_keys(true)));
            return cached
                .iter()
                .map(|key| Value::String(key.clone()))
                .collect();
        }
        self.build_string_jsstr_keys(true)
            .into_iter()
            .map(Value::String)
            .collect()
    }

    // own enumerable string keys as JsStrs in spec order, cached on shared shapes
    pub(super) fn own_enumerable_jsstr_rc(&self) -> Rc<[super::jsstr::JsStr]> {
        if !self.shape.has_enumerable {
            return Rc::from([]);
        }
        if !self.shape.own {
            return self
                .shape
                .enum_keys_cache
                .get_or_init(|| Rc::from(self.build_string_jsstr_keys(true)))
                .clone();
        }
        Rc::from(self.build_string_jsstr_keys(true))
    }

    // own property keys in spec order: integer keys ascending, then strings in insertion order
    pub(super) fn ordered_keys(&self) -> Vec<String> {
        if !self.shape.has_integer_key {
            return self.shape.keys.iter().map(|key| key.to_string()).collect();
        }
        let mut integers = Vec::new();
        let mut strings = Vec::new();
        for key in &self.shape.keys {
            match array_index(key) {
                Some(index) => integers.push((index, key.to_string())),
                None => strings.push(key.to_string()),
            }
        }
        integers.sort_unstable_by_key(|(index, _)| *index);
        integers
            .into_iter()
            .map(|(_, key)| key)
            .chain(strings)
            .collect()
    }

    pub(super) fn has_enumerable(&self) -> bool {
        self.shape.has_enumerable
    }

    // collects own enumerable keys in spec order directly from shape without re-looking up positions
    pub(super) fn collect_enumerable_keys(&self, include_symbols: bool, out: &mut Vec<String>) {
        if !include_symbols && !self.shape.has_enumerable {
            return;
        }
        if !self.shape.has_integer_key {
            for (key, &attrs) in self.shape.keys.iter().zip(&self.shape.attrs) {
                if (attrs & ATTR_ENUMERABLE) == 0 || is_private_key(key) {
                    continue;
                }
                if !include_symbols && is_symbol_key(key) {
                    continue;
                }
                out.push(key.to_string());
            }
            return;
        }
        let mut integers = Vec::new();
        let mut strings = Vec::new();
        for (key, &attrs) in self.shape.keys.iter().zip(&self.shape.attrs) {
            if (attrs & ATTR_ENUMERABLE) == 0 || is_private_key(key) {
                continue;
            }
            if !include_symbols && is_symbol_key(key) {
                continue;
            }
            match array_index(key) {
                Some(index) => integers.push((index, key.to_string())),
                None => strings.push(key.to_string()),
            }
        }
        integers.sort_unstable_by_key(|(index, _)| *index);
        out.extend(integers.into_iter().map(|(_, key)| key));
        out.extend(strings);
    }

    // visits own non-symbol non-private keys with their enumerable bit in spec order
    pub(super) fn visit_for_in_keys(&self, mut visit: impl FnMut(&str, bool)) {
        if !self.shape.has_integer_key {
            for (key, &attrs) in self.shape.keys.iter().zip(&self.shape.attrs) {
                if is_symbol_key(key) || is_private_key(key) {
                    continue;
                }
                visit(key, (attrs & ATTR_ENUMERABLE) != 0);
            }
            return;
        }
        let mut integers = Vec::new();
        let mut strings = Vec::new();
        for (key, &attrs) in self.shape.keys.iter().zip(&self.shape.attrs) {
            if is_symbol_key(key) || is_private_key(key) {
                continue;
            }
            let enumerable = (attrs & ATTR_ENUMERABLE) != 0;
            match array_index(key) {
                Some(index) => integers.push((index, &**key, enumerable)),
                None => strings.push((&**key, enumerable)),
            }
        }
        integers.sort_unstable_by_key(|(index, _, _)| *index);
        for (_, key, enumerable) in integers {
            visit(key, enumerable);
        }
        for (key, enumerable) in strings {
            visit(key, enumerable);
        }
    }

    // enumerable own data properties in spec order, which most host code reads
    pub(super) fn iter(&self) -> impl Iterator<Item = (String, Value)> + '_ {
        self.ordered_keys().into_iter().filter_map(move |key| {
            let property = self.property(&key)?;
            if !property.enumerable || is_symbol_key(&key) {
                return None;
            }
            let value = property.value()?.clone();
            Some((key, value))
        })
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = String> + '_ {
        self.iter().map(|(key, _)| key)
    }

    // the own slots in insertion order, without their keys
    pub(super) fn slots(&self) -> &[Slot] {
        &self.properties
    }

    // the property named by an index where it stands at that place among all of them, as in an
    // arguments object
    #[inline]
    pub(super) fn slot_in_place(&self, index: usize, key: &str) -> Option<&Slot> {
        (**self.shape.keys.get(index)? == *key).then(|| &self.properties[index])
    }

    // what an arguments object still lists as the call made it, when no parameter shares it
    pub(super) fn listed_arguments(&self) -> Option<&[Slot]> {
        if !matches!(self.class, ObjectClass::Arguments(None)) {
            return None;
        }
        let count = self.shape.position("length")?;
        let whole = matches!(self.properties.get(count), Some(Slot::Data(Value::Number(length))) if *length == count as f64);
        let listed = self.properties.get(..count)?;
        (whole
            && listed.iter().all(|slot| matches!(slot, Slot::Data(_)))
            && self.shape.keys[..count]
                .iter()
                .enumerate()
                .all(|(index, key)| array_index(key) == Some(index as u32)))
        .then_some(listed)
    }

    pub(super) fn attrs(&self) -> &[u8] {
        &self.shape.attrs
    }

    // the prototype set on the object itself, which the cycle collector follows
    pub(super) fn own_prototype(&self) -> Option<&ObjectHandle> {
        self.prototype.as_ref()
    }

    pub(super) fn disable_ic(&mut self) {
        let _ = self.own_shape();
    }

    pub(super) fn freeze(&mut self, writable: bool) {
        if !writable && let ObjectClass::Arguments(Some(mapped)) = &mut self.class {
            let synced: Vec<(usize, Value)> = {
                let scope = mapped.scope.borrow();
                mapped
                    .slots
                    .iter_mut()
                    .enumerate()
                    .filter_map(|(idx, entry)| {
                        let slot = entry.take()?;
                        Some((idx, scope.slots[slot as usize].clone()))
                    })
                    .collect()
            };
            for (idx, value) in synced {
                if let Some(Slot::Data(slot)) = self.slot_mut(&idx.to_string()) {
                    *slot = value;
                }
            }
        }
        self.extensible = false;
        if !self.shape.attrs.is_empty() {
            let shape = self.own_shape();
            for attr in &mut shape.attrs {
                *attr &= !ATTR_CONFIGURABLE;
                if !writable && (*attr & ATTR_ACCESSOR) == 0 {
                    *attr &= !ATTR_WRITABLE;
                }
            }
        }
    }

    pub(super) fn is_callable(&self) -> bool {
        match &self.class {
            ObjectClass::Function(_) | ObjectClass::Bound(_) | ObjectClass::Native(_) => true,
            ObjectClass::Proxy(proxy) => proxy.callable,
            _ => false,
        }
    }
}

// symbol-keyed properties share the string key space under a prefix no source string uses
pub(super) const SYMBOL_PREFIX: &str = symbol_key!();

pub(super) fn is_symbol_key(key: &str) -> bool {
    key.starts_with(SYMBOL_PREFIX)
}

// private names and engine-internal slots share another prefix and are never enumerated
pub(super) const PRIVATE_PREFIX: &str = "\u{10ffff}#";

pub(super) fn is_private_key(key: &str) -> bool {
    key.starts_with(PRIVATE_PREFIX)
}

#[inline]
pub(super) fn new_object(object: JsObject) -> ObjectHandle {
    super::heap::alloc_object(object)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assign_copies_plain_objects_of_any_size_and_minds_what_setters_do() {
        let document = crate::dom::Document::parse("<p id='out'></p>").unwrap();
        let document = Rc::new(RefCell::new(document));
        let mut runtime = super::super::ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const seen = [], mark = Symbol("mark");
                const big = {};
                for (let i = 0; i < 30; i++) big["k" + i] = i;
                big[mark] = "symbol"; big.last = "last";
                Object.defineProperty(big, "hidden", { value: 1 });
                const copy = Object.assign({ k3: "old", first: 1 }, big);
                seen.push(Object.keys(copy).length, copy.k3, copy.k29, copy[mark], "hidden" in copy, Object.keys(copy).slice(0, 3));
                class Shape { constructor() { this.x = 1; } get y() { return this.held; } set y(v) { this.held = v; delete big.k1; big.k2 = "changed"; } }
                Shape.prototype.z = "inherited";
                const instance = Object.assign(new Shape, { x: 2, z: 3 }, { y: 4 });
                seen.push(instance.x, instance.held, Object.keys(instance), Shape.prototype.z);
                const order = {};
                Object.defineProperty(order, "k0", { set(v) { big.k5 = "late"; delete big.k6; }, configurable: true });
                Object.assign(order, big);
                seen.push(order.k5, "k6" in order, order.k7, order.last);
                try { Object.assign(Object.freeze({ a: 1 }), { a: 2 }); } catch (error) { seen.push(error.name); }
                Object.assign(big, big); seen.push(big.k5);
                const proto = Object.assign({}, JSON.parse('{"a":1,"b":2,"c":3,"d":4,"e":5,"f":6,"g":7,"h":8,"__proto__":{"i":9}}'));
                seen.push(proto.i, Object.keys(proto).length);
                document.getElementById("out").textContent = seen.join("|");
                "#,
            )
            .unwrap();
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some(
                "32|3|29|symbol|false|k3,first,k0|2|4|x,z,held|inherited|late|false|7|last|TypeError|late|9|8"
            )
        );
    }

    #[test]
    fn deleted_keys_leave_the_others_where_a_search_finds_them() {
        let mut object = JsObject::new();
        let mut kept: Vec<String> = (0..400).map(|i| format!("key {i}")).collect();
        for (place, key) in kept.iter().enumerate() {
            object.insert(key.clone(), Value::Number(place as f64));
        }
        // a walk over all places, front, middle and end, in no order of theirs
        let mut place = 7;
        while kept.len() > 1 {
            place = (place * 31 + 11) % kept.len();
            let key = kept.remove(place);
            assert!(object.remove(&key).is_some());
            assert!(object.get(&key).is_none(), "{key} is still found");
            if kept.len().is_multiple_of(37) {
                object.insert(key.clone(), Value::Number(-1.0));
                kept.push(key);
                let last = kept.len() - 1;
                object.remove(&kept.remove(last));
            }
            for (at, key) in kept.iter().enumerate() {
                assert_eq!(object.slot_position(key), Some(at), "{key}");
            }
        }
        assert_eq!(object.keys().collect::<Vec<_>>(), kept);
    }

    #[test]
    fn properties_keep_insertion_order_with_integer_keys_first() {
        let mut object = JsObject::new();
        for key in ["b", "2", "a", "1", "10", "01"] {
            object.insert(key.to_string(), Value::Number(0.0));
        }
        assert_eq!(object.ordered_keys(), ["1", "2", "10", "b", "a", "01"]);
        object.remove("a");
        assert_eq!(
            object.keys().collect::<Vec<_>>(),
            ["1", "2", "10", "b", "01"]
        );
    }

    #[test]
    fn an_object_and_a_property_stay_small_enough_for_heaps_of_them() {
        assert!(std::mem::size_of::<JsObject>() <= 80);
        assert_eq!(std::mem::size_of::<Slot>(), 16);
        assert!(std::mem::size_of::<Property>() <= 32);
        assert!(std::mem::size_of::<Value>() <= 24);
    }

    #[test]
    fn an_object_made_like_others_takes_room_for_exactly_their_keys() {
        let made = || {
            let mut object = JsObject::new();
            for key in [
                "fn",
                "state",
                "updatedAt",
                "owned",
                "sources",
                "sourceSlots",
            ] {
                object.insert(key.to_string(), Value::Null);
            }
            for key in ["cleanups", "value", "owner", "context", "pure"] {
                object.insert(key.to_string(), Value::Null);
            }
            object
        };
        let _first = made();
        let second = made();
        assert_eq!(second.properties.capacity(), 11);
        let mut small = JsObject::new();
        small.insert("fn".to_string(), Value::Null);
        assert!(small.properties.capacity() <= 4);
    }

    #[test]
    fn objects_given_the_same_keys_in_the_same_order_share_one_shape() {
        let made = || {
            let mut object = JsObject::new();
            for key in ["fn", "state", "value"] {
                object.insert(key.to_string(), Value::Null);
            }
            object
        };
        let (first, second) = (made(), made());
        assert!(Rc::ptr_eq(&first.shape, &second.shape));
        let mut third = made();
        third.remove("state");
        assert!(!Rc::ptr_eq(&first.shape, &third.shape));
        assert_eq!(third.ordered_keys(), ["fn", "value"]);
        assert_eq!(first.ordered_keys(), ["fn", "state", "value"]);
    }

    #[test]
    fn large_objects_switch_to_an_index_and_stay_consistent() {
        let mut object = JsObject::new();
        for index in 0..40 {
            object.insert(format!("key{index}"), Value::Number(index as f64));
        }
        object.remove("key3");
        assert!(object.get("key3").is_none());
        assert!(matches!(object.get("key39"), Some(Value::Number(value)) if *value == 39.0));
        object.define("hidden".to_string(), Property::hidden(Value::Null));
        assert!(object.contains_key("hidden"));
        assert_eq!(object.keys().count(), 39);
    }
}

#[cfg(test)]
#[test]
fn an_object_fits_the_allocator_class_below_its_old_one() {
    assert_eq!(std::mem::size_of::<ObjectClass>(), 16);
    assert_eq!(std::mem::size_of::<JsObject>(), 56);
}
