use crate::encoding::Encoding;
use crate::hashing::{HashMap, HashSet};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::fmt;
use std::rc::{Rc, Weak};

mod tokens;
mod tree;

pub(crate) use tree::is_mixed_case_name;
use tree::{Parsed, Source, TreeBuilder};

// a node in one document arena, packed as (index << 32) | generation so equality, hashing and
// ordering match (index, generation) in one u64
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(u64);

impl fmt::Debug for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeId")
            .field("index", &(self.0 >> 32))
            .field("generation", &(self.0 as u32))
            .finish()
    }
}

impl NodeId {
    #[inline]
    const fn new(index: u32, generation: u32) -> Self {
        Self(((index as u64) << 32) | (generation as u64))
    }

    #[inline]
    pub fn raw(self) -> u64 {
        ((self.0 as u32 as u64) << 32) | (self.0 >> 32)
    }

    #[inline]
    pub fn from_raw(raw: u64) -> Self {
        Self::new(raw as u32, (raw >> 32) as u32)
    }

    #[inline]
    pub(crate) fn index(self) -> usize {
        (self.0 >> 32) as usize
    }

    #[inline]
    pub(crate) fn generation(self) -> u32 {
        self.0 as u32
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Namespace {
    #[default]
    Html,
    Svg,
    MathMl,
}

impl Namespace {
    pub fn uri(self) -> &'static str {
        match self {
            Self::Html => "http://www.w3.org/1999/xhtml",
            Self::Svg => "http://www.w3.org/2000/svg",
            Self::MathMl => "http://www.w3.org/1998/Math/MathML",
        }
    }

    pub fn from_uri(uri: &str) -> Option<Self> {
        [Self::Html, Self::Svg, Self::MathMl]
            .into_iter()
            .find(|namespace| namespace.uri() == uri)
    }
}

fn is_sheet_element(name: &str) -> bool {
    matches!(name, "style" | "link")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Element {
    pub name: String,
    pub namespace: Namespace,
    pub attrs: Attributes,
}

#[inline]
fn bloom_bits(salt: u64, token: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ salt;
    for &byte in token.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (1_u64 << (hash & 63)) | (1_u64 << ((hash >> 6) & 63))
}

#[inline]
pub(crate) fn class_bloom_mask(class: &str) -> u64 {
    bloom_bits(0x9e37_79b9_7f4a_7c15, class)
}

#[inline]
pub(crate) const fn attr_bloom_mask(name: &str) -> u64 {
    let bytes = name.as_bytes();
    let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ 0xd6e8_feb8_6659_fd93;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i].to_ascii_lowercase() as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    (1_u64 << (hash & 63)) | (1_u64 << ((hash >> 6) & 63))
}

const CLASS_ATTR_BLOOM: u64 = attr_bloom_mask("class");
const ID_ATTR_BLOOM: u64 = attr_bloom_mask("id");
const STYLE_ATTR_BLOOM: u64 = attr_bloom_mask("style");
const DIR_ATTR_BLOOM: u64 = attr_bloom_mask("dir");

// cached byte ranges of whitespace-separated tokens inside the "class" attribute value
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ClassSpans {
    #[default]
    Empty,
    One(u32, u32),
    Many(Box<[(u32, u32)]>),
}

pub struct Classes<'a> {
    raw: &'a str,
    spans: ClassesInner<'a>,
}

enum ClassesInner<'a> {
    Empty,
    One(Option<(u32, u32)>),
    Many(std::slice::Iter<'a, (u32, u32)>),
}

impl<'a> Iterator for Classes<'a> {
    type Item = &'a str;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let (start, end) = match &mut self.spans {
            ClassesInner::Empty => return None,
            ClassesInner::One(slot) => slot.take()?,
            ClassesInner::Many(iter) => *iter.next()?,
        };
        Some(&self.raw[start as usize..end as usize])
    }
}

// an element's attributes in the order they were set, the order markup, attribute lists and
// serialization show them in
#[derive(Clone, Debug, Default, Eq)]
pub struct Attributes {
    entries: Vec<(String, String)>,
    // 1-based positions of "class" and "id" in entries so selector matching avoids linear scans
    class_index: Option<std::num::NonZeroU32>,
    id_index: Option<std::num::NonZeroU32>,
    class_bloom: u64,
    attr_bloom: u64,
    class_spans: ClassSpans,
}

impl Attributes {
    pub fn new() -> Self {
        Self::default()
    }

    fn rebuild_class_cache(&mut self, index: usize) {
        self.class_index = std::num::NonZeroU32::new((index + 1) as u32);
        let raw = self.entries[index].1.as_str();
        let bytes = raw.as_bytes();
        if bytes.is_empty() {
            self.class_bloom = 0;
            self.class_spans = ClassSpans::Empty;
            return;
        }
        if !bytes.iter().any(u8::is_ascii_whitespace) {
            self.class_bloom = class_bloom_mask(raw);
            self.class_spans = ClassSpans::One(0, bytes.len() as u32);
            return;
        }
        let mut cursor = 0usize;
        let mut bloom = 0u64;
        let mut first: Option<(u32, u32)> = None;
        let mut many: Option<Vec<(u32, u32)>> = None;
        while cursor < bytes.len() {
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            let start = cursor;
            while cursor < bytes.len() && !bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if start < cursor {
                let token = &raw[start..cursor];
                bloom |= class_bloom_mask(token);
                let span = (start as u32, cursor as u32);
                if let Some(list) = &mut many {
                    list.push(span);
                } else if let Some(prev) = first {
                    many = Some(vec![prev, span]);
                } else {
                    first = Some(span);
                }
            }
        }
        self.class_bloom = bloom;
        self.class_spans = match (many, first) {
            (Some(list), _) => ClassSpans::Many(list.into_boxed_slice()),
            (None, Some((start, end))) => ClassSpans::One(start, end),
            (None, None) => ClassSpans::Empty,
        };
    }

    #[inline]
    fn id_value(&self) -> Option<&str> {
        let index = self.id_index?.get() as usize - 1;
        Some(self.entries[index].1.as_str())
    }

    #[inline]
    fn classes(&self) -> Classes<'_> {
        let Some(index) = self.class_index else {
            return Classes {
                raw: "",
                spans: ClassesInner::Empty,
            };
        };
        let raw = self.entries[index.get() as usize - 1].1.as_str();
        let spans = match &self.class_spans {
            ClassSpans::Empty => ClassesInner::Empty,
            ClassSpans::One(start, end) => ClassesInner::One(Some((*start, *end))),
            ClassSpans::Many(list) => ClassesInner::Many(list.iter()),
        };
        Classes { raw, spans }
    }

    #[inline]
    fn contains_class_token(&self, class: &str) -> bool {
        let Some(index) = self.class_index else {
            return false;
        };
        let raw = self.entries[index.get() as usize - 1].1.as_str();
        match &self.class_spans {
            ClassSpans::Empty => false,
            ClassSpans::One(start, end) => &raw[*start as usize..*end as usize] == class,
            ClassSpans::Many(list) => list
                .iter()
                .any(|&(start, end)| &raw[start as usize..end as usize] == class),
        }
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn get(&self, name: &str) -> Option<&String> {
        if name == "class" {
            return self
                .class_index
                .map(|i| &self.entries[i.get() as usize - 1].1);
        }
        if name == "id" {
            return self.id_index.map(|i| &self.entries[i.get() as usize - 1].1);
        }
        if (self.attr_bloom & attr_bloom_mask(name)) == 0 {
            return None;
        }
        self.entries
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }

    #[inline]
    pub fn contains_key(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    // changes a value where it stands, or adds the attribute last
    pub fn insert(&mut self, name: String, value: String) -> Option<String> {
        let is_class = name == "class";
        let is_id = !is_class && name == "id";
        let mut mask = if is_class {
            CLASS_ATTR_BLOOM
        } else if is_id {
            ID_ATTR_BLOOM
        } else {
            0u64
        };
        let existing = if self.entries.is_empty() {
            None
        } else if is_class {
            self.class_index.map(|i| i.get() as usize - 1)
        } else if is_id {
            self.id_index.map(|i| i.get() as usize - 1)
        } else {
            mask = attr_bloom_mask(&name);
            if (self.attr_bloom & mask) == 0 {
                None
            } else {
                self.entries.iter().position(|(key, _)| *key == name)
            }
        };
        let (index, replaced) = match existing {
            Some(index) => (
                index,
                Some(std::mem::replace(&mut self.entries[index].1, value)),
            ),
            None => {
                if mask == 0 {
                    mask = attr_bloom_mask(&name);
                }
                self.attr_bloom |= mask;
                let index = self.entries.len();
                self.entries.push((name, value));
                (index, None)
            }
        };
        if is_class {
            self.rebuild_class_cache(index);
        } else if is_id {
            self.id_index = std::num::NonZeroU32::new((index + 1) as u32);
        }
        replaced
    }

    // like insert, but borrows name to avoid allocating when updating an existing attribute
    pub(crate) fn insert_str(&mut self, name: &str, value: String) -> Option<String> {
        let is_class = name == "class";
        let is_id = !is_class && name == "id";
        let mut mask = if is_class {
            CLASS_ATTR_BLOOM
        } else if is_id {
            ID_ATTR_BLOOM
        } else {
            0u64
        };
        let existing = if self.entries.is_empty() {
            None
        } else if is_class {
            self.class_index.map(|i| i.get() as usize - 1)
        } else if is_id {
            self.id_index.map(|i| i.get() as usize - 1)
        } else {
            mask = attr_bloom_mask(name);
            if (self.attr_bloom & mask) == 0 {
                None
            } else {
                self.entries.iter().position(|(key, _)| key == name)
            }
        };
        let (index, replaced) = match existing {
            Some(index) => (
                index,
                Some(std::mem::replace(&mut self.entries[index].1, value)),
            ),
            None => {
                if mask == 0 {
                    mask = attr_bloom_mask(name);
                }
                self.attr_bloom |= mask;
                let index = self.entries.len();
                self.entries.push((name.to_string(), value));
                (index, None)
            }
        };
        if is_class {
            self.rebuild_class_cache(index);
        } else if is_id {
            self.id_index = std::num::NonZeroU32::new((index + 1) as u32);
        }
        replaced
    }

    // keeps a value already set, as a repeated attribute in markup is dropped
    pub fn insert_missing(&mut self, name: String, value: String) {
        if !self.contains_key(&name) {
            self.insert_new(name, value);
        }
    }

    pub(crate) fn insert_new(&mut self, name: String, value: String) {
        debug_assert!(!self.contains_key(&name));
        let is_class = name == "class";
        let is_id = !is_class && name == "id";
        let mask = if is_class {
            CLASS_ATTR_BLOOM
        } else if is_id {
            ID_ATTR_BLOOM
        } else {
            attr_bloom_mask(&name)
        };
        self.attr_bloom |= mask;
        let index = self.entries.len();
        self.entries.push((name, value));
        if is_class {
            self.rebuild_class_cache(index);
        } else if is_id {
            self.id_index = std::num::NonZeroU32::new((index + 1) as u32);
        }
    }

    // updates or inserts in one lookup; returns None when the value already matches
    pub(crate) fn set_if_changed(
        &mut self,
        name: &str,
        value: String,
    ) -> Option<(Option<String>, usize)> {
        let is_class = name == "class";
        let is_id = !is_class && name == "id";
        let mut mask = if is_class {
            CLASS_ATTR_BLOOM
        } else if is_id {
            ID_ATTR_BLOOM
        } else {
            0u64
        };
        let existing = if self.entries.is_empty() {
            None
        } else if is_class {
            self.class_index.map(|i| i.get() as usize - 1)
        } else if is_id {
            self.id_index.map(|i| i.get() as usize - 1)
        } else {
            mask = attr_bloom_mask(name);
            if (self.attr_bloom & mask) == 0 {
                None
            } else {
                self.entries.iter().position(|(key, _)| key == name)
            }
        };
        let (index, replaced) = match existing {
            Some(index) => {
                if self.entries[index].1 == value {
                    return None;
                }
                (
                    index,
                    Some(std::mem::replace(&mut self.entries[index].1, value)),
                )
            }
            None => {
                if mask == 0 {
                    mask = attr_bloom_mask(name);
                }
                self.attr_bloom |= mask;
                let index = self.entries.len();
                self.entries.push((name.to_string(), value));
                (index, None)
            }
        };
        if is_class {
            self.rebuild_class_cache(index);
        } else if is_id {
            self.id_index = std::num::NonZeroU32::new((index + 1) as u32);
        }
        Some((replaced, index))
    }

    pub fn remove(&mut self, name: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        let index = if name == "class" {
            self.class_index?.get() as usize - 1
        } else if name == "id" {
            self.id_index?.get() as usize - 1
        } else {
            if (self.attr_bloom & attr_bloom_mask(name)) == 0 {
                return None;
            }
            self.entries.iter().position(|(key, _)| key == name)?
        };
        let removed = self.entries.remove(index).1;
        let mut bloom = 0u64;
        for (key, _) in &self.entries {
            bloom |= attr_bloom_mask(key);
        }
        self.attr_bloom = bloom;
        if name == "class" {
            self.class_index = None;
            self.class_bloom = 0;
            self.class_spans = ClassSpans::Empty;
        } else if let Some(ci) = self.class_index {
            let pos = ci.get() as usize - 1;
            if pos > index {
                self.class_index = std::num::NonZeroU32::new(pos as u32);
            }
        }
        if name == "id" {
            self.id_index = None;
        } else if let Some(ii) = self.id_index {
            let pos = ii.get() as usize - 1;
            if pos > index {
                self.id_index = std::num::NonZeroU32::new(pos as u32);
            }
        }
        Some(removed)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &String)> {
        self.entries.iter().map(|(key, value)| (key, value))
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.entries.iter().map(|(key, _)| key)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

// two elements' attributes are the same whatever order they were set in
impl PartialEq for Attributes {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .iter()
                .all(|(name, value)| other.get(name) == Some(value))
    }
}

impl<'a> IntoIterator for &'a Attributes {
    type Item = (&'a String, &'a String);
    type IntoIter = std::iter::Map<
        std::slice::Iter<'a, (String, String)>,
        fn(&'a (String, String)) -> (&'a String, &'a String),
    >;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter().map(|(key, value)| (key, value))
    }
}

impl IntoIterator for Attributes {
    type Item = (String, String);
    type IntoIter = std::vec::IntoIter<(String, String)>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

impl FromIterator<(String, String)> for Attributes {
    fn from_iter<I: IntoIterator<Item = (String, String)>>(entries: I) -> Self {
        let mut attributes = Self::new();
        for (name, value) in entries {
            attributes.insert(name, value);
        }
        attributes
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Document,
    Doctype(Doctype),
    Element(Element),
    Text(String),
    Comment(String),
    Fragment,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Doctype {
    pub name: String,
    pub public: String,
    pub system: String,
}

impl Doctype {
    pub(crate) fn markup(&self) -> String {
        let mut text = format!("<!DOCTYPE {}", self.name);
        if !self.public.is_empty() {
            text.push_str(&format!(" PUBLIC \"{}\"", self.public));
        } else if !self.system.is_empty() {
            text.push_str(" SYSTEM");
        }
        if !self.system.is_empty() {
            text.push_str(&format!(" \"{}\"", self.system));
        }
        text.push('>');
        text
    }
}

#[derive(Clone, Debug)]
pub struct NodeData {
    pub kind: NodeKind,
    parent: Option<NodeId>,
    children: Vec<NodeId>,
    // the document's change stamp when the node itself was last written, and when it or
    // anything beneath it was
    written: u64,
    written_within: u64,
    // when a write to it last changed what selectors read of everything below it, as putting it
    // into the tree does
    placed: u64,
    // when it was made or last given a parent
    came: u64,
    // when a write to it last changed something that a layout reads for itself, and not by the
    // styles alone
    laid_out: u64,
    // when nothing but its list of children last was
    relisted: u64,
    // when an attribute that matters to selectors alone last was
    attributed: u64,
    // whether it hosts a shadow tree
    hosts: bool,
    // for a host, when a child outside its shadow tree or anything beneath one last was
    slotted: u64,
    // one past the change stamp at which nothing in the subtree was found to order text
    // from right to left
    plain: std::cell::Cell<u64>,
    // whether dir=auto was last found to order its text from right to left, once that was asked
    auto_rtl: Option<bool>,
}

#[derive(Default)]
pub(crate) struct Written {
    // reaches everything below each
    pub(crate) nodes: Vec<NodeId>,
    // the elements that only gained or lost children, and kept some: those are not reached but
    // by sibling selectors, and the new ones are among the nodes
    pub(crate) relisted: Vec<NodeId>,
    // the elements with a changed attribute that nothing but a selector reads
    pub(crate) attributed: Vec<NodeId>,
}

impl Written {
    pub(crate) fn is_empty(&self) -> bool {
        self.all().next().is_none()
    }

    pub(crate) fn all(&self) -> impl Iterator<Item = NodeId> + '_ {
        let apart = self.relisted.iter().chain(&self.attributed);
        self.nodes.iter().chain(apart).copied()
    }
}

// a child that came into the list of a parent or went from it
#[derive(Clone, Copy, Debug)]
pub(crate) struct ChildMove {
    stamp: u64,
    pub(crate) parent: NodeId,
    pub(crate) child: NodeId,
    pub(crate) index: usize,
    pub(crate) came: bool,
    // of an element, which may be gone for good since
    pub(crate) kind: Option<ElementKind>,
}

// two elements of one kind have the same name, as :first-of-type and the like compare it
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ElementKind(u64, Namespace);

impl ElementKind {
    pub(crate) fn of(element: &Element) -> Self {
        use std::hash::Hasher;
        let mut hasher = crate::hashing::Fast::default();
        hasher.write(element.name.as_bytes());
        Self(hasher.finish(), element.namespace)
    }
}

// what of a node was written
#[derive(Clone, Copy)]
enum Part {
    Whole,
    Children,
    // the same where everything in the node lays out by which children it has
    ChildrenLaidOut,
    Attribute,
    // one that more than selectors read, which changes the rules of no element below but by
    // the selectors that name it
    OwnAttribute,
    // the same where a layout reads it by the styles alone
    StyleAttribute,
}

// where writes since a stamp can have changed which rules apply
#[derive(Default)]
pub(crate) struct Replaced {
    // the outermost nodes that everything below was written with
    pub(crate) placed: Vec<NodeId>,
    // those an attribute of was written that more than selectors read
    pub(crate) own: Vec<NodeId>,
    pub(crate) relisted: Vec<NodeId>,
}

#[derive(Debug)]
struct Slot {
    generation: u32,
    sibling_index: std::cell::Cell<u32>,
    node: Option<NodeData>,
}

impl Clone for Slot {
    fn clone(&self) -> Self {
        Self {
            generation: self.generation,
            sibling_index: std::cell::Cell::default(),
            node: self.node.clone(),
        }
    }
}

// a boundary point: a node and an offset into its children, or into the UTF-16 units of
// its data for text and comments
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Boundary {
    pub node: NodeId,
    pub offset: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveRange {
    pub start: Boundary,
    pub end: Boundary,
}

impl LiveRange {
    pub fn collapsed(at: Boundary) -> Self {
        Self { start: at, end: at }
    }
}

pub type SharedRange = Rc<RefCell<LiveRange>>;

// where a NodeIterator is: before or after a node under its root
#[derive(Clone, Copy, Debug)]
pub(crate) struct LiveSpot {
    pub(crate) root: NodeId,
    pub(crate) node: NodeId,
    pub(crate) before: bool,
}

// one change to the tree as a MutationObserver sees it
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mutation {
    ChildList {
        added: Vec<NodeId>,
        removed: Vec<NodeId>,
        previous: Option<NodeId>,
        next: Option<NodeId>,
    },
    Attribute {
        name: String,
        old: Option<String>,
    },
    CharacterData {
        old: String,
    },
}

// a mutation with its target and the target's ancestors when it happened, which subtree
// observers match against
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MutationEntry {
    pub target: NodeId,
    pub ancestors: Vec<NodeId>,
    pub mutation: Mutation,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TextChanges {
    #[default]
    Ignore,
    Record,
    OldValue,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct MutationJournal {
    pub(crate) text: TextChanges,
    pub(crate) entries: Vec<MutationEntry>,
}

// a cloned document starts without live references from the original document
#[derive(Debug)]
struct LiveReferences<T>(Vec<Weak<RefCell<T>>>);

impl<T> Clone for LiveReferences<T> {
    fn clone(&self) -> Self {
        Self(Vec::new())
    }
}

// tells a document from every other, a copy of it included: what is kept about one must
// not be taken for the other once they differ
#[derive(Debug)]
struct Identity(std::cell::Cell<u64>);

impl Clone for Identity {
    fn clone(&self) -> Self {
        Self(std::cell::Cell::new(next_stamp()))
    }
}

// a number no other change to any document has had, so two documents never share one
// what a selector can tell of an attribute going from one value to another
fn attribute_change(name: &str, old: Option<&str>, new: Option<&str>) -> Box<[String]> {
    // selectors name the attributes of svg elements in lower case too
    let mut changed = vec![format!("[{}]", name.to_ascii_lowercase())];
    match name {
        "class" => {
            let tokens = |value: Option<&str>| -> HashSet<String> {
                value
                    .unwrap_or_default()
                    .split_ascii_whitespace()
                    .map(str::to_string)
                    .collect()
            };
            let (old, new) = (tokens(old), tokens(new));
            changed.extend(
                old.symmetric_difference(&new)
                    .map(|token| format!("class:{token}")),
            );
        }
        "id" => changed.extend([old, new].into_iter().flatten().map(|id| format!("#{id}"))),
        _ => {}
    }
    changed.into_boxed_slice()
}

fn next_stamp() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn style_mentions_content_visibility(value: &str) -> bool {
    const NEEDLE: &[u8] = b"content-visibility";
    value.len() >= NEEDLE.len()
        && value
            .as_bytes()
            .windows(NEEDLE.len())
            .any(|window| window.eq_ignore_ascii_case(NEEDLE))
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &[u8]) -> bool {
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn style_mentions_bidi(value: &str) -> bool {
    contains_ascii_case_insensitive(value, b"direction")
        || contains_ascii_case_insensitive(value, b"unicode-bidi")
}

fn style_mentions_scroll_timeline(value: &str) -> bool {
    contains_ascii_case_insensitive(value, b"timeline")
        || contains_ascii_case_insensitive(value, b"animation-range")
}

#[inline]
pub(crate) fn text_has_bidi_trigger(text: &str) -> bool {
    if text.is_ascii() {
        return false;
    }
    text.chars().any(|ch| {
        matches!(
            ch,
            '\u{0590}'..='\u{08FF}'
                | '\u{200E}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FB1D}'..='\u{FDFF}'
                | '\u{FE70}'..='\u{FEFF}'
                | '\u{10800}'..='\u{10FFF}'
                | '\u{1E800}'..='\u{1EFFF}'
        )
    })
}

// candidates include detached elements, so moving a subtree never has to visit all its ids
#[derive(Clone, Debug, Default)]
struct ElementIds(HashMap<Box<str>, Vec<NodeId>>);

impl ElementIds {
    fn update(&mut self, node: NodeId, old: Option<&str>, new: Option<&str>) {
        if old == new {
            return;
        }
        if let Some(old) = old
            && let Some(nodes) = self.0.get_mut(old)
        {
            nodes.retain(|&id| id != node);
            if nodes.is_empty() {
                self.0.remove(old);
            }
        }
        if let Some(new) = new.filter(|id| !id.is_empty()) {
            self.0
                .entry(new.into())
                .or_insert_with(|| Vec::with_capacity(1))
                .push(node);
        }
    }
}

#[derive(Clone, Debug, Default)]
struct MetaReferrers {
    version: u64,
    roots: HashMap<NodeId, Option<&'static str>>,
}

#[derive(Clone, Debug, Default)]
struct SlotIndex {
    names: HashMap<String, NodeId>,
    children: std::cell::OnceCell<HashMap<NodeId, Vec<NodeId>>>,
}

#[derive(Clone, Debug, Default)]
struct ShadowSlots {
    version: u64,
    roots: HashMap<NodeId, SlotIndex>,
}

// what a shadow root was made with, by script or by the template of it in markup
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ShadowOptions {
    pub(crate) delegates_focus: bool,
    pub(crate) clonable: bool,
    pub(crate) serializable: bool,
}

// how far a document is laid out the way old browsers did, as its doctype tells
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Quirks {
    #[default]
    None,
    // but for the height of lines as the standards say
    Limited,
    Full,
}

#[derive(Clone, Debug)]
pub struct Document {
    slots: Vec<Slot>,
    element_ids: std::cell::OnceCell<ElementIds>,
    free: Vec<u32>,
    root: std::cell::Cell<NodeId>,
    identity: Identity,
    // bumped by every change to the tree, an attribute or character data
    version: u64,
    sheet_independent_writes: u64,
    // the stamp nodes written now are marked with, and whether anyone has read it
    stamp: u64,
    stamp_read: std::cell::Cell<bool>,
    // renewed by every change a selector can see unless it reads text or the style attribute:
    // to the elements of the tree, or to an attribute other than style
    selector_version: u64,
    // renewed with the selector version where no node is written for the change: which sheets
    // and style attributes apply
    rules_version: u64,
    // renewed with the rules version where it moves for something else than a sheet
    beside_sheets_version: u64,
    // renewed when an inline style attribute mentioning a custom property changes
    custom_style_version: u64,
    // renewed when any inline style attribute changes, leaving text-only edits untouched
    inline_style_version: u64,
    // the attribute changes a selector can see, newest last, each with its write stamp, its
    // element and what it changed: "class:name" for a class token, "#id" for an id, "[name]"
    // for an attribute, "*" for anything. bounded, so changes older than the oldest kept
    // after the stamp in `changes_lost` are unknown
    selector_changes: std::collections::VecDeque<(u64, NodeId, Box<[String]>)>,
    // the last children that came and went, but for those of parents that were new themselves
    child_moves: std::collections::VecDeque<ChildMove>,
    // the stamp of the last one no longer known
    child_moves_lost: u64,
    changes_lost: u64,
    // latest write stamp that changed tree structure rather than attributes alone
    structural_stamp: u64,
    // style and link elements allocated in this document so stylesheet scans skip the full dom
    sheet_candidates: Vec<NodeId>,
    // a short list avoids walking the whole page for a handful of controls and images
    runtime_list_version: u64,
    runtime_candidates: Option<Vec<NodeId>>,
    // nodes that were created or lost their parent, so their owner can decide whether to free them
    orphans: Vec<NodeId>,
    // script elements that were prepared already, which inserting again never runs: every
    // script a parse makes counts, as the page's own run once by the navigation
    started_scripts: std::collections::HashSet<NodeId>,
    template_contents: HashMap<NodeId, NodeId>,
    // the roots of trees that belong to no page: what templates hold and what left them for no
    // other tree. nothing in them loads or becomes a custom element
    pageless_trees: HashSet<NodeId>,
    // what came out of such trees into others since the last take
    page_arrivals: Vec<NodeId>,
    // the forms of controls that a parse put outside the form they were written in
    parsed_forms: HashMap<NodeId, NodeId>,
    // nonces a script set through the property, each with the attribute it then had, since
    // the property keeps its own value until the attribute changes
    nonces: HashMap<NodeId, (String, Option<String>)>,
    // the source each picture's image was chosen from
    picture_sources: HashMap<NodeId, NodeId>,
    // document nodes whose markup asks for the ways of old browsers
    // those that are not laid out as standards say
    quirks_documents: HashMap<NodeId, Quirks>,
    // the encoding and type of what document nodes were read from, where that is not utf-8 html
    sources: HashMap<NodeId, (Encoding, Option<Box<str>>)>,
    // documents that never run a script
    inert_documents: HashSet<NodeId>,
    // the animation elements of svg made since script last took them up
    new_animations: Vec<NodeId>,
    // what the engine itself writes is told to no observer
    unrecorded: bool,
    // shadow roots by host, and each root's host and whether script may reach it from the host
    shadow_roots: HashMap<NodeId, NodeId>,
    pub(crate) frame_hosts: HashSet<NodeId>,
    pub(crate) has_iframes: bool,
    pub(crate) has_images_or_media: bool,
    pub(crate) has_select: bool,
    shadow_hosts: HashMap<NodeId, (NodeId, bool)>,
    // the options that templates in markup named for the roots made of them, until a runtime takes
    // them
    declared_shadows: Vec<(NodeId, ShadowOptions)>,
    live_ranges: LiveReferences<LiveRange>,
    live_spots: LiveReferences<LiveSpot>,
    // mutations since the observers last looked, recorded only while something observes
    mutations: Option<MutationJournal>,
    content_journals: LiveReferences<MutationJournal>,
    // the same changes for custom element reactions, recorded once an element is defined
    element_changes: Option<Vec<(MutationEntry, bool)>>,
    content_security_policy: Rc<crate::csp::Policies>,
    content_css: HashMap<NodeId, Vec<String>>,
    meta_referrers: RefCell<MetaReferrers>,
    shadow_slots: RefCell<ShadowSlots>,
    // the policies of the documents in frames, by their roots
    frame_policies: HashMap<NodeId, Rc<crate::csp::Policies>>,
    // elements whose markup style attribute the policy refused, until script sets one
    blocked_styles: HashSet<NodeId>,
    sheet_rules: HashMap<NodeId, ScriptedRules>,
    // the text of the sheets script adopted, for the document and for each shadow root
    adopted_sheets: HashMap<NodeId, Vec<Rc<str>>>,
    // explicit CSSOM choices take precedence over the initially preferred sheet set
    disabled_sheets: HashSet<NodeId>,
    enabled_sheets: HashSet<NodeId>,
    preferred_sheet_titles: std::cell::RefCell<HashMap<NodeId, String>>,
    // faces script added through document.fonts, and a count of the changes to them
    script_fonts: Vec<ScriptFont>,
    script_fonts_stamp: u64,
    // true once any element in the document carries an inline content-visibility declaration
    has_inline_content_visibility: bool,
    // true once the document holds rtl/bidi text, dir attributes, bdo/bdi, or inline bidi css
    has_bidi_content: bool,
    has_auto_direction: bool,
    // true once any element carries an inline scroll/view timeline declaration
    has_inline_scroll_timeline: bool,
    // true once any <q> element is created in the document, avoiding quote walks otherwise
    has_quote_element: bool,
    // true once any <base> element is created in the document, avoiding base walks otherwise
    has_base_element: bool,
    has_html_title: bool,
    // custom properties registered via register_property (CSS.registerProperty)
    registered_properties: Vec<crate::css::PropertyRegistration>,
    // active view transition snapshot state machine, boxed to keep document compact
    view_transition: Option<Box<ViewTransitionSession>>,
    next_view_transition_id: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewTransitionPhase {
    #[default]
    Idle,
    CapturingOld,
    UpdatingDom,
    Animating,
    Finished,
    Skipped,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ViewTransitionSnapshot {
    pub width: u32,
    pub height: u32,
    // device pixels to a css one
    pub scale: f32,
    pub pixels: Rc<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ViewTransitionCapture {
    pub name: String,
    pub node: NodeId,
    pub rect: (f32, f32, f32, f32),
    pub opacity: f32,
    pub radii: [(f32, f32); 4],
    pub snapshot: Option<ViewTransitionSnapshot>,
}

impl ViewTransitionPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::CapturingOld => "capturing-old",
            Self::UpdatingDom => "updating-dom",
            Self::Animating => "animating",
            Self::Finished => "finished",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ViewTransitionStatus {
    pub id: u64,
    pub phase: ViewTransitionPhase,
    pub started_at: u64,
    pub duration_ms: u64,
    pub elapsed_ms: u64,
    pub progress: f32,
    pub group_names: Vec<String>,
    pub types: Vec<String>,
}

impl ViewTransitionStatus {
    pub fn phase_name(&self) -> &'static str {
        self.phase.as_str()
    }
}

#[derive(Clone, Debug)]
pub struct ViewTransitionSession {
    pub id: u64,
    pub phase: ViewTransitionPhase,
    pub started_at: u64,
    pub default_duration: u64,
    pub effective_duration: u64,
    pub types: Vec<String>,
    pub ordered_names: Vec<String>,
    pub old_captures: HashMap<String, ViewTransitionCapture>,
    pub new_captures: HashMap<String, ViewTransitionCapture>,
}

// a face script added to document.fonts
#[derive(Clone)]
pub(crate) struct ScriptFont {
    pub(crate) family: String,
    pub(crate) used_for: crate::font::FaceRange,
    pub(crate) ranges: Vec<(u32, u32)>,
    pub(crate) face: crate::font::FaceSource,
}

impl fmt::Debug for ScriptFont {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ScriptFont")
            .field("family", &self.family)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessibilityNode {
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub node: NodeId,
    pub disabled: bool,
    pub focusable: bool,
    pub children: Vec<Self>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DomError {
    // the insertion would make an invalid tree, such as a node inside itself
    HierarchyRequest,
    // the same for a document, whose children are few, with what is wrong
    DocumentHierarchy(&'static str),
    // the reference child does not belong to the parent
    NotFound,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptSource {
    Inline(String),
    External(String),
    InlineModule(String),
    ExternalModule(String),
    ImportMap(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StylesheetSource {
    Inline(Rc<str>),
    External(String),
    // rules script gave a sheet through the CSSOM, which no policy checks, as in browsers
    Cssom(Rc<str>),
}

// the rules of an element's sheet once script changed them through the CSSOM
#[derive(Clone, Debug)]
struct ScriptedRules {
    // the element's text they were made from, as new text replaces them
    from: String,
    rules: Vec<String>,
    joined: std::cell::OnceCell<Rc<str>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub offset: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "parse error at byte {}: {}",
            self.offset, self.message
        )
    }
}

impl std::error::Error for ParseError {}

// preorder walk of the nodes below a root, not including the root
pub struct Descendants<'a> {
    document: &'a Document,
    stack: Vec<(&'a [NodeId], usize)>,
}

impl Iterator for Descendants<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<NodeId> {
        loop {
            let (children, index) = self.stack.last_mut()?;
            if let Some(&child) = children.get(*index) {
                *index += 1;
                let below = self.document.children(child);
                if !below.is_empty() {
                    self.stack.push((below, 0));
                }
                return Some(child);
            }
            self.stack.pop();
        }
    }
}

pub struct Ancestors<'a> {
    document: &'a Document,
    next: Option<NodeId>,
}

impl Iterator for Ancestors<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<NodeId> {
        let current = self.next?;
        self.next = self.document.parent(current);
        Some(current)
    }
}

impl Default for Document {
    fn default() -> Self {
        Self::new()
    }
}

impl Document {
    pub fn new() -> Self {
        let mut document = Self {
            slots: Vec::new(),
            element_ids: std::cell::OnceCell::new(),
            free: Vec::new(),
            root: std::cell::Cell::new(NodeId::new(0, 0)),
            identity: Identity(std::cell::Cell::new(next_stamp())),
            version: 0,
            sheet_independent_writes: 0,
            stamp: next_stamp(),
            stamp_read: std::cell::Cell::new(false),
            selector_version: next_stamp(),
            rules_version: 0,
            beside_sheets_version: 0,
            custom_style_version: 0,
            inline_style_version: 0,
            selector_changes: std::collections::VecDeque::new(),
            child_moves: std::collections::VecDeque::new(),
            child_moves_lost: 0,
            changes_lost: 0,
            structural_stamp: 0,
            sheet_candidates: Vec::new(),
            runtime_list_version: 0,
            runtime_candidates: Some(Vec::new()),
            orphans: Vec::new(),
            started_scripts: std::collections::HashSet::default(),
            template_contents: HashMap::default(),
            pageless_trees: HashSet::default(),
            page_arrivals: Vec::new(),
            parsed_forms: HashMap::default(),
            nonces: HashMap::default(),
            picture_sources: HashMap::default(),
            quirks_documents: HashMap::default(),
            sources: HashMap::default(),
            inert_documents: HashSet::default(),
            new_animations: Vec::new(),
            unrecorded: false,
            shadow_roots: HashMap::default(),
            frame_hosts: HashSet::default(),
            has_iframes: false,
            has_images_or_media: false,
            has_select: false,
            shadow_hosts: HashMap::default(),
            declared_shadows: Vec::new(),
            live_ranges: LiveReferences(Vec::new()),
            live_spots: LiveReferences(Vec::new()),
            mutations: None,
            content_journals: LiveReferences(Vec::new()),
            element_changes: None,
            content_security_policy: Rc::default(),
            content_css: HashMap::default(),
            meta_referrers: RefCell::default(),
            shadow_slots: RefCell::default(),
            frame_policies: HashMap::default(),
            blocked_styles: HashSet::default(),
            sheet_rules: HashMap::default(),
            adopted_sheets: HashMap::default(),
            disabled_sheets: HashSet::default(),
            enabled_sheets: HashSet::default(),
            preferred_sheet_titles: Default::default(),
            script_fonts: Vec::new(),
            script_fonts_stamp: 0,
            has_inline_content_visibility: false,
            has_bidi_content: false,
            has_auto_direction: false,
            has_inline_scroll_timeline: false,
            has_quote_element: false,
            has_base_element: false,
            has_html_title: false,
            registered_properties: Vec::new(),
            view_transition: None,
            next_view_transition_id: 1,
        };
        let root = document.allocate(NodeKind::Document);
        document.root.set(root);
        document.orphans.clear();
        document
    }

    pub fn parse(source: &str) -> Result<Self, ParseError> {
        Ok(Self::parse_page(source).0)
    }

    // a head end tag in a string or a comment never moved the parser out of the head
    pub(crate) fn parse_head(source: &str) -> Option<Self> {
        let (document, after_head) = Self::parse_page(source);
        after_head.then_some(document)
    }

    fn parse_page(source: &str) -> (Self, bool) {
        let mut document = Self::new();
        let root = document.root();
        let page = Source::Document { scripting: true };
        let parsed = document.parse_into(root, without_mark(source), page);
        if parsed.saw_shadow_template {
            document.attach_declarative_shadows(root);
        }
        document.orphans.clear();
        (document, parsed.after_head)
    }

    // each <template shadowrootmode> a parse built becomes its parent's shadow root holding
    // the template's content; a parent that already has a shadow root keeps the template
    pub fn attach_declarative_shadows(&mut self, root: NodeId) {
        let templates: Vec<(NodeId, bool)> = self
            .subtree(root)
            .into_iter()
            .filter_map(|id| {
                let element = self.element(id)?;
                if element.namespace != Namespace::Html || element.name != "template" {
                    return None;
                }
                match element
                    .attr("shadowrootmode")?
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "open" => Some((id, true)),
                    "closed" => Some((id, false)),
                    _ => None,
                }
            })
            .collect();
        for (template, open) in templates {
            let Some(host) = self
                .parent(template)
                .filter(|&host| self.element(host).is_some())
            else {
                continue;
            };
            let Some(shadow) = self.attach_shadow(host, open) else {
                continue;
            };
            let named = |name: &str| self.attribute(template, name).is_some();
            let options = ShadowOptions {
                delegates_focus: named("shadowrootdelegatesfocus"),
                clonable: named("shadowrootclonable"),
                serializable: named("shadowrootserializable"),
            };
            self.declared_shadows.push((shadow, options));
            if let Some(content) = self.template_content(template) {
                for child in self.children(content).to_vec() {
                    self.append_child(shadow, child)
                        .expect("parsed content always fits in a new shadow root");
                }
            }
            self.remove(template);
        }
    }

    pub(crate) fn take_declared_shadows(&mut self) -> Vec<(NodeId, ShadowOptions)> {
        std::mem::take(&mut self.declared_shadows)
    }

    // markup with no implied html, head or body, as an svg image or a bare fragment of markup
    // is built
    pub(crate) fn parse_markup(source: &str) -> Result<Self, ParseError> {
        let mut document = Self::new();
        let root = document.root();
        document.parse_into(root, source, Source::Bare);
        document.orphans.clear();
        Ok(document)
    }

    // parses a whole document under a new document node beside this one, as a frame's page
    pub fn parse_document(&mut self, source: &str) -> NodeId {
        let root = self.allocate(NodeKind::Document);
        self.parse_into(
            root,
            without_mark(source),
            Source::Document { scripting: true },
        );
        root
    }

    // the same for a document that never runs scripts, as DOMParser makes, in which a
    // noscript holds elements
    pub fn parse_inert_document(&mut self, source: &str) -> NodeId {
        let root = self.create_document();
        self.parse_into(root, source, Source::Document { scripting: false });
        root
    }

    pub(crate) fn create_document(&mut self) -> NodeId {
        let root = self.allocate(NodeKind::Document);
        self.inert_documents.insert(root);
        root
    }

    // whether scripts run where a node is, which decides what a noscript there holds
    fn runs_scripts(&self, id: NodeId) -> bool {
        let root = self.tree_root(id);
        !self.inert_documents.contains(&root) && self.template_of(root).is_none()
    }

    // has styles and layout read the document under a root as the whole one, until it is told
    // to go back. what they keep about it goes by the identity
    pub(crate) fn stand_at(&self, (root, identity): (NodeId, u64)) -> (NodeId, u64) {
        (self.root.replace(root), self.identity.0.replace(identity))
    }

    pub(crate) fn standing_at(&self) -> (NodeId, u64) {
        (self.root.get(), self.identity())
    }

    pub(crate) fn new_identity() -> u64 {
        next_stamp()
    }

    // parses markup into a new fragment of this document, as a body would hold it
    pub fn parse_fragment(&mut self, source: &str) -> Result<NodeId, ParseError> {
        Ok(self.parse_fragment_in(None, source).0)
    }

    // parses markup into a new fragment as the context element would hold it, and says whether
    // it ended in the middle of something. a shadow tree reads as its host would
    pub fn parse_fragment_in(&mut self, context: Option<NodeId>, source: &str) -> (NodeId, bool) {
        let context = context.and_then(|node| match self.kind(node)? {
            NodeKind::Element(_) => Some(node),
            NodeKind::Fragment => self
                .shadow_host(node)
                .map(|(host, _)| host)
                .or_else(|| self.template_of(node)),
            _ => None,
        });
        let fragment = self.create_fragment();
        let parsed = self.parse_into(fragment, source, Source::Fragment(context));
        (fragment, parsed.unfinished)
    }

    fn parse_into(&mut self, parent: NodeId, source: &str, kind: Source) -> Parsed {
        // the input stream's newline normalization: CR LF and lone CR become LF
        let normalized;
        let source = if source.contains('\r') {
            normalized = source.replace("\r\n", "\n").replace('\r', "\n");
            normalized.as_str()
        } else {
            source
        };
        TreeBuilder::new(self, parent, &kind).read(source)
    }

    fn allocate(&mut self, kind: NodeKind) -> NodeId {
        self.allocate_inner(kind, true)
    }

    fn allocate_inner(&mut self, kind: NodeKind, orphan: bool) -> NodeId {
        let mut is_sheet_candidate = false;
        let mut listed = false;
        let mut animates = false;
        match &kind {
            NodeKind::Text(text) => {
                if !self.has_bidi_content && text_has_bidi_trigger(text) {
                    self.has_bidi_content = true;
                }
            }
            NodeKind::Comment(_) | NodeKind::Fragment | NodeKind::Doctype(_) => {}
            NodeKind::Document => {
                self.selector_version = next_stamp();
            }
            NodeKind::Element(element) => {
                self.selector_version = next_stamp();
                self.has_images_or_media = self.has_images_or_media || element.is_image_or_media();
                listed = self.runtime_candidates.is_some() && element.runtime_list().is_some();
                match element.name.as_str() {
                    "frame" | "iframe" | "embed" | "object"
                        if !self.has_iframes && element.namespace == Namespace::Html =>
                    {
                        self.has_iframes = true;
                    }
                    "q" => self.has_quote_element = true,
                    "base" => self.has_base_element = true,
                    "title" if element.namespace == Namespace::Html => self.has_html_title = true,
                    "select" => self.has_select = true,
                    "bdo" | "bdi" => self.has_bidi_content = true,
                    "style" | "link" => is_sheet_candidate = true,
                    "animate" | "set" | "animateTransform" | "animatetransform"
                    | "animateMotion" | "animatemotion" => {
                        animates = element.namespace == Namespace::Svg;
                    }
                    _ => {}
                }
                if !element.attrs.entries.is_empty() {
                    let bloom = element.attrs.attr_bloom;
                    let need_cv = !self.has_inline_content_visibility;
                    let need_timeline = !self.has_inline_scroll_timeline;
                    let need_bidi = !self.has_bidi_content;
                    self.has_auto_direction |= element.is_auto_directed();
                    if (need_cv || need_timeline || need_bidi)
                        && (bloom & STYLE_ATTR_BLOOM) == STYLE_ATTR_BLOOM
                        && let Some(style) = element.attr("style")
                    {
                        if need_cv && style_mentions_content_visibility(style) {
                            self.has_inline_content_visibility = true;
                        }
                        if need_timeline && style_mentions_scroll_timeline(style) {
                            self.has_inline_scroll_timeline = true;
                        }
                        if need_bidi && style_mentions_bidi(style) {
                            self.has_bidi_content = true;
                        }
                    }
                    if !self.has_bidi_content
                        && (bloom & DIR_ATTR_BLOOM) == DIR_ATTR_BLOOM
                        && element.attr("dir").is_some()
                    {
                        self.has_bidi_content = true;
                    }
                }
            }
        }
        let stamp = self.writing_stamp();
        let node = NodeData {
            kind,
            parent: None,
            children: Vec::new(),
            written: stamp,
            written_within: stamp,
            placed: stamp,
            came: stamp,
            laid_out: stamp,
            relisted: 0,
            attributed: 0,
            hosts: false,
            slotted: 0,
            plain: std::cell::Cell::default(),
            auto_rtl: None,
        };
        // it is in no tree yet
        self.write_beside_sheets(true);
        let id = if let Some(index) = self.free.pop() {
            let slot = &mut self.slots[index as usize];
            slot.node = Some(node);
            slot.sibling_index.set(0);
            NodeId::new(index, slot.generation)
        } else {
            let index = u32::try_from(self.slots.len()).expect("node arena exceeds u32 slots");
            self.slots.push(Slot {
                generation: 0,
                sibling_index: std::cell::Cell::default(),
                node: Some(node),
            });
            NodeId::new(index, 0)
        };
        if animates {
            self.new_animations.push(id);
        }
        if listed && let Some(nodes) = &mut self.runtime_candidates {
            if nodes.len() < 64 {
                nodes.push(id);
            } else {
                self.runtime_candidates = None;
            }
        }
        if is_sheet_candidate {
            if self.sheet_candidates.len() == self.sheet_candidates.capacity() {
                let mut candidates = std::mem::take(&mut self.sheet_candidates);
                candidates.retain(|&node| self.contains(node));
                self.sheet_candidates = candidates;
            }
            self.sheet_candidates.push(id);
        }
        if orphan {
            self.orphans.push(id);
        }
        if let Some(index) = self.element_ids.get_mut()
            && let Some(NodeKind::Element(element)) =
                self.slots[id.index()].node.as_ref().map(|node| &node.kind)
        {
            index.update(id, None, element.id_attr());
        }
        id
    }

    #[inline]
    fn data(&self, id: NodeId) -> Option<&NodeData> {
        let slot = self.slots.get(id.index())?;
        if slot.generation != id.generation() {
            return None;
        }
        slot.node.as_ref()
    }

    // every write to a node comes through here or through an element edit, so these are
    // where the node and the chain above it are stamped as written
    fn data_mut(&mut self, id: NodeId) -> Option<&mut NodeData> {
        self.mark_written(id)?;
        self.slots[id.index()].node.as_mut()
    }

    // the same for a write to its list of children alone
    fn listing_mut(&mut self, id: NodeId) -> Option<&mut NodeData> {
        let part = match self.children_stand_apart(id) {
            true => Part::Children,
            false => Part::ChildrenLaidOut,
        };
        self.mark(id, part)?;
        self.runtime_list_version += 1;
        self.slots[id.index()].node.as_mut()
    }

    // whether a child that comes or goes changes no other child but through sibling selectors.
    // a host deals its children out to slots, and a table, a list of options or a <details>
    // makes something of which children it has
    fn children_stand_apart(&self, id: NodeId) -> bool {
        self.element(id).is_some_and(|element| {
            element.namespace == Namespace::Html
                && (element.name.contains('-')
                    || matches!(
                        element.name.as_str(),
                        "article"
                            | "aside"
                            | "body"
                            | "div"
                            | "footer"
                            | "header"
                            | "li"
                            | "main"
                            | "nav"
                            | "ol"
                            | "p"
                            | "section"
                            | "span"
                            | "ul"
                    ))
                && element.attr("dir").is_none()
        }) && !self.hosts_shadow(id)
    }

    // marks the host of the tree a node is in where slots in it come, go or change their
    // names, as its children are then dealt out anew
    fn deal_out_anew(&mut self, within: NodeId, nodes: &[NodeId]) {
        if self.shadow_hosts.is_empty() {
            return;
        }
        let Some((host, _)) = self.shadow_host(self.tree_root(within)) else {
            return;
        };
        let is_slot = |node: NodeId| {
            self.element(node)
                .is_some_and(|element| element.name == "slot")
        };
        let slots = nodes
            .iter()
            .any(|&node| is_slot(node) || self.descendants(node).any(is_slot));
        if slots {
            self.mark(host, Part::Whole);
        }
    }

    fn mark_written(&mut self, id: NodeId) -> Option<()> {
        self.mark(id, Part::Whole)
    }

    fn mark_attribute(&mut self, id: NodeId, attribute: &str) {
        let part = match attribute {
            _ if self.matters_to_selectors_alone(id, attribute) => Part::Attribute,
            "style" | "tabindex" | "title" => Part::StyleAttribute,
            "id" | "alt" | "src" | "srcset" | "href" => Part::OwnAttribute,
            _ => Part::Whole,
        };
        self.mark(id, part);
        if attribute == "name" {
            self.deal_out_anew(id, &[id]);
        }
        if attribute == "dir" {
            self.has_auto_direction |= self.element(id).is_some_and(Element::is_auto_directed);
            if let Some(data) = self.slots[id.index()].node.as_mut() {
                data.auto_rtl = None;
            }
        }
    }

    // whether the text of an element starts out from right to left
    pub(crate) fn text_leads_rtl(&self, id: NodeId) -> bool {
        let texts = (self.descendants(id)).filter_map(|node| self.text(node));
        crate::bidi::first_strong_of(texts.flat_map(str::chars)) == Some(1)
    }

    // called once text in or under the node was written: where that turns the direction dir=auto
    // finds, the attribute says something else without having been written
    fn follow_direction(&mut self, id: NodeId) {
        if !self.has_auto_direction {
            return;
        }
        let mut around = Some(id);
        while let Some(node) = around {
            if self.element(node).is_some_and(Element::is_auto_directed) {
                let rtl = self.text_leads_rtl(node);
                let known = self.slots[node.index()].node.as_mut();
                if known.is_some_and(|data| data.auto_rtl.replace(rtl) != Some(rtl)) {
                    self.mark(node, Part::Whole);
                    self.selector_version = next_stamp();
                    self.note_selector_change(node, Box::new(["[dir]".to_string()]));
                }
            }
            around = self.parent(node);
        }
    }

    // the same for children that came to the parent or left it
    fn follow_direction_of(&mut self, parent: NodeId, children: &[NodeId]) {
        let turns = |node| {
            let mut text = self.text(node).unwrap_or_default().chars();
            text.any(crate::bidi::turns_direction)
        };
        if self.has_auto_direction
            && (children.iter()).any(|&child| turns(child) || self.descendants(child).any(turns))
        {
            self.follow_direction(parent);
        }
    }

    // whether the attribute styles by the selectors that name it and does nothing else
    fn matters_to_selectors_alone(&self, id: NodeId, attribute: &str) -> bool {
        self.element(id).is_some_and(|element| {
            element.namespace == Namespace::Html
                && (matches!(attribute, "class" | "role")
                    || attribute.starts_with("data-")
                    || attribute.starts_with("aria-")
                    || element.name.contains('-')
                        && !matches!(
                            attribute,
                            "contenteditable"
                                | "dir"
                                | "disabled"
                                | "exportparts"
                                | "hidden"
                                | "id"
                                | "inert"
                                | "is"
                                | "lang"
                                | "part"
                                | "popover"
                                | "readonly"
                                | "slot"
                                | "style"
                                | "tabindex"
                        ))
        })
    }

    fn mark(&mut self, id: NodeId, part: Part) -> Option<()> {
        let stamp = self.writing_stamp();
        // a shadow tree is part of what its host lays out as
        let hosts = &self.shadow_hosts;
        let over = |parent: Option<NodeId>, node: NodeId| {
            parent.or_else(|| hosts.get(&node).map(|&(host, _)| host))
        };
        let parent = self.data(id)?.parent;
        let mut above = over(parent, id);
        let mut in_light = parent.is_some();
        let data = self.slots[id.index()].node.as_mut()?;
        match part {
            Part::Whole => {
                data.written = stamp;
                data.placed = stamp;
            }
            Part::Children => data.relisted = stamp,
            Part::ChildrenLaidOut => {
                data.written = stamp;
                data.relisted = stamp;
            }
            Part::Attribute => data.attributed = stamp,
            Part::OwnAttribute | Part::StyleAttribute => data.written = stamp,
        }
        if !matches!(part, Part::Attribute | Part::StyleAttribute) {
            data.laid_out = stamp;
        }
        // a chain already stamped at this stamp was stamped all the way up
        if std::mem::replace(&mut data.written_within, stamp) != stamp {
            while let Some(node) = above
                && let Some(data) = self
                    .slots
                    .get_mut(node.index())
                    .filter(|slot| slot.generation == node.generation())
                    .and_then(|slot| slot.node.as_mut())
            {
                if in_light && data.hosts {
                    data.slotted = stamp;
                }
                if std::mem::replace(&mut data.written_within, stamp) == stamp {
                    break;
                }
                in_light = data.parent.is_some();
                above = over(data.parent, node);
            }
        }
        Some(())
    }

    // the stamp writes take now: a new one once the last has been read, so whoever read it
    // can tell later writes from the ones it saw
    fn writing_stamp(&mut self) -> u64 {
        if self.stamp_read.replace(false) {
            self.stamp = next_stamp();
        }
        self.stamp
    }

    // the stamp of the writes so far
    pub(crate) fn change_stamp(&self) -> u64 {
        self.stamp_read.set(true);
        self.stamp
    }

    // whether nothing in the subtree was written since it was found to be plain
    pub(crate) fn is_plain(&self, id: NodeId) -> bool {
        self.data(id)
            .is_some_and(|data| data.plain.get() > data.written_within)
    }

    pub(crate) fn note_plain(&self, id: NodeId) {
        let stamp = self.change_stamp();
        if let Some(data) = self.data(id) {
            data.plain.set(stamp + 1);
        }
    }

    // Reading the current write epoch must close it, so a later write to this same
    // node or to its list of children is distinguishable. Writes below it only affect
    // written_within.
    pub(crate) fn direct_write_stamp(&self, id: NodeId) -> u64 {
        let written = self
            .data(id)
            .map_or(0, |data| data.written.max(data.relisted));
        if written == self.stamp {
            self.stamp_read.set(true);
        }
        written
    }

    // whether nothing in the node's subtree, nor any ancestor itself, was written after the
    // stamp: what an element lays out as hangs on its subtree and on what it inherits. slots
    // tie a host's shadow tree and its children together, so a write to either reaches the other
    pub(crate) fn unwritten_since(&self, id: NodeId, stamp: u64) -> bool {
        self.data(id)
            .is_some_and(|data| data.written_within <= stamp)
            && self
                .composed_ancestors(id)
                .all(|above| self.data(above).is_some_and(|data| data.written <= stamp))
            && self.unslotted_since(id, stamp)
    }

    // whether nothing was written after the stamp that slots may tie to the node: the children
    // of each host whose shadow tree it is in, and the shadow tree of each host it is under
    pub(crate) fn unslotted_since(&self, id: NodeId, stamp: u64) -> bool {
        if self.shadow_roots.is_empty() {
            return true;
        }
        let mut from = id;
        while let Some(data) = self.data(from) {
            let Some(above) = self.composed_parent(from) else {
                return true;
            };
            if let Some(host) = self.data(above).filter(|host| host.hosts) {
                let other = match data.parent {
                    Some(_) => (self.shadow_root(above))
                        .and_then(|root| self.data(root))
                        .map_or(0, |root| root.written_within),
                    None => host.slotted,
                };
                if other > stamp {
                    return false;
                }
            }
            from = above;
        }
        false
    }

    // whether a shadow tree's own style elements or the list of them were written after the stamp
    pub(crate) fn shadow_styles_written_since(&self, root: NodeId, stamp: u64) -> bool {
        self.data(root).is_none_or(|data| {
            data.written.max(data.relisted) > stamp
                || data.children.iter().any(|&child| {
                    self.data(child).is_some_and(|data| {
                        data.written_within > stamp
                            && matches!(&data.kind, NodeKind::Element(element) if element.name == "style")
                    })
                })
        })
    }

    // how many nodes there are, in the tree or out of it
    pub(crate) fn node_count(&self) -> usize {
        self.slots.len() - self.free.len()
    }

    // the ancestors through any shadow roots, each root followed by its host
    pub(crate) fn composed_ancestors(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(self.composed_parent(id), |&node| self.composed_parent(node))
    }

    // whether the node is the inner one or stands around it, also through the host of a shadow
    // tree or the template whose content it is in
    fn encloses(&self, node: NodeId, inner: NodeId) -> bool {
        let holds = !self.children(node).is_empty()
            || self.hosts_shadow(node)
            || self.template_content(node).is_some();
        let around = |&at: &NodeId| self.composed_parent(at).or_else(|| self.template_of(at));
        node == inner || holds && std::iter::successors(around(&inner), around).any(|at| at == node)
    }

    // whether the element hosts a shadow tree
    #[inline]
    pub(crate) fn hosts_shadow(&self, id: NodeId) -> bool {
        self.data(id).is_some_and(|data| data.hosts)
    }

    // the outermost element that hosts a shadow tree the node is in or beneath, or is itself
    pub(crate) fn outermost_host(&self, id: NodeId) -> Option<NodeId> {
        if self.shadow_roots.is_empty() {
            return None;
        }
        std::iter::once(id)
            .chain(self.composed_ancestors(id))
            .filter(|&node| self.hosts_shadow(node))
            .last()
    }

    // whether the node is in the tree and was in this place there at the stamp
    pub(crate) fn stands_since(&self, id: NodeId, stamp: u64) -> bool {
        self.is_connected(id) && self.last_placed_around(id) <= stamp
    }

    // the same of its place alone, whatever attribute of its own was written
    pub(crate) fn keeps_its_place_since(&self, id: NodeId, stamp: u64) -> bool {
        self.data(id).is_some_and(|data| data.came <= stamp)
            && self
                .composed_parent(id)
                .is_some_and(|above| self.stands_since(above, stamp))
    }

    fn append_raw(&mut self, parent: NodeId, child: NodeId) {
        let stamp = self.writing_stamp();
        if self.shadow_hosts.is_empty()
            && let Some(slot) = self.slots.get_mut(child.index())
            && slot.generation == child.generation()
            && let Some(data) = slot.node.as_mut()
            && data.parent.is_none()
        {
            data.written = stamp;
            data.placed = stamp;
            data.laid_out = stamp;
            data.written_within = stamp;
            data.came = stamp;
            data.parent = Some(parent);
        } else if let Some(data) = self.data_mut(child) {
            data.came = data.placed;
            data.parent = Some(parent);
        }
        if let Some(data) = self.listing_mut(parent) {
            let index = data.children.len();
            data.children.push(child);
            self.slots[child.index()].sibling_index.set(index as u32);
            self.note_child_move(parent, child, index, true);
        }
        self.follow_direction_of(parent, &[child]);
    }

    // called once the list has been marked as written
    fn note_child_move(&mut self, parent: NodeId, child: NodeId, index: usize, came: bool) {
        const KEPT_MOVES: usize = 4096;
        // what a parent that came at this stamp holds is new to whoever asks later
        let new = |data: &NodeData| data.came == self.stamp;
        if self.data(parent).is_none_or(new) {
            return;
        }
        if self.child_moves.len() == KEPT_MOVES
            && let Some(lost) = self.child_moves.pop_front()
        {
            self.child_moves_lost = lost.stamp;
        }
        self.child_moves.push_back(ChildMove {
            stamp: self.stamp,
            parent,
            child,
            index,
            came,
            kind: self.element(child).map(ElementKind::of),
        });
    }

    // the children that came and went after the stamp, the last first, or none where some are no
    // longer known
    pub(crate) fn child_moves_since(&self, stamp: u64) -> Option<impl Iterator<Item = &ChildMove>> {
        (self.child_moves_lost <= stamp).then(|| {
            let moves = self.child_moves.iter().rev();
            moves.take_while(move |moved| moved.stamp > stamp)
        })
    }

    // unlinks a node from its parent, returning the parent and the index it had; live range
    // boundaries inside it move to where it was
    fn detach_raw(&mut self, id: NodeId) -> Option<(NodeId, usize)> {
        self.detach_recorded(id, true)
    }

    fn detach_recorded(&mut self, id: NodeId, record: bool) -> Option<(NodeId, usize)> {
        let parent = self.data(id)?.parent?;
        let index = self.child_index_for_edit(parent, id)?;
        self.leave_spots(id);
        if record && self.records_mutations() {
            let previous = index
                .checked_sub(1)
                .map(|previous| self.children(parent)[previous]);
            let next = self.children(parent).get(index + 1).copied();
            self.record(
                parent,
                Mutation::ChildList {
                    added: Vec::new(),
                    removed: vec![id],
                    previous,
                    next,
                },
            );
        }
        self.update_ranges(|document, boundary| {
            if document.is_inclusive_ancestor(id, boundary.node) {
                *boundary = Boundary {
                    node: parent,
                    offset: index,
                };
            } else if boundary.node == parent && boundary.offset > index {
                boundary.offset -= 1;
            }
        });
        self.deal_out_anew(parent, &[id]);
        let siblings = &mut self.listing_mut(parent)?.children;
        siblings.remove(index);
        if let Some(&next) = siblings.get(index) {
            self.slots[next.index()].sibling_index.set(index as u32);
        }
        self.note_child_move(parent, id, index, false);
        if self.is_pageless(parent) {
            self.pageless_trees.insert(id);
        }
        self.data_mut(id)?.parent = None;
        // removing an ancestor also destroys the browsing contexts in its shadow trees
        if !self.frame_hosts.is_empty() && !self.is_character_data(id) {
            let mut hosts = std::mem::take(&mut self.frame_hosts);
            hosts.retain(|&host| self.shadow_including_root(host) != id);
            self.frame_hosts = hosts;
        }
        let beside = !self.is_in_sheet(parent) && !self.may_hold_sheets(id);
        self.write_beside_sheets(beside);
        if !self.is_character_data(id) {
            self.selector_version = next_stamp();
            self.structural_stamp = self.stamp;
        }
        self.follow_direction_of(parent, &[id]);
        if (self.element(id)).is_some_and(|element| element.name == "source") {
            let sized = (self.picture_sources.iter()).find(|&(_, &source)| source == id);
            if let Some(image) = sized.map(|(&image, _)| image) {
                self.set_picture_source(image, None);
            }
        }
        Some((parent, index))
    }

    // the node reached by child indices from the root, for tests written against tree shape
    #[cfg(test)]
    pub(crate) fn node_at(&self, path: &[usize]) -> NodeId {
        path.iter().fold(self.root.get(), |node, &index| {
            *self
                .children(node)
                .get(index)
                .unwrap_or_else(|| panic!("no node at {path:?}"))
        })
    }

    pub fn root(&self) -> NodeId {
        self.root.get()
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub(crate) fn sheets_version(&self) -> u64 {
        // let every write invalidate the sheet list unless it is known to leave sources untouched
        self.version - self.sheet_independent_writes
    }

    // counts a write, and whether the sheets of the page are the same after it
    fn write_beside_sheets(&mut self, beside: bool) {
        self.version += 1;
        self.sheet_independent_writes += u64::from(beside);
    }

    // whether a node is or holds something that can be a sheet, as far as a short look tells
    fn may_hold_sheets(&self, node: NodeId) -> bool {
        const LOOKED_AT: usize = 256;
        if self.sheet_candidates.is_empty() || self.is_character_data(node) {
            return false;
        }
        let (mut left, mut found) = (LOOKED_AT, false);
        self.walk_subtree(node, |node| {
            found |= left == 0
                || (self.element(node)).is_some_and(|element| is_sheet_element(&element.name));
            left = left.saturating_sub(1);
            !found
        });
        found
    }

    // whether the text in a node is the text of a sheet
    fn is_in_sheet(&self, node: NodeId) -> bool {
        !self.sheet_candidates.is_empty()
            && (std::iter::successors(Some(node), |&node| self.parent(node)))
                .filter_map(|node| self.element(node))
                .any(|element| is_sheet_element(&element.name))
    }

    fn bump_view_transition_versions(&mut self) {
        self.version = self.version.saturating_add(1);
        self.selector_version = next_stamp();
        self.rules_version = self.rules_version.saturating_add(1);
        self.beside_sheets_version += 1;
    }

    pub fn start_view_transition(&mut self, clock_ms: u64) -> u64 {
        let id = self.next_view_transition_id;
        self.next_view_transition_id = self.next_view_transition_id.saturating_add(1);
        self.view_transition = Some(Box::new(ViewTransitionSession {
            id,
            phase: ViewTransitionPhase::CapturingOld,
            started_at: clock_ms,
            default_duration: 250,
            effective_duration: 250,
            types: Vec::new(),
            ordered_names: Vec::new(),
            old_captures: HashMap::default(),
            new_captures: HashMap::default(),
        }));
        self.bump_view_transition_versions();
        id
    }

    // begins a dynamic view transition by capturing the old state in one step,
    // superseding any prior in-flight transition cleanly
    pub fn begin_view_transition(
        &mut self,
        clock_ms: u64,
        old_captures: Vec<ViewTransitionCapture>,
    ) -> Result<u64, &'static str> {
        self.begin_view_transition_with_types(clock_ms, Vec::new(), old_captures)
    }

    pub fn begin_view_transition_with_types(
        &mut self,
        clock_ms: u64,
        types: Vec<String>,
        old_captures: Vec<ViewTransitionCapture>,
    ) -> Result<u64, &'static str> {
        if self.view_transition.as_deref().is_some_and(|session| {
            matches!(
                session.phase,
                ViewTransitionPhase::CapturingOld
                    | ViewTransitionPhase::UpdatingDom
                    | ViewTransitionPhase::Animating
            )
        }) {
            self.skip_view_transition();
        }
        let id = self.start_view_transition(clock_ms);
        if let Some(session) = self.view_transition.as_deref_mut() {
            session.types = types;
        }
        self.capture_view_transition_old(old_captures)?;
        Ok(id)
    }

    pub fn capture_view_transition_old(
        &mut self,
        captures: Vec<ViewTransitionCapture>,
    ) -> Result<(), &'static str> {
        let Some(session) = self.view_transition.as_deref_mut() else {
            return Err("no active view transition");
        };
        if session.phase != ViewTransitionPhase::CapturingOld {
            return Err("view transition is not capturing old snapshots");
        }
        let mut map = HashMap::default();
        let mut order = Vec::with_capacity(captures.len());
        for capture in captures {
            if map.contains_key(&capture.name) {
                self.skip_view_transition();
                return Err("duplicate view-transition-name");
            }
            order.push(capture.name.clone());
            map.insert(capture.name.clone(), capture);
        }
        session.old_captures = map;
        session.ordered_names = order;
        session.phase = ViewTransitionPhase::UpdatingDom;
        self.bump_view_transition_versions();
        Ok(())
    }

    pub fn activate_view_transition(
        &mut self,
        captures: Vec<ViewTransitionCapture>,
        clock_ms: u64,
    ) -> Result<(), &'static str> {
        self.activate_view_transition_new_state(captures, clock_ms, None)
    }

    pub fn activate_view_transition_new_state(
        &mut self,
        captures: Vec<ViewTransitionCapture>,
        clock_ms: u64,
        duration_ms: Option<u64>,
    ) -> Result<(), &'static str> {
        let Some(session) = self.view_transition.as_deref_mut() else {
            return Err("no active view transition");
        };
        if !matches!(
            session.phase,
            ViewTransitionPhase::UpdatingDom | ViewTransitionPhase::CapturingOld
        ) {
            return Err("view transition cannot activate from current phase");
        }
        let mut map = HashMap::default();
        let mut new_order = Vec::new();
        for capture in captures {
            if map.contains_key(&capture.name) {
                self.skip_view_transition();
                return Err("duplicate view-transition-name");
            }
            if !session.old_captures.contains_key(&capture.name) {
                new_order.push(capture.name.clone());
            }
            map.insert(capture.name.clone(), capture);
        }
        session.new_captures = map;
        session.ordered_names.extend(new_order);
        session.started_at = clock_ms;
        if let Some(duration) = duration_ms {
            session.effective_duration = duration;
        }
        session.phase = ViewTransitionPhase::Animating;
        self.bump_view_transition_versions();
        Ok(())
    }

    pub fn set_view_transition_duration(&mut self, duration_ms: u64) {
        if let Some(session) = self.view_transition.as_deref_mut() {
            session.effective_duration = duration_ms;
        }
    }

    pub fn advance_view_transition(&mut self, clock_ms: u64, max_duration_ms: u64) -> bool {
        let Some(session) = self.view_transition.as_deref_mut() else {
            return false;
        };
        if session.phase != ViewTransitionPhase::Animating {
            return false;
        }
        let duration = if max_duration_ms == 0 {
            session.effective_duration
        } else {
            max_duration_ms
        };
        if clock_ms.saturating_sub(session.started_at) >= duration {
            session.phase = ViewTransitionPhase::Finished;
            session.old_captures.clear();
            session.new_captures.clear();
            session.ordered_names.clear();
            session.types.clear();
            self.bump_view_transition_versions();
            return false;
        }
        true
    }

    pub fn poll_view_transition(&mut self, clock_ms: u64) -> ViewTransitionPhase {
        let _ = self.advance_view_transition(clock_ms, 0);
        self.view_transition_phase()
    }

    pub fn skip_view_transition(&mut self) {
        if let Some(session) = self.view_transition.as_deref_mut() {
            session.phase = ViewTransitionPhase::Skipped;
            session.old_captures.clear();
            session.new_captures.clear();
            session.ordered_names.clear();
            session.types.clear();
            self.bump_view_transition_versions();
        }
    }

    pub fn view_transition(&self) -> Option<&ViewTransitionSession> {
        self.view_transition.as_deref()
    }

    pub fn view_transition_id(&self) -> Option<u64> {
        self.view_transition.as_deref().map(|session| session.id)
    }

    pub fn view_transition_phase(&self) -> ViewTransitionPhase {
        self.view_transition
            .as_deref()
            .map_or(ViewTransitionPhase::Idle, |session| session.phase)
    }

    pub fn has_active_view_transition(&self) -> bool {
        self.view_transition_phase() == ViewTransitionPhase::Animating
    }

    pub fn is_view_transition_in_flight(&self) -> bool {
        matches!(
            self.view_transition_phase(),
            ViewTransitionPhase::CapturingOld
                | ViewTransitionPhase::UpdatingDom
                | ViewTransitionPhase::Animating
        )
    }

    pub fn view_transition_types(&self) -> &[String] {
        self.view_transition
            .as_deref()
            .map_or(&[], |session| session.types.as_slice())
    }

    pub fn has_view_transition_type(&self, kind: &str) -> bool {
        self.view_transition_types().iter().any(|t| t == kind)
    }

    pub fn view_transition_progress(&self, clock_ms: u64) -> f32 {
        let Some(session) = self.view_transition.as_deref() else {
            return 0.0;
        };
        match session.phase {
            ViewTransitionPhase::Animating => {
                let elapsed = clock_ms.saturating_sub(session.started_at);
                if session.effective_duration == 0 {
                    1.0
                } else {
                    (elapsed as f32 / session.effective_duration as f32).clamp(0.0, 1.0)
                }
            }
            ViewTransitionPhase::Finished => 1.0,
            ViewTransitionPhase::Idle
            | ViewTransitionPhase::CapturingOld
            | ViewTransitionPhase::UpdatingDom
            | ViewTransitionPhase::Skipped => 0.0,
        }
    }

    pub fn view_transition_status(&self, clock_ms: u64) -> Option<ViewTransitionStatus> {
        let session = self.view_transition.as_deref()?;
        let elapsed_ms = if session.phase == ViewTransitionPhase::Animating {
            clock_ms.saturating_sub(session.started_at)
        } else if session.phase == ViewTransitionPhase::Finished {
            session.effective_duration
        } else {
            0
        };
        Some(ViewTransitionStatus {
            id: session.id,
            phase: session.phase,
            started_at: session.started_at,
            duration_ms: session.effective_duration,
            elapsed_ms,
            progress: self.view_transition_progress(clock_ms),
            group_names: session.ordered_names.clone(),
            types: session.types.clone(),
        })
    }

    pub fn view_transition_phase_name(&self) -> &'static str {
        self.view_transition_phase().as_str()
    }

    pub fn poll_view_transition_phase_name(&mut self, clock_ms: u64) -> &'static str {
        self.poll_view_transition(clock_ms).as_str()
    }

    pub fn view_transition_group_names(&self) -> Vec<String> {
        self.view_transition
            .as_deref()
            .map(|session| session.ordered_names.clone())
            .unwrap_or_default()
    }

    pub(crate) fn structural_stamp(&self) -> u64 {
        self.structural_stamp
    }

    pub(crate) fn selector_version(&self) -> u64 {
        self.selector_version
    }

    pub(crate) fn rules_version(&self) -> u64 {
        self.rules_version
    }

    pub(crate) fn beside_sheets_version(&self) -> u64 {
        self.beside_sheets_version
    }

    pub(crate) fn custom_style_version(&self) -> u64 {
        self.custom_style_version
    }

    pub(crate) fn inline_style_version(&self) -> u64 {
        self.inline_style_version
    }

    pub(crate) fn has_inline_content_visibility(&self) -> bool {
        self.has_inline_content_visibility
    }

    #[inline]
    pub(crate) fn has_bidi_content(&self) -> bool {
        self.has_bidi_content
    }

    #[inline]
    pub(crate) fn has_inline_scroll_timeline(&self) -> bool {
        self.has_inline_scroll_timeline
    }

    #[inline]
    pub(crate) fn has_quote_element(&self) -> bool {
        self.has_quote_element
    }

    #[inline]
    pub(crate) fn has_base_element(&self) -> bool {
        self.has_base_element
    }

    pub fn register_property(
        &mut self,
        name: &str,
        syntax: &str,
        inherits: bool,
        initial_value: Option<&str>,
    ) -> Result<(), crate::css::PropertyRegistrationError> {
        let registration =
            crate::css::parse_property_registration(name, syntax, inherits, initial_value)?;
        if self
            .registered_properties
            .iter()
            .any(|existing| existing.name == registration.name)
        {
            return Err(crate::css::PropertyRegistrationError::AlreadyRegistered);
        }
        self.registered_properties.push(registration);
        self.version += 1;
        self.selector_version = next_stamp();
        self.rules_version += 1;
        self.beside_sheets_version += 1;
        self.custom_style_version = next_stamp();
        Ok(())
    }

    pub fn registered_properties(&self) -> &[crate::css::PropertyRegistration] {
        &self.registered_properties
    }

    #[inline]
    pub(crate) fn has_registered_properties(&self) -> bool {
        !self.registered_properties.is_empty()
    }

    // the nonce a script last set, while the attribute is still the one it saw, else the
    // attribute's
    pub(crate) fn nonce(&self, node: NodeId) -> Option<&str> {
        let attribute = self.attribute(node, "nonce");
        match self.nonces.get(&node) {
            Some((nonce, seen)) if seen.as_deref() == attribute => Some(nonce),
            _ => attribute,
        }
    }

    pub(crate) fn set_nonce(&mut self, node: NodeId, nonce: String) {
        let attribute = self.attribute(node, "nonce").map(str::to_string);
        self.nonces.insert(node, (nonce, attribute));
    }

    pub(crate) fn set_picture_source(&mut self, image: NodeId, source: Option<NodeId>) {
        let before = match source {
            Some(source) => self.picture_sources.insert(image, source),
            None => self.picture_sources.remove(&image),
        };
        if before.is_none() && source.is_none() {
            return;
        }
        // the size is a hint in the cascade, as if it was written on the image
        self.write_beside_sheets(true);
        self.mark_attribute(image, "width");
        self.selector_version = next_stamp();
        self.note_selector_change(image, attribute_change("width", None, None));
    }

    pub(crate) fn picture_source(&self, image: NodeId) -> Option<NodeId> {
        self.picture_sources.get(&image).copied()
    }

    // the source that sizes a picture's image, which one without a size of its own does not
    pub(crate) fn size_source(&self, image: NodeId) -> Option<&Element> {
        let source = self.picture_source(image)?;
        let element = self.element(source)?;
        let sizes = element.attr("width").or(element.attr("height")).is_some();
        (sizes && self.parent(source) == self.parent(image)).then_some(element)
    }

    fn note_selector_change(&mut self, id: NodeId, changed: Box<[String]>) {
        const KEPT_CHANGES: usize = 4096;
        // one that came at this stamp is new to whoever asks later
        if self.data(id).is_some_and(|data| data.came == self.stamp) {
            return;
        }
        if self.selector_changes.len() == KEPT_CHANGES
            && let Some((stamp, ..)) = self.selector_changes.pop_front()
        {
            self.changes_lost = stamp;
        }
        self.selector_changes.push_back((self.stamp, id, changed));
    }

    // the attribute changes written after the stamp, or none where some are no longer known
    pub(crate) fn selector_changes_since(
        &self,
        stamp: u64,
    ) -> Option<impl Iterator<Item = (NodeId, &[String])>> {
        (self.changes_lost <= stamp).then(|| {
            self.selector_changes
                .iter()
                .rev()
                .take_while(move |(written, ..)| *written > stamp)
                .map(|(_, node, changed)| (*node, &changed[..]))
        })
    }

    // whether the tree is as it was at the stamp, and so are the attributes of these names on
    // all of its elements
    pub(crate) fn tree_stands_since(&self, stamp: u64, attributes: &[&str]) -> bool {
        self.structural_stamp <= stamp
            && (attributes.is_empty()
                || self
                    .selector_changes_since(stamp)
                    .is_some_and(|mut changes| {
                        changes.all(|(_, changed)| {
                            !changed
                                .iter()
                                .any(|key| key == "*" || attributes.contains(&key.as_str()))
                        })
                    }))
    }

    // whether the element had a child before the stamp that no write has touched since and that
    // :empty minds, so that it was not empty then and is not now
    fn stays_filled_since(&self, id: NodeId, stamp: u64) -> bool {
        self.children(id).iter().any(|&child| {
            self.data(child).is_some_and(|data| {
                data.written <= stamp
                    && match &data.kind {
                        NodeKind::Element(_) => true,
                        NodeKind::Text(text) => !text.is_empty(),
                        _ => false,
                    }
            })
        })
    }

    // the element a written node may have made empty or filled, where a selector asks: itself,
    // or the parent of a text node
    pub(crate) fn unversioned_subject(&self, id: NodeId, stamp: u64) -> Option<NodeId> {
        if self.is_element(id) {
            return Some(id);
        }
        self.parent(id)
            .filter(|&parent| !self.stays_filled_since(parent, stamp))
    }

    // the nodes in the tree and the shadow trees in it written after the stamp, in tree order,
    // found by following only the chains stamped as holding a write
    pub(crate) fn written_since(&self, stamp: u64) -> Written {
        let mut written = Written::default();
        let mut pending = vec![self.root.get()];
        while let Some(node) = pending.pop() {
            let Some(data) = self.data(node).filter(|data| data.written_within > stamp) else {
                continue;
            };
            if data.written > stamp {
                written.nodes.push(node);
            } else {
                if data.relisted > stamp {
                    match self.stays_filled_since(node, stamp) {
                        true => written.relisted.push(node),
                        false => written.nodes.push(node),
                    }
                }
                if data.attributed > stamp {
                    written.attributed.push(node);
                }
            }
            pending.extend(data.children.iter().rev().copied());
            if data.hosts {
                pending.extend(self.shadow_root(node));
            }
        }
        written
    }

    // the same for which rules apply; what lies below a placed node is not listed apart
    pub(crate) fn replaced_since(&self, stamp: u64) -> Replaced {
        let mut replaced = Replaced::default();
        let mut pending = vec![self.root.get()];
        while let Some(node) = pending.pop() {
            let Some(data) = self.data(node).filter(|data| data.written_within > stamp) else {
                continue;
            };
            if data.placed > stamp {
                replaced.placed.push(node);
                continue;
            }
            if data.relisted > stamp {
                replaced.relisted.push(node);
            }
            if data.written > stamp {
                replaced.own.push(node);
            }
            pending.extend(data.children.iter().copied());
            if data.hosts {
                pending.extend(self.shadow_root(node));
            }
        }
        replaced
    }

    // the head where nothing in it is of use to what is drawn elsewhere
    pub(crate) fn plain_head(&self) -> Option<NodeId> {
        const PLAIN: [&str; 7] = [
            "link", "meta", "noscript", "script", "style", "template", "title",
        ];
        let plain = |&child: &NodeId| {
            self.element(child)
                .is_none_or(|element| PLAIN.contains(&element.name.as_str()))
        };
        self.head()
            .filter(|&head| self.children(head).iter().all(plain))
    }

    // whether a layout reads the document as it did at the stamp but for the styles, whatever
    // the one node holds now
    pub(crate) fn reads_alike_since(&self, stamp: u64, but_for: Option<NodeId>) -> bool {
        let mut pending = vec![self.root.get()];
        while let Some(node) = pending.pop() {
            let written = |data: &&NodeData| data.written_within > stamp && but_for != Some(node);
            let Some(data) = self.data(node).filter(written) else {
                continue;
            };
            if data.laid_out > stamp {
                return false;
            }
            pending.extend(data.children.iter().copied());
            if data.hosts {
                pending.extend(self.shadow_root(node));
            }
        }
        true
    }

    // the elements with an attribute written since that tells nothing of what is in them but
    // through their styles
    pub(crate) fn written_alone_since(&self, stamp: u64) -> Vec<NodeId> {
        let Replaced { own, relisted, .. } = self.replaced_since(stamp);
        let relisted: crate::hashing::HashSet<NodeId> = relisted.into_iter().collect();
        let alone = own.into_iter().filter(|node| !relisted.contains(node));
        alone.collect()
    }

    // the stamp of the last write to the node or to one it lies in, its shadow hosts included,
    // that reached everything below, as putting it into the tree does
    pub(crate) fn last_placed_around(&self, node: NodeId) -> u64 {
        let mut last = 0;
        let mut around = Some(node);
        while let Some(data) = around.and_then(|node| self.data(node).map(|data| (node, data))) {
            let (node, data) = data;
            last = last.max(data.placed);
            around = data
                .parent
                .or_else(|| self.shadow_hosts.get(&node).map(|&(host, _)| host));
        }
        last
    }

    // whether a write after the stamp reaches what lies below the node, new children being
    // written themselves
    pub(crate) fn reaches_below_since(&self, node: NodeId, stamp: u64) -> bool {
        self.data(node).is_some_and(|data| {
            data.written > stamp
                || data.attributed > stamp
                || data.relisted > stamp && !self.stays_filled_since(node, stamp)
        })
    }

    pub(crate) fn identity(&self) -> u64 {
        self.identity.0.get()
    }

    fn is_character_data(&self, id: NodeId) -> bool {
        matches!(
            self.kind(id),
            Some(NodeKind::Text(_) | NodeKind::Comment(_))
        )
    }

    pub fn contains(&self, id: NodeId) -> bool {
        self.data(id).is_some()
    }

    pub fn kind(&self, id: NodeId) -> Option<&NodeKind> {
        self.data(id).map(|data| &data.kind)
    }

    pub fn element(&self, id: NodeId) -> Option<&Element> {
        match self.kind(id)? {
            NodeKind::Element(element) => Some(element),
            _ => None,
        }
    }

    pub fn element_mut(&mut self, id: NodeId) -> Option<&mut Element> {
        self.version += 1;
        self.selector_version = next_stamp();
        self.mark_written(id)?;
        self.structural_stamp = self.stamp;
        self.note_selector_change(id, Box::new(["*".to_string()]));
        // the caller can change the name through the returned reference
        self.element_ids.take();
        self.runtime_list_version += 1;
        self.runtime_candidates = None;
        self.has_images_or_media = true;
        self.has_select = true;
        self.has_auto_direction = true;
        match &mut self.data_mut(id)?.kind {
            NodeKind::Element(element) => Some(element),
            _ => None,
        }
    }

    pub fn is_element(&self, id: NodeId) -> bool {
        self.element(id).is_some()
    }

    pub fn is_text(&self, id: NodeId) -> bool {
        matches!(self.kind(id), Some(NodeKind::Text(_)))
    }

    // text of a Text node only
    pub fn text(&self, id: NodeId) -> Option<&str> {
        match self.kind(id)? {
            NodeKind::Text(text) => Some(text),
            _ => None,
        }
    }

    // data of a Text or Comment node
    pub fn character_data(&self, id: NodeId) -> Option<&str> {
        match self.kind(id)? {
            NodeKind::Text(text) | NodeKind::Comment(text) => Some(text),
            _ => None,
        }
    }

    // replaces all of a text or comment node's data, which collapses live boundaries in it
    // to its start
    fn record_character_data(&mut self, id: NodeId) {
        let mut interest = self.mutations.as_ref().map(|j| j.text).unwrap_or_default();
        for journal in self.content_journals.0.iter().filter_map(Weak::upgrade) {
            interest = interest.max(journal.borrow().text);
        }
        let old = match interest {
            TextChanges::Ignore => return,
            TextChanges::Record => String::new(),
            TextChanges::OldValue => self.character_data(id).unwrap().to_owned(),
        };
        self.record(id, Mutation::CharacterData { old });
    }

    pub fn set_character_data(&mut self, id: NodeId, data: String) -> bool {
        if self.live_ranges.0.is_empty() {
            let Some(current) = self.character_data(id) else {
                return false;
            };
            let unchanged = current == data;
            self.record_character_data(id);
            if unchanged {
                return true;
            }
            let bidi_text = !self.has_bidi_content && text_has_bidi_trigger(&data);
            match &mut self
                .data_mut(id)
                .expect("character data was read above")
                .kind
            {
                NodeKind::Text(text) => {
                    *text = data;
                    if bidi_text {
                        self.has_bidi_content = true;
                    }
                }
                NodeKind::Comment(text) => *text = data,
                _ => unreachable!("only character data has text"),
            }
            self.write_beside_sheets(!self.is_in_sheet(id));
            self.follow_direction(id);
            return true;
        }
        let length = self.node_length(id);
        self.replace_data(id, 0, length, &data)
    }

    // the DOM's replace data: count UTF-16 units at offset become data, and live boundaries
    // inside the replaced span move to its start while later ones shift
    pub(crate) fn append_character_data(&mut self, id: NodeId, data: &str) -> bool {
        if self.character_data(id).is_none() {
            return false;
        }
        self.record_character_data(id);
        if data.is_empty() {
            return true;
        }
        // live range boundaries at the previous end stay before the appended text
        let bidi = !self.has_bidi_content && text_has_bidi_trigger(data);
        match &mut self
            .data_mut(id)
            .expect("character data was read above")
            .kind
        {
            NodeKind::Text(text) => {
                text.push_str(data);
                self.has_bidi_content |= bidi;
            }
            NodeKind::Comment(text) => text.push_str(data),
            _ => unreachable!("only character data has text"),
        }
        self.write_beside_sheets(!self.is_in_sheet(id));
        self.follow_direction(id);
        true
    }

    pub fn replace_data(&mut self, id: NodeId, offset: usize, count: usize, data: &str) -> bool {
        let Some(current) = self.character_data(id) else {
            return false;
        };
        let units = current.encode_utf16().collect::<Vec<_>>();
        let offset = offset.min(units.len());
        let count = count.min(units.len() - offset);
        let mut replaced = String::from_utf16_lossy(&units[..offset]);
        replaced.push_str(data);
        replaced.push_str(&String::from_utf16_lossy(&units[offset + count..]));
        let unchanged = replaced == current;
        self.record_character_data(id);
        if !unchanged {
            let bidi_text = !self.has_bidi_content && text_has_bidi_trigger(&replaced);
            match &mut self
                .data_mut(id)
                .expect("character data was read above")
                .kind
            {
                NodeKind::Text(text) => {
                    *text = replaced;
                    if bidi_text {
                        self.has_bidi_content = true;
                    }
                }
                NodeKind::Comment(text) => *text = replaced,
                _ => unreachable!("only character data has text"),
            }
            self.write_beside_sheets(!self.is_in_sheet(id));
            self.follow_direction(id);
        }
        if !self.live_ranges.0.is_empty() {
            let inserted = data.encode_utf16().count();
            self.update_ranges(|_, boundary| {
                if boundary.node != id {
                    return;
                }
                if boundary.offset > offset + count {
                    boundary.offset = boundary.offset + inserted - count;
                } else if boundary.offset > offset {
                    boundary.offset = offset;
                }
            });
        }
        true
    }

    // the length a boundary offset is measured against: UTF-16 units of character data, or
    // the number of children
    pub fn node_length(&self, id: NodeId) -> usize {
        match self.character_data(id) {
            Some(data) => data.encode_utf16().count(),
            None => self.children(id).len(),
        }
    }

    // starts or stops recording mutations for observers
    pub fn observe_mutations(&mut self, observe: bool) {
        self.observe_changes(observe.then_some(TextChanges::OldValue));
    }

    pub(crate) fn observe_changes(&mut self, text: Option<TextChanges>) {
        if let Some(text) = text {
            self.mutations.get_or_insert_default().text = text;
        } else {
            self.mutations = None;
        }
    }

    pub(crate) fn content_journal(&mut self) -> Rc<RefCell<MutationJournal>> {
        let journal = Rc::new(RefCell::new(MutationJournal::default()));
        self.content_journals
            .0
            .retain(|weak| weak.strong_count() != 0);
        self.content_journals.0.push(Rc::downgrade(&journal));
        journal
    }

    pub(crate) fn records_mutations(&self) -> bool {
        !self.unrecorded
            && (self.mutations.is_some()
                || self.element_changes.is_some()
                || !self.content_journals.0.is_empty())
    }

    pub(crate) fn has_new_animations(&self) -> bool {
        !self.new_animations.is_empty()
    }

    pub(crate) fn take_new_animations(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.new_animations)
    }

    // writes what an animation shows in an attribute, which is no change the page made
    pub(crate) fn show_attribute(&mut self, id: NodeId, name: &str, value: Option<String>) {
        self.unrecorded = true;
        match value {
            Some(value) => self.set_attribute(id, name, value),
            None => self.remove_attribute(id, name),
        };
        self.unrecorded = false;
    }

    pub fn has_mutations(&self) -> bool {
        self.mutations
            .as_ref()
            .is_some_and(|journal| !journal.entries.is_empty())
    }

    pub fn take_mutations(&mut self) -> Vec<MutationEntry> {
        self.mutations
            .as_mut()
            .map(|journal| std::mem::take(&mut journal.entries))
            .unwrap_or_default()
    }

    pub fn record_element_changes(&mut self, record: bool) {
        match (record, &self.element_changes) {
            (true, None) => self.element_changes = Some(Vec::new()),
            (false, _) => self.element_changes = None,
            _ => {}
        }
    }

    pub fn take_element_changes(&mut self) -> Vec<MutationEntry> {
        self.take_element_reactions()
            .into_iter()
            .map(|(entry, _)| entry)
            .collect()
    }

    pub(crate) fn take_element_reactions(&mut self) -> Vec<(MutationEntry, bool)> {
        self.element_changes
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    fn record(&mut self, target: NodeId, mutation: Mutation) {
        if !self.records_mutations() {
            return;
        }
        let text = matches!(mutation, Mutation::CharacterData { .. });
        // lifecycle callbacks follow the host chain, mutation observers stay in their tree
        let ancestry = (!text && self.element_changes.is_some())
            .then(|| self.composed_ancestors(target).collect());
        if let (Some(ancestors), Some(changes)) = (ancestry, &mut self.element_changes) {
            if self.mutations.is_none() && self.content_journals.0.is_empty() {
                changes.push((
                    MutationEntry {
                        target,
                        ancestors,
                        mutation,
                    },
                    false,
                ));
                return;
            }
            changes.push((
                MutationEntry {
                    target,
                    ancestors,
                    mutation: mutation.clone(),
                },
                false,
            ));
        }
        let entry = MutationEntry {
            target,
            ancestors: self.ancestors(target).collect(),
            mutation,
        };
        self.content_journals.0.retain(|weak| {
            let Some(journal) = weak.upgrade() else {
                return false;
            };
            let mut journal = journal.borrow_mut();
            if !text || journal.text != TextChanges::Ignore {
                journal.entries.push(entry.clone());
            }
            true
        });
        if let Some(journal) = self.mutations.as_mut()
            && (!text || journal.text != TextChanges::Ignore)
        {
            journal.entries.push(entry);
        }
    }

    // changes an element through a closure, recording the attribute it touches
    pub fn edit_element<R>(
        &mut self,
        id: NodeId,
        attribute: &str,
        edit: impl FnOnce(&mut Element) -> R,
    ) -> Option<R> {
        let old = self.element(id)?.attr(attribute).map(str::to_string);
        if self.records_mutations() {
            self.record(
                id,
                Mutation::Attribute {
                    name: attribute.to_string(),
                    old: old.clone(),
                },
            );
        }
        // a refused style attribute reads as empty, so script edits start from nothing
        let unblocked = attribute == "style" && self.blocked_styles.remove(&id);
        let NodeKind::Element(element) = &mut self.slots[id.index()].node.as_mut()?.kind else {
            return None;
        };
        if unblocked {
            element.attrs.remove("style");
        }
        let old_id = if attribute != "id" && self.element_ids.get().is_some() {
            element.id_attr().map(str::to_owned)
        } else {
            None
        };
        let before = element.runtime_list();
        let independent = element.leaves_sheets_alone(attribute);
        let result = edit(element);
        if element.runtime_list() != before {
            self.runtime_list_version += 1;
            self.runtime_candidates = None;
            self.selector_version = next_stamp();
        }
        if let Some(index) = self.element_ids.get_mut() {
            let previous = if attribute == "id" { &old } else { &old_id };
            index.update(id, previous.as_deref(), element.id_attr());
        }
        self.has_images_or_media = self.has_images_or_media || element.is_image_or_media();
        self.has_select |= element.name == "select";
        // an edit that leaves the attribute as it was is one for observers to see and for
        // nothing else: frameworks set a class or a flag again on every update, and that
        // must not cost the styles and boxes kept for the page
        let new_value = element.attr(attribute);
        if unblocked || new_value != old.as_deref() {
            let custom_style = attribute == "style"
                && (unblocked
                    || old.as_deref().is_some_and(|value| value.contains("--"))
                    || new_value.is_some_and(|value| value.contains("--")));
            let mentions_cv = attribute == "style"
                && !self.has_inline_content_visibility
                && new_value.is_some_and(style_mentions_content_visibility);
            let mentions_timeline = attribute == "style"
                && !self.has_inline_scroll_timeline
                && new_value.is_some_and(style_mentions_scroll_timeline);
            let mentions_bidi = !self.has_bidi_content
                && ((attribute == "dir" && new_value.is_some())
                    || (attribute == "style" && new_value.is_some_and(style_mentions_bidi)));
            self.version += 1;
            if independent && element.leaves_sheets_alone(attribute) {
                self.sheet_independent_writes += 1;
            }
            let changed = (attribute != "style")
                .then(|| attribute_change(attribute, old.as_deref(), new_value));
            self.mark_attribute(id, attribute);
            if mentions_bidi {
                self.has_bidi_content = true;
            }
            if attribute == "style" {
                self.inline_style_version = next_stamp();
                if mentions_cv {
                    self.has_inline_content_visibility = true;
                }
                if mentions_timeline {
                    self.has_inline_scroll_timeline = true;
                }
            }
            if custom_style {
                self.custom_style_version = next_stamp();
            }
            if let Some(changed) = changed {
                self.selector_version = next_stamp();
                self.note_selector_change(id, changed);
            }
        }
        Some(result)
    }

    pub(crate) fn content_css(&self) -> &[String] {
        self.content_css
            .get(&self.root())
            .map_or(&[], Vec::as_slice)
    }

    pub(crate) fn set_content_css(&mut self, root: NodeId, sheets: Vec<String>) {
        self.content_css.insert(root, sheets);
    }

    pub(crate) fn content_security_policy(&self) -> &Rc<crate::csp::Policies> {
        if self.frame_policies.is_empty() {
            return &self.content_security_policy;
        }
        (self.frame_policies.get(&self.root.get())).unwrap_or(&self.content_security_policy)
    }

    // the policy of the document whose root this is, the page's own or a frame's
    pub(crate) fn policies_at(&self, root: NodeId) -> &Rc<crate::csp::Policies> {
        (self.frame_policies.get(&root)).unwrap_or(&self.content_security_policy)
    }

    // whether a base element may move the references of a document to this address
    pub(crate) fn permits_base(&self, root: NodeId, url: &str) -> bool {
        let policies = self.policies_at(root);
        policies.permits(policies.url(crate::csp::Directive::BaseUri, url, Default::default()))
    }

    // the policy for a freshly parsed document, which drops the style attributes it refuses
    pub(crate) fn set_content_security_policy(&mut self, policies: Rc<crate::csp::Policies>) {
        let blocked = std::mem::take(&mut self.blocked_styles);
        self.block_styles(self.root.get(), &policies, !blocked.is_empty());
        self.content_security_policy = policies;
    }

    // the policy of a frame's document, where that differs from the one it has
    pub(crate) fn set_frame_policy(&mut self, root: NodeId, policies: Rc<crate::csp::Policies>) {
        self.block_styles(root, &policies, false);
        self.frame_policies.insert(root, policies);
    }

    // with whether some that were blocked until now may not be any more
    fn block_styles(&mut self, root: NodeId, policies: &crate::csp::Policies, freed: bool) {
        let blocked = (self.descendants(root))
            .filter_map(|node| {
                let style = self.element(node)?.attr("style")?;
                let check = policies.inline(
                    crate::csp::Directive::StyleAttr,
                    style,
                    crate::csp::Initiator {
                        nonce: None,
                        parser_inserted: true,
                    },
                );
                (!policies.permits(check)).then_some(node)
            })
            .collect::<Vec<_>>();
        if blocked.is_empty() && !freed {
            return;
        }
        if !blocked.is_empty() {
            self.blocked_styles.extend(blocked);
            self.inline_style_version = next_stamp();
            self.custom_style_version = next_stamp();
        }
        // which style attributes apply is no node's own write
        self.selector_version = next_stamp();
        self.rules_version += 1;
        self.beside_sheets_version += 1;
    }

    pub(crate) fn style_blocked(&self, node: NodeId) -> bool {
        self.blocked_styles.contains(&node)
    }

    // a page and its frames share an arena, but each has its own referrer policy
    pub(crate) fn cached_meta_referrer(
        &self,
        root: NodeId,
        read: impl FnOnce() -> Option<&'static str>,
    ) -> Option<&'static str> {
        let mut cache = self.meta_referrers.borrow_mut();
        if cache.version != self.version {
            cache.roots.clear();
            cache.version = self.version;
        }
        *cache.roots.entry(root).or_insert_with(read)
    }

    // policies from <meta http-equiv="content-security-policy"> in the head
    pub(crate) fn meta_policies(&self) -> Vec<String> {
        self.meta_policies_of(self.root.get())
    }

    pub(crate) fn meta_policies_of(&self, root: NodeId) -> Vec<String> {
        let Some(head) = self.head_of(root) else {
            return Vec::new();
        };
        (self.element_children(head))
            .filter_map(|child| self.element(child))
            .filter(|element| {
                element.name == "meta"
                    && element.attr("http-equiv").is_some_and(|name| {
                        name.trim().eq_ignore_ascii_case("content-security-policy")
                    })
            })
            .filter_map(|element| element.attr("content").map(str::to_string))
            .collect()
    }

    // document color-scheme hint from the first <meta name="color-scheme"> in head
    // whether the head or anything in it was written after the stamp
    pub(crate) fn head_written_since(&self, stamp: u64) -> bool {
        let head = self.head().and_then(|head| self.data(head));
        head.is_none_or(|head| head.written_within > stamp)
    }

    pub(crate) fn meta_color_scheme(&self) -> Option<&str> {
        let root = self.document_element()?;
        let head = self
            .element_children(root)
            .find(|&child| self.element(child).is_some_and(|el| el.name == "head"))
            .unwrap_or(root);
        self.element_children(head)
            .filter_map(|child| self.element(child))
            .filter(|el| {
                el.name == "meta"
                    && el
                        .attr("name")
                        .is_some_and(|name| name.trim().eq_ignore_ascii_case("color-scheme"))
            })
            .filter_map(|el| el.attr("content").map(str::trim))
            .find(|value| !value.is_empty())
    }

    pub(crate) fn track_spot(&mut self, spot: &Rc<RefCell<LiveSpot>>) {
        let spots = &mut self.live_spots.0;
        spots.retain(|weak| weak.strong_count() != 0);
        spots.push(Rc::downgrade(spot));
    }

    // moves the iterators that are at a node about to go, or in it, to where they go on from
    fn leave_spots(&mut self, gone: NodeId) {
        if self.live_spots.0.is_empty() {
            return;
        }
        for spot in self.live_spots.0.iter().filter_map(Weak::upgrade) {
            let mut spot = spot.borrow_mut();
            if !self.is_inclusive_ancestor(gone, spot.node)
                || self.is_inclusive_ancestor(gone, spot.root)
            {
                continue;
            }
            if spot.before {
                let above = std::iter::once(gone).chain(self.ancestors(gone));
                let next = above
                    .take_while(|&node| node != spot.root)
                    .find_map(|node| self.sibling(node, true));
                if let Some(next) = next {
                    spot.node = next;
                    continue;
                }
                spot.before = false;
            }
            let last_within = |mut node: NodeId| {
                while let Some(&last) = self.children(node).last() {
                    node = last;
                }
                node
            };
            spot.node = match self.sibling(gone, false) {
                Some(previous) => last_within(previous),
                None => self.parent(gone).unwrap_or(spot.root),
            };
        }
        self.live_spots.0.retain(|weak| weak.strong_count() != 0);
    }

    pub fn track_range(&mut self, range: &SharedRange) {
        let ranges = &mut self.live_ranges.0;
        ranges.retain(|weak| weak.strong_count() != 0);
        if !ranges
            .iter()
            .any(|weak| std::ptr::eq(weak.as_ptr(), Rc::as_ptr(range)))
        {
            ranges.push(Rc::downgrade(range));
        }
    }

    // the boundary nodes of every live range, which keep detached trees from being freed
    pub fn range_nodes(&self) -> Vec<NodeId> {
        self.live_ranges
            .0
            .iter()
            .filter_map(Weak::upgrade)
            .flat_map(|range| {
                let range = *range.borrow();
                [range.start.node, range.end.node]
            })
            .collect()
    }

    fn update_ranges(&mut self, mut adjust: impl FnMut(&Self, &mut Boundary)) {
        self.live_ranges.0.retain(|weak| weak.strong_count() != 0);
        if self.live_ranges.0.is_empty() {
            return;
        }
        let ranges = self
            .live_ranges
            .0
            .iter()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        for range in ranges {
            let mut range = range.borrow_mut();
            adjust(self, &mut range.start);
            adjust(self, &mut range.end);
        }
    }

    // where one boundary point sits relative to another, or None across trees
    pub fn compare_boundaries(&self, left: Boundary, right: Boundary) -> Option<Ordering> {
        if self.tree_root(left.node) != self.tree_root(right.node) {
            return None;
        }
        if left.node == right.node {
            return Some(left.offset.cmp(&right.offset));
        }
        if self.tree_order(left.node, right.node) == Ordering::Greater {
            return self.compare_boundaries(right, left).map(Ordering::reverse);
        }
        if self.is_inclusive_ancestor(left.node, right.node) {
            let child = std::iter::once(right.node)
                .chain(self.ancestors(right.node))
                .find(|&node| self.parent(node) == Some(left.node))?;
            let index = self.index_in_parent(child)?;
            if index < left.offset {
                return Some(Ordering::Greater);
            }
        }
        Some(Ordering::Less)
    }

    // the flat UTF-16 position of a boundary in the document's text, for connected nodes
    pub fn boundary_text_position(&self, boundary: Boundary) -> Option<usize> {
        let node = boundary.node;
        if let Some(data) = self.character_data(node) {
            let start = self.node_text_offset(node)?;
            let inside = if self.is_text(node) {
                boundary.offset.min(data.encode_utf16().count())
            } else {
                0
            };
            return Some(start + inside);
        }
        match self.children(node).get(boundary.offset) {
            Some(&child) => self.node_text_offset(child),
            None => {
                Some(self.node_text_offset(node)? + self.text_content(node).encode_utf16().count())
            }
        }
    }

    // the DOM's normalize: drops empty text nodes and merges runs of adjacent ones, moving live
    // boundaries into the text that survives
    pub fn normalize(&mut self, root: NodeId) {
        let texts = self
            .descendants(root)
            .filter(|&node| self.is_text(node))
            .collect::<Vec<_>>();
        for node in texts {
            if self.parent(node).is_none() {
                continue;
            }
            let mut length = self.node_length(node);
            if length == 0 {
                self.remove(node);
                continue;
            }
            let mut run = Vec::new();
            let mut next = self.sibling(node, true);
            while let Some(current) = next.filter(|&current| self.is_text(current)) {
                run.push(current);
                next = self.sibling(current, true);
            }
            if run.is_empty() {
                continue;
            }
            let appended = run
                .iter()
                .filter_map(|&current| self.text(current))
                .collect::<String>();
            self.replace_data(node, length, 0, &appended);
            for &current in &run {
                let parent = self.parent(current);
                let index = self.index_in_parent(current);
                self.update_ranges(|_, boundary| {
                    if boundary.node == current {
                        *boundary = Boundary {
                            node,
                            offset: boundary.offset + length,
                        };
                    } else if Some(boundary.node) == parent && Some(boundary.offset) == index {
                        *boundary = Boundary {
                            node,
                            offset: length,
                        };
                    }
                });
                length += self.node_length(current);
            }
            for current in run {
                self.remove(current);
            }
        }
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.data(id)?.parent
    }

    pub fn parent_element(&self, id: NodeId) -> Option<NodeId> {
        self.parent(id).filter(|&parent| self.is_element(parent))
    }

    pub fn children(&self, id: NodeId) -> &[NodeId] {
        self.data(id).map_or(&[], |data| data.children.as_slice())
    }

    pub fn element_children(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        self.children(id)
            .iter()
            .copied()
            .filter(|&child| self.is_element(child))
    }

    fn known_child_index(&self, siblings: &[NodeId], id: NodeId) -> Option<usize> {
        let index = self.slots[id.index()].sibling_index.get() as usize;
        if siblings.get(index) == Some(&id) {
            Some(index)
        } else if siblings.last() == Some(&id) {
            Some(siblings.len() - 1)
        } else if siblings.first() == Some(&id) {
            Some(0)
        } else {
            None
        }
    }

    fn child_index_for_edit(&self, parent: NodeId, id: NodeId) -> Option<usize> {
        let siblings = self.children(parent);
        self.known_child_index(siblings, id)
            .or_else(|| siblings.iter().position(|&child| child == id))
    }

    // a shifted list repairs its positions on the next walk, never on a push or removal
    fn siblings_at(&self, id: NodeId) -> Option<(&[NodeId], usize)> {
        let siblings = self.children(self.parent(id)?);
        let index = self.known_child_index(siblings, id).or_else(|| {
            for (index, child) in siblings.iter().enumerate() {
                self.slots[child.index()].sibling_index.set(index as u32);
            }
            self.known_child_index(siblings, id)
        })?;
        Some((siblings, index))
    }

    pub fn index_in_parent(&self, id: NodeId) -> Option<usize> {
        self.siblings_at(id).map(|(_, index)| index)
    }

    pub fn sibling(&self, id: NodeId, next: bool) -> Option<NodeId> {
        let (siblings, index) = self.siblings_at(id)?;
        if next {
            siblings.get(index + 1).copied()
        } else {
            index.checked_sub(1).map(|previous| siblings[previous])
        }
    }

    pub fn element_sibling(&self, id: NodeId, next: bool) -> Option<NodeId> {
        let (siblings, index) = self.siblings_at(id)?;
        if next {
            siblings[index + 1..]
                .iter()
                .copied()
                .find(|&sibling| self.is_element(sibling))
        } else {
            siblings[..index]
                .iter()
                .rev()
                .copied()
                .find(|&sibling| self.is_element(sibling))
        }
    }

    // the parent chain, starting at the parent
    pub fn ancestors(&self, id: NodeId) -> Ancestors<'_> {
        Ancestors {
            document: self,
            next: self.parent(id),
        }
    }

    pub fn descendants(&self, id: NodeId) -> Descendants<'_> {
        Descendants {
            document: self,
            stack: vec![(self.children(id), 0)],
        }
    }

    pub fn is_inclusive_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        ancestor == node || self.ancestors(node).any(|candidate| candidate == ancestor)
    }

    pub fn common_ancestor(&self, left: NodeId, right: NodeId) -> Option<NodeId> {
        std::iter::once(left)
            .chain(self.ancestors(left))
            .find(|&candidate| self.is_inclusive_ancestor(candidate, right))
    }

    pub fn tree_root(&self, id: NodeId) -> NodeId {
        self.ancestors(id).last().unwrap_or(id)
    }

    // the root of the document a node is in, out of any shadow trees
    pub(crate) fn document_of(&self, node: NodeId) -> NodeId {
        let mut root = self.tree_root(node);
        while let Some((host, _)) = self.shadow_host(root) {
            root = self.tree_root(host);
        }
        root
    }

    pub(crate) fn set_source(
        &mut self,
        document: NodeId,
        encoding: Encoding,
        content_type: Option<Box<str>>,
    ) {
        if encoding != Encoding::Utf8 || content_type.is_some() {
            self.sources.insert(document, (encoding, content_type));
        }
    }

    pub(crate) fn encoding(&self, document: NodeId) -> Encoding {
        self.sources
            .get(&document)
            .map_or(Encoding::Utf8, |(encoding, _)| *encoding)
    }

    pub(crate) fn content_type(&self, document: NodeId) -> Option<&str> {
        self.sources.get(&document)?.1.as_deref()
    }

    pub(crate) fn is_quirky(&self, document: NodeId) -> bool {
        self.quirks_of(document) == Quirks::Full
    }

    pub(crate) fn quirks_of(&self, document: NodeId) -> Quirks {
        (self.quirks_documents.get(&document))
            .copied()
            .unwrap_or_default()
    }

    // connected through any number of shadow roots to their hosts, as the DOM's
    // shadow-including root defines it
    pub(crate) fn in_flat_tree(&self, mut node: NodeId) -> bool {
        if !self.has_shadow_roots() {
            return self.is_connected(node);
        }
        while node != self.root.get() {
            if let Some(parent) = self.parent(node) {
                if self.hosts_shadow(parent) {
                    let Some(slot) = self.assigned_slot(node) else {
                        return false;
                    };
                    node = slot;
                } else if self.elements_named(parent, "slot")
                    && !self.assigned_nodes(parent).is_empty()
                {
                    return false;
                } else {
                    node = parent;
                }
            } else if let Some((host, _)) = self.shadow_host(node) {
                node = host;
            } else {
                return false;
            }
        }
        true
    }

    pub fn is_connected(&self, id: NodeId) -> bool {
        self.contains(id) && self.shadow_including_root(id) == self.root.get()
    }

    pub fn shadow_including_root(&self, id: NodeId) -> NodeId {
        let mut root = self.tree_root(id);
        while let Some(&(host, _)) = self.shadow_hosts.get(&root) {
            root = self.tree_root(host);
        }
        root
    }

    // a host's shadow root, with whether it is open
    pub fn attach_shadow(&mut self, host: NodeId, open: bool) -> Option<NodeId> {
        if self.element(host).is_none() || self.shadow_roots.contains_key(&host) {
            return None;
        }
        let root = self.allocate_inner(NodeKind::Fragment, false);
        self.selector_version = next_stamp();
        self.shadow_roots.insert(host, root);
        self.shadow_hosts.insert(root, (host, open));
        self.data_mut(host)?.hosts = true;
        Some(root)
    }

    pub fn has_shadow_roots(&self) -> bool {
        !self.shadow_roots.is_empty()
    }

    // the elements that host a shadow tree, in the tree or out of it
    pub(crate) fn hosts(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.shadow_roots.keys().copied()
    }

    pub fn shadow_root(&self, host: NodeId) -> Option<NodeId> {
        if self.shadow_roots.is_empty() {
            return None;
        }
        self.shadow_roots.get(&host).copied()
    }

    // the host of a shadow root and whether the root is open
    pub fn shadow_host(&self, root: NodeId) -> Option<(NodeId, bool)> {
        self.shadow_hosts.get(&root).copied()
    }

    // how many shadow boundaries lie between node's tree and the document root
    pub(crate) fn shadow_depth(&self, node: NodeId) -> u32 {
        if !self.has_shadow_roots() {
            return 0;
        }
        let mut depth = 0_u32;
        let mut root = self.tree_root(node);
        while let Some((host, _)) = self.shadow_host(root) {
            depth += 1;
            root = self.tree_root(host);
        }
        depth
    }

    // parses an element's exportparts attribute into (inner_name, outer_name) pairs
    pub(crate) fn exportparts_mappings(element: &Element) -> Vec<(&str, &str)> {
        let Some(raw) = element.attr("exportparts") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in raw.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            if let Some((left, right)) = entry.split_once(':') {
                let inner = left.trim();
                let outer = right.trim();
                if !inner.is_empty()
                    && !outer.is_empty()
                    && !inner.contains(char::is_whitespace)
                    && !outer.contains(char::is_whitespace)
                    && !outer.contains(':')
                {
                    out.push((inner, outer));
                }
            } else if !entry.contains(char::is_whitespace) {
                out.push((entry, entry));
            }
        }
        out
    }

    // the parent, or the host for a shadow root, which events and inheritance follow
    pub fn composed_parent(&self, id: NodeId) -> Option<NodeId> {
        self.parent(id)
            .or_else(|| self.shadow_host(id).map(|(host, _)| host))
    }

    // where an event goes next: a slotted node's slot, a shadow root's host, or the parent
    pub fn event_parent(&self, id: NodeId) -> Option<NodeId> {
        if self.has_shadow_roots()
            && let Some(slot) = self.assigned_slot(id)
        {
            return Some(slot);
        }
        self.composed_parent(id)
    }

    // the nodes an element inherits from, nearest first
    pub(crate) fn event_ancestors(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(self.event_parent(id), |&above| self.event_parent(above))
    }

    pub(crate) fn is_slottable(&self, node: NodeId) -> bool {
        self.is_element(node) || self.is_text(node)
    }

    fn with_slots<R>(&self, root: NodeId, read: impl FnOnce(&SlotIndex) -> R) -> R {
        let mut slots = self.shadow_slots.borrow_mut();
        if slots.version != self.version {
            slots.roots.clear();
            slots.version = self.version;
        }
        let index = slots.roots.entry(root).or_insert_with(|| {
            let mut index = SlotIndex::default();
            for node in self.descendants(root) {
                if self.elements_named(node, "slot") {
                    let name = self.attribute(node, "name").unwrap_or_default();
                    index.names.entry(name.to_string()).or_insert(node);
                }
            }
            index
        });
        read(index)
    }

    pub(crate) fn slot_named(&self, root: NodeId, name: &str) -> Option<NodeId> {
        self.with_slots(root, |slots| slots.names.get(name).copied())
    }

    pub fn assigned_slot(&self, node: NodeId) -> Option<NodeId> {
        let root = self.shadow_root(self.parent(node)?)?;
        if !self.is_slottable(node) {
            return None;
        }
        self.slot_named(root, self.attribute(node, "slot").unwrap_or_default())
    }

    pub fn assigned_nodes(&self, slot: NodeId) -> Vec<NodeId> {
        let root = self.tree_root(slot);
        let Some((host, _)) = self.shadow_host(root) else {
            return Vec::new();
        };
        self.with_slots(root, |slots| {
            let children = slots.children.get_or_init(|| {
                let mut children = HashMap::<NodeId, Vec<NodeId>>::default();
                for &child in self.children(host) {
                    if self.is_slottable(child) {
                        let name = self.attribute(child, "slot").unwrap_or_default();
                        if let Some(&target) = slots.names.get(name) {
                            children.entry(target).or_default().push(child);
                        }
                    }
                }
                children
            });
            children.get(&slot).cloned().unwrap_or_default()
        })
    }

    pub(crate) fn flattened_slot_nodes(&self, slot: NodeId) -> Vec<NodeId> {
        if self.shadow_host(self.tree_root(slot)).is_none() {
            return Vec::new();
        }
        let mut nodes = Vec::new();
        let mut pending = vec![slot];
        while let Some(node) = pending.pop() {
            if self.elements_named(node, "slot") && self.shadow_host(self.tree_root(node)).is_some()
            {
                pending.extend(self.flat_children(node).iter().rev().copied());
            } else if self.is_slottable(node) {
                nodes.push(node);
            }
        }
        nodes
    }

    // the children a box is built from: a host shows its shadow tree, and a slot shows the
    // nodes assigned to it, or its own children when nothing is
    pub fn flat_children(&self, id: NodeId) -> std::borrow::Cow<'_, [NodeId]> {
        if let Some(root) = self.shadow_root(id) {
            return self.children(root).into();
        }
        let is_slot = self
            .element(id)
            .is_some_and(|element| element.name == "slot");
        if is_slot && self.shadow_host(self.tree_root(id)).is_some() {
            let assigned = self.assigned_nodes(id);
            if !assigned.is_empty() {
                return assigned.into();
            }
        }
        self.children(id).into()
    }

    // the text of the style elements directly inside a shadow root
    pub fn shadow_style_text(&self, root: NodeId) -> String {
        let policies = &self.content_security_policy;
        self.children(root)
            .iter()
            .filter_map(|&child| {
                self.element(child)
                    .filter(|element| element.name == "style")?;
                if self.disabled_sheets.contains(&child) {
                    return None;
                }
                if let Some(text) = self.cssom_text(child) {
                    return Some(text);
                }
                let text = Rc::<str>::from(self.text_content(child));
                let check = policies.inline(
                    crate::csp::Directive::StyleElem,
                    &text,
                    crate::csp::Initiator {
                        nonce: self.nonce(child),
                        parser_inserted: false,
                    },
                );
                policies.permits(check).then_some(text)
            })
            .chain(
                self.adopted_sheets
                    .get(&root)
                    .into_iter()
                    .flatten()
                    .cloned(),
            )
            .collect::<Vec<_>>()
            .join("\n")
    }

    // the rules script set on a style element's sheet, while its text is still what they came from
    pub(crate) fn cssom_rules(&self, node: NodeId) -> Option<&Vec<String>> {
        self.scripted_rules(node).map(|scripted| &scripted.rules)
    }

    // the same as one text
    pub(crate) fn cssom_text(&self, node: NodeId) -> Option<Rc<str>> {
        let scripted = self.scripted_rules(node)?;
        let joined = || scripted.rules.join("\n").into();
        Some(scripted.joined.get_or_init(joined).clone())
    }

    fn scripted_rules(&self, node: NodeId) -> Option<&ScriptedRules> {
        let scripted = self.sheet_rules.get(&node)?;
        (self.text_content(node) == scripted.from).then_some(scripted)
    }

    pub(crate) fn set_cssom_rules(&mut self, node: NodeId, rules: Vec<String>) {
        let scripted = ScriptedRules {
            from: self.text_content(node),
            rules,
            joined: std::cell::OnceCell::new(),
        };
        self.sheet_rules.insert(node, scripted);
        self.note_sheets_changed(node);
    }

    // puts one rule among those a script has written already, and says whether there were any
    pub(crate) fn insert_cssom_rule(&mut self, node: NodeId, index: usize, rule: &str) -> bool {
        let text = self.text_content(node);
        let scripted = self.sheet_rules.get_mut(&node);
        let Some(scripted) = scripted.filter(|scripted| scripted.from == text) else {
            return false;
        };
        scripted.rules.insert(index, rule.to_string());
        scripted.joined.take();
        self.note_sheets_changed(node);
        true
    }

    // a shadow tree's own sheets reach no further than its host and are read again once the
    // tree is written, while the page's reach everything
    fn note_sheets_changed(&mut self, node: NodeId) {
        self.version += 1;
        self.selector_version = next_stamp();
        if self.shadow_host(self.tree_root(node)).is_some() {
            self.mark_written(node);
        } else {
            self.rules_version += 1;
        }
    }

    pub(crate) fn set_adopted_sheets(&mut self, root: NodeId, sheets: Vec<Rc<str>>) {
        let last = self.adopted_sheets.get(&root);
        if last.map_or(&[][..], Vec::as_slice) == sheets {
            return;
        }
        if sheets.is_empty() {
            self.adopted_sheets.remove(&root);
        } else {
            self.adopted_sheets.insert(root, sheets);
        }
        self.note_sheets_changed(root);
    }

    pub(crate) fn set_sheet_disabled(&mut self, node: NodeId, disabled: bool) {
        let changed = if disabled {
            let removed = self.enabled_sheets.remove(&node);
            self.disabled_sheets.insert(node) || removed
        } else {
            let removed = self.disabled_sheets.remove(&node);
            self.enabled_sheets.insert(node) || removed
        };
        if changed {
            self.version += 1;
            self.selector_version = next_stamp();
            self.rules_version += 1;
        }
    }

    pub(crate) fn script_fonts(&self) -> (&[ScriptFont], u64) {
        (&self.script_fonts, self.script_fonts_stamp)
    }

    // the faces document.fonts holds now, which the next layout's font set takes up
    pub(crate) fn set_script_fonts(&mut self, fonts: Vec<ScriptFont>) {
        self.script_fonts = fonts;
        self.script_fonts_stamp += 1;
        self.version += 1;
        self.rules_version += 1;
    }

    // a link's disabled property reflects its attribute, unlike the CSSStyleSheet's flag,
    // which is also set for initially inactive named stylesheets
    pub(crate) fn sheet_owner_disabled(&self, node: NodeId) -> bool {
        if self.element(node).is_some_and(|el| el.name == "style") {
            self.sheet_disabled(node)
        } else {
            self.attribute(node, "disabled").is_some()
        }
    }

    // The first non-alternate, enabled named sheet establishes the document's preferred
    // set. The name persists through later CSSOM enable/disable operations.
    pub(crate) fn prepare_stylesheet_set(&self, sheets: &[(NodeId, StylesheetSource)]) {
        let root = self.root.get();
        if self.preferred_sheet_titles.borrow().contains_key(&root) {
            return;
        }
        for &(node, _) in sheets {
            let Some(title) = self.sheet_set_title(node) else {
                continue;
            };
            let alternate = self.attribute(node, "rel").is_some_and(|rel| {
                rel.split_ascii_whitespace()
                    .any(|token| token.eq_ignore_ascii_case("alternate"))
            });
            if !alternate && self.attribute(node, "disabled").is_none() {
                self.preferred_sheet_titles
                    .borrow_mut()
                    .insert(root, title.to_owned());
                return;
            }
        }
    }

    fn sheet_set_title(&self, node: NodeId) -> Option<&str> {
        // A shadow sheet does not belong to a page's named sheet set.
        let title = self
            .attribute(node, "title")
            .filter(|title| !title.is_empty())?;
        (self.tree_root(node) == self.root.get()).then_some(title)
    }

    // A caller gathering all sheets has already established the preferred set.
    pub(crate) fn sheet_disabled_in_set(&self, node: NodeId) -> bool {
        if self.disabled_sheets.contains(&node) {
            return true;
        }
        if self.enabled_sheets.contains(&node) {
            return false;
        }
        if self
            .element(node)
            .is_some_and(|el| el.name == "link" && el.attr("disabled").is_some())
        {
            return true;
        }
        self.sheet_set_title(node).is_some_and(|title| {
            (self.preferred_sheet_titles.borrow().get(&self.root.get()))
                .is_none_or(|preferred| preferred != title)
        })
    }

    pub(crate) fn sheet_disabled(&self, node: NodeId) -> bool {
        if self.sheet_set_title(node).is_some()
            && !(self.preferred_sheet_titles.borrow()).contains_key(&self.root.get())
        {
            self.prepare_stylesheet_set(&self.stylesheet_elements());
        }
        self.sheet_disabled_in_set(node)
    }

    // document order of two nodes in one tree; nodes in different trees order by id
    pub fn tree_order(&self, left: NodeId, right: NodeId) -> Ordering {
        if left == right {
            return Ordering::Equal;
        }
        let chain = |node: NodeId| {
            let mut chain = std::iter::once(node)
                .chain(self.ancestors(node))
                .collect::<Vec<_>>();
            chain.reverse();
            chain
        };
        let (left_chain, right_chain) = (chain(left), chain(right));
        if left_chain[0] != right_chain[0] {
            return left_chain[0].cmp(&right_chain[0]);
        }
        let shared = left_chain
            .iter()
            .zip(&right_chain)
            .take_while(|(a, b)| a == b)
            .count();
        match (left_chain.get(shared), right_chain.get(shared)) {
            (None, _) => Ordering::Less,
            (_, None) => Ordering::Greater,
            (Some(&a), Some(&b)) => self.index_in_parent(a).cmp(&self.index_in_parent(b)),
        }
    }

    pub fn template_content(&self, id: NodeId) -> Option<NodeId> {
        if self.template_contents.is_empty() {
            return None;
        }
        self.template_contents.get(&id).copied()
    }

    fn template_of(&self, content: NodeId) -> Option<NodeId> {
        if !matches!(self.kind(content), Some(NodeKind::Fragment)) {
            return None;
        }
        self.template_contents
            .iter()
            .find_map(|(&template, &held)| (held == content).then_some(template))
    }

    // the template content of a template element, created on first use for scripted templates
    pub fn ensure_template_content(&mut self, id: NodeId) -> Option<NodeId> {
        if let Some(content) = self.template_content(id) {
            return Some(content);
        }
        if self.element(id)?.name != "template" {
            return None;
        }
        let content = self.allocate_inner(NodeKind::Fragment, false);
        self.hold_template_content(id, content);
        Some(content)
    }

    fn hold_template_content(&mut self, template: NodeId, content: NodeId) {
        self.template_contents.insert(template, content);
        self.pageless_trees.insert(content);
    }

    pub(crate) fn is_pageless(&self, id: NodeId) -> bool {
        !self.pageless_trees.is_empty()
            && self
                .pageless_trees
                .contains(&self.shadow_including_root(id))
    }

    pub(crate) fn take_page(&mut self, root: NodeId) {
        self.pageless_trees.insert(root);
    }

    // what importNode and adoptNode do to a tree of no parent, whose templates keep what they hold
    pub(crate) fn give_page(&mut self, root: NodeId) {
        self.pageless_trees.remove(&root);
    }

    pub(crate) fn take_page_arrivals(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.page_arrivals)
    }

    pub fn document_element(&self) -> Option<NodeId> {
        self.document_element_of(self.root.get())
    }

    // whether the document lays out the way old browsers did
    pub(crate) fn quirks(&self) -> bool {
        self.is_quirky(self.root.get())
    }

    // whether a line is as high as what is on it and not as its block says, which pages of the
    // time between the old browsers and the standards expect too
    pub(crate) fn quirky_lines(&self) -> bool {
        self.quirks_of(self.root.get()) != Quirks::None
    }

    pub(crate) fn set_quirks(&mut self, document: NodeId, quirks: Quirks) {
        if quirks == Quirks::None {
            self.quirks_documents.remove(&document);
        } else {
            self.quirks_documents.insert(document, quirks);
        }
    }

    // the same parts of any document node, such as one DOMParser made
    pub fn document_element_of(&self, document: NodeId) -> Option<NodeId> {
        self.element_children(document).next()
    }

    fn document_child_named(&self, document: NodeId, name: &str) -> Option<NodeId> {
        let html = self.document_element_of(document)?;
        self.element_children(html).find(|&child| {
            self.element(child)
                .is_some_and(|element| element.name == name)
        })
    }

    pub fn body(&self) -> Option<NodeId> {
        self.body_of(self.root.get())
    }

    pub fn body_of(&self, document: NodeId) -> Option<NodeId> {
        self.document_child_named(document, "body")
    }

    pub fn head(&self) -> Option<NodeId> {
        self.head_of(self.root.get())
    }

    pub fn head_of(&self, document: NodeId) -> Option<NodeId> {
        self.document_child_named(document, "head")
    }

    // whether markup may hold a node in the head without ending it
    pub(crate) fn belongs_in_head(&self, id: NodeId) -> bool {
        match self.kind(id) {
            Some(NodeKind::Element(element)) => {
                element.namespace == Namespace::Html
                    && matches!(
                        element.name.as_str(),
                        "base"
                            | "basefont"
                            | "bgsound"
                            | "link"
                            | "meta"
                            | "noframes"
                            | "noscript"
                            | "script"
                            | "style"
                            | "template"
                            | "title"
                    )
            }
            Some(NodeKind::Text(text)) => text.trim_ascii().is_empty(),
            _ => true,
        }
    }

    pub fn title(&self) -> Option<String> {
        self.title_of(self.root.get())
    }

    pub(crate) fn svg_document_root(&self, document: NodeId) -> Option<NodeId> {
        self.document_element_of(document).filter(|&node| {
            self.element(node)
                .is_some_and(|e| e.namespace == Namespace::Svg && e.name == "svg")
        })
    }

    pub(crate) fn title_element(&self, document: NodeId) -> Option<NodeId> {
        if let Some(svg) = self.svg_document_root(document) {
            return self.element_children(svg).find(|&node| {
                self.element(node)
                    .is_some_and(|e| e.namespace == Namespace::Svg && e.name == "title")
            });
        }
        if !self.has_html_title {
            return None;
        }
        self.descendants(document).find(|&node| {
            self.element(node)
                .is_some_and(|e| e.namespace == Namespace::Html && e.name == "title")
        })
    }

    pub fn title_of(&self, document: NodeId) -> Option<String> {
        let title = self.title_element(document)?;
        let text: String = self
            .children(title)
            .iter()
            .filter_map(|&node| self.text(node))
            .collect();
        let title = text.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
        (!title.is_empty()).then_some(title)
    }

    pub fn create_element(&mut self, name: &str) -> NodeId {
        self.allocate(NodeKind::Element(Element::new(name)))
    }

    pub fn create_element_ns(&mut self, namespace: Namespace, name: &str) -> NodeId {
        let name = if namespace == Namespace::Html {
            name.to_ascii_lowercase()
        } else {
            name.to_string()
        };
        self.allocate(NodeKind::Element(Element {
            name,
            namespace,
            attrs: Attributes::new(),
        }))
    }

    pub fn create_text(&mut self, data: impl Into<String>) -> NodeId {
        self.allocate(NodeKind::Text(data.into()))
    }

    pub fn create_comment(&mut self, data: impl Into<String>) -> NodeId {
        self.allocate(NodeKind::Comment(data.into()))
    }

    pub fn create_doctype(&mut self, doctype: Doctype) -> NodeId {
        self.allocate(NodeKind::Doctype(doctype))
    }

    pub fn doctype_of(&self, document: NodeId) -> Option<NodeId> {
        let is_doctype = |id: &NodeId| matches!(self.kind(*id), Some(NodeKind::Doctype(_)));
        self.children(document).iter().copied().find(is_doctype)
    }

    pub fn create_fragment(&mut self) -> NodeId {
        self.allocate(NodeKind::Fragment)
    }

    pub fn adopt_element(&mut self, element: Element) -> NodeId {
        self.allocate(NodeKind::Element(element))
    }

    fn can_have_children(&self, id: NodeId) -> bool {
        matches!(
            self.kind(id),
            Some(NodeKind::Document | NodeKind::Element(_) | NodeKind::Fragment)
        )
    }

    // inserts a node, or the children of a fragment, before the reference or at the end;
    // returns the nodes that were inserted
    pub fn insert_before(
        &mut self,
        parent: NodeId,
        node: NodeId,
        reference: Option<NodeId>,
    ) -> Result<Vec<NodeId>, DomError> {
        self.validate_insertion(parent, node, reference)?;
        self.insert_validated(parent, node, reference, true)
    }

    pub(crate) fn replace_child(
        &mut self,
        parent: NodeId,
        node: NodeId,
        old: NodeId,
    ) -> Result<Vec<NodeId>, DomError> {
        self.validate_replacement(parent, node, old)?;
        if old == node {
            return self.insert_validated(parent, node, Some(old), true);
        }
        self.detach_raw(node);
        let previous = self.sibling(old, false);
        let next = self.sibling(old, true);
        self.detach_recorded(old, false);
        self.orphans.push(old);
        let added = self.insert_validated(parent, node, next, false)?;
        if self.records_mutations() {
            self.record(
                parent,
                Mutation::ChildList {
                    added: added.clone(),
                    removed: vec![old],
                    previous,
                    next,
                },
            );
        }
        Ok(added)
    }

    pub(crate) fn move_before(
        &mut self,
        parent: NodeId,
        node: NodeId,
        reference: Option<NodeId>,
    ) -> Result<Vec<NodeId>, DomError> {
        if self.parent(node).is_none()
            || self.shadow_including_root(node) != self.shadow_including_root(parent)
            || self
                .composed_ancestors(parent)
                .any(|ancestor| ancestor == node)
        {
            return Err(DomError::HierarchyRequest);
        }
        let start = self.element_changes.as_ref().map_or(0, Vec::len);
        let inserted = self.insert_before(parent, node, reference)?;
        if let Some(changes) = &mut self.element_changes {
            for (_, moved) in &mut changes[start..] {
                *moved = true;
            }
        }
        Ok(inserted)
    }

    pub(crate) fn replace_all(
        &mut self,
        parent: NodeId,
        node: Option<NodeId>,
    ) -> Result<Vec<NodeId>, DomError> {
        if let Some(node) = node {
            self.validate_insertion(parent, node, None)?;
            // keep the source ancestors for a move out of a subtree about to be detached
            if let Some(source) = self.parent(node)
                && source != parent
                && self.is_inclusive_ancestor(parent, source)
            {
                self.detach_raw(node);
            }
        }
        let removed = self.children(parent).to_vec();
        let detach = |document: &mut Self, child| {
            document.detach_recorded(child, false);
            document.orphans.push(child);
        };
        if self.has_shadow_roots() {
            for &child in &removed {
                detach(self, child);
            }
        } else {
            for &child in removed.iter().rev() {
                detach(self, child);
            }
        }
        let added = match node {
            Some(node) => self.insert_validated(parent, node, None, false)?,
            None => Vec::new(),
        };
        if (!removed.is_empty() || !added.is_empty()) && self.records_mutations() {
            self.record(
                parent,
                Mutation::ChildList {
                    added: added.clone(),
                    removed,
                    previous: None,
                    next: None,
                },
            );
        }
        Ok(added)
    }

    fn insert_validated(
        &mut self,
        parent: NodeId,
        node: NodeId,
        reference: Option<NodeId>,
        record: bool,
    ) -> Result<Vec<NodeId>, DomError> {
        let from_fragment = matches!(self.kind(node), Some(NodeKind::Fragment));
        let arrives = self.is_pageless(node) && !self.is_pageless(parent);
        let inserted = if from_fragment {
            self.listing_mut(node)
                .map(|data| std::mem::take(&mut data.children))
                .unwrap_or_default()
        } else {
            vec![node]
        };
        let reference = match reference {
            Some(reference) if inserted.contains(&reference) => {
                let mut candidate = self.sibling(reference, true);
                while let Some(next) = candidate {
                    if !inserted.contains(&next) {
                        break;
                    }
                    candidate = self.sibling(next, true);
                }
                candidate
            }
            other => other,
        };
        // detach fragment children in one batch to avoid O(n^2) remove(0) shifts
        if from_fragment {
            if !inserted.is_empty() {
                for spot in self.live_spots.0.iter().filter_map(Weak::upgrade) {
                    let mut spot = spot.borrow_mut();
                    if spot.root == node {
                        (spot.node, spot.before) = (node, false);
                    }
                }
                if !self.live_ranges.0.is_empty() {
                    let removed: crate::hashing::HashSet<NodeId> =
                        inserted.iter().copied().collect();
                    self.update_ranges(|document, boundary| {
                        let mut cur = Some(boundary.node);
                        while let Some(id) = cur {
                            if removed.contains(&id) {
                                *boundary = Boundary { node, offset: 0 };
                                return;
                            }
                            cur = document.data(id).and_then(|d| d.parent);
                        }
                        if boundary.node == node {
                            boundary.offset = 0;
                        }
                    });
                }
                if self.records_mutations() {
                    self.record(
                        node,
                        Mutation::ChildList {
                            added: Vec::new(),
                            removed: inserted.clone(),
                            previous: None,
                            next: None,
                        },
                    );
                }
                self.deal_out_anew(node, &inserted);
                if !self.frame_hosts.is_empty() {
                    let removed: crate::hashing::HashSet<NodeId> = inserted
                        .iter()
                        .copied()
                        .filter(|&id| !self.is_character_data(id))
                        .collect();
                    if !removed.is_empty() {
                        let mut hosts = std::mem::take(&mut self.frame_hosts);
                        hosts.retain(|&host| !removed.contains(&self.shadow_including_root(host)));
                        self.frame_hosts = hosts;
                    }
                }
            }
        } else {
            for &child in &inserted {
                self.detach_recorded(child, true);
                self.pageless_trees.remove(&child);
            }
        }
        if arrives {
            self.page_arrivals.extend(&inserted);
        }
        let index = match reference {
            Some(reference) => self
                .child_index_for_edit(parent, reference)
                .ok_or(DomError::NotFound)?,
            None => self.children(parent).len(),
        };
        if !inserted.is_empty() {
            let stamp = self.writing_stamp();
            // fragment was already stamped by listing_mut above and cannot host a shadow tree
            let frag_stamped = from_fragment
                && self
                    .data(node)
                    .is_some_and(|d| d.written_within == stamp && !d.hosts);
            if frag_stamped {
                for (offset, &child) in inserted.iter().enumerate() {
                    if let Some(slot) = self.slots.get_mut(child.index())
                        && slot.generation == child.generation()
                        && let Some(data) = slot.node.as_mut()
                    {
                        debug_assert_eq!(data.parent, Some(node));
                        data.written = stamp;
                        data.placed = stamp;
                        data.laid_out = stamp;
                        data.written_within = stamp;
                        data.came = stamp;
                        data.parent = Some(parent);
                        slot.sibling_index.set((index + offset) as u32);
                    }
                }
            } else {
                for (offset, &child) in inserted.iter().enumerate() {
                    if let Some(data) = self.data_mut(child) {
                        data.came = data.placed;
                        data.parent = Some(parent);
                        self.slots[child.index()]
                            .sibling_index
                            .set((index + offset) as u32);
                    }
                }
            }
        }
        if let Some(data) = self.listing_mut(parent) {
            if index == data.children.len() {
                data.children.extend_from_slice(&inserted);
            } else {
                data.children.splice(index..index, inserted.iter().copied());
                let next = index + inserted.len();
                let anchor = data.children[next];
                self.slots[anchor.index()].sibling_index.set(next as u32);
            }
            for (offset, &child) in inserted.iter().enumerate() {
                self.note_child_move(parent, child, index + offset, true);
            }
        }
        self.deal_out_anew(parent, &inserted);
        let count = inserted.len();
        if record && !inserted.is_empty() && self.records_mutations() {
            let siblings = self.children(parent);
            let previous = index.checked_sub(1).map(|previous| siblings[previous]);
            let next = siblings.get(index + count).copied();
            self.record(
                parent,
                Mutation::ChildList {
                    added: inserted.clone(),
                    removed: Vec::new(),
                    previous,
                    next,
                },
            );
        }
        self.update_ranges(|_, boundary| {
            if boundary.node == parent && boundary.offset > index {
                boundary.offset += count;
            }
        });
        let beside =
            !self.is_in_sheet(parent) && !inserted.iter().any(|&node| self.may_hold_sheets(node));
        self.write_beside_sheets(beside);
        if inserted.iter().any(|&node| !self.is_character_data(node)) {
            self.selector_version = next_stamp();
            self.structural_stamp = self.stamp;
        }
        self.follow_direction_of(parent, &inserted);
        Ok(inserted)
    }

    // the checks insert_before makes before it changes anything
    pub fn validate_insertion(
        &self,
        parent: NodeId,
        node: NodeId,
        reference: Option<NodeId>,
    ) -> Result<(), DomError> {
        if !self.can_have_children(parent)
            || !self.contains(node)
            || matches!(self.kind(node), Some(NodeKind::Document))
            || self.encloses(node, parent)
        {
            return Err(DomError::HierarchyRequest);
        }
        if let Some(reference) = reference
            && self.parent(reference) != Some(parent)
        {
            return Err(DomError::NotFound);
        }
        self.validate_document_child(parent, node, reference, None)
    }

    // the same for a node taking the place of another
    pub fn validate_replacement(
        &self,
        parent: NodeId,
        node: NodeId,
        old: NodeId,
    ) -> Result<(), DomError> {
        match self.validate_insertion(parent, node, Some(old)) {
            Err(DomError::DocumentHierarchy(_)) | Ok(()) => {}
            refused => return refused,
        }
        self.validate_document_child(parent, node, self.sibling(old, true), Some(old))
    }

    // a document has at most one doctype and after it one element, and no text; what is about to
    // be replaced counts for neither
    fn validate_document_child(
        &self,
        parent: NodeId,
        node: NodeId,
        reference: Option<NodeId>,
        replaced: Option<NodeId>,
    ) -> Result<(), DomError> {
        let is_doctype = |id: NodeId| matches!(self.kind(id), Some(NodeKind::Doctype(_)));
        if !matches!(self.kind(parent), Some(NodeKind::Document)) {
            return match is_doctype(node) {
                true => Err(DomError::DocumentHierarchy(
                    "Nodes of type 'DOCTYPE' may only be inserted inside a document.",
                )),
                false => Ok(()),
            };
        }
        let added = match self.kind(node) {
            Some(NodeKind::Fragment) => self.children(node),
            _ => std::slice::from_ref(&node),
        };
        if added.iter().any(|&id| self.is_text(id)) {
            return Err(DomError::DocumentHierarchy(
                "Nodes of type '#text' may not be inserted inside nodes of type '#document'.",
            ));
        }
        let siblings = self.children(parent);
        let at = reference
            .and_then(|reference| siblings.iter().position(|&id| id == reference))
            .unwrap_or(siblings.len());
        let stays = |id: &NodeId| Some(*id) != replaced && !added.contains(id);
        let (before, after) = siblings.split_at(at);
        let elements = added
            .iter()
            .filter(|&&id| self.element(id).is_some())
            .count();
        if elements > 0 {
            let held = |id: &NodeId| stays(id) && self.element(*id).is_some();
            if elements > 1 || siblings.iter().any(held) {
                return Err(DomError::DocumentHierarchy(
                    "Only one element on document allowed.",
                ));
            }
            if after.iter().any(|id| stays(id) && is_doctype(*id)) {
                return Err(DomError::DocumentHierarchy(
                    "Cannot insert an element before a doctype.",
                ));
            }
        }
        if added.iter().any(|&id| is_doctype(id)) {
            if siblings.iter().any(|id| stays(id) && is_doctype(*id)) {
                return Err(DomError::DocumentHierarchy(
                    "Only one doctype on document allowed.",
                ));
            }
            if (before.iter()).any(|id| stays(id) && self.element(*id).is_some()) {
                return Err(DomError::DocumentHierarchy(
                    "Cannot insert a doctype node after a non-doctype node.",
                ));
            }
        }
        Ok(())
    }

    pub fn append_child(&mut self, parent: NodeId, node: NodeId) -> Result<Vec<NodeId>, DomError> {
        self.insert_before(parent, node, None)
    }

    // removes a node from its parent, keeping it in the arena; returns the parent and index
    pub fn remove(&mut self, id: NodeId) -> Option<(NodeId, usize)> {
        let removed = self.detach_raw(id)?;
        self.orphans.push(id);
        Some(removed)
    }

    pub fn take_orphans(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.orphans)
    }

    // frees a parentless node and everything below it, including template contents
    pub fn free_tree(&mut self, id: NodeId) -> Vec<NodeId> {
        if id == self.root.get() || self.parent(id).is_some() || !self.contains(id) {
            return Vec::new();
        }
        let freed = self.subtree(id);
        // inserting a fragment moves its children and leaves an empty shell outside the tree
        let empty_fragment = freed.len() == 1
            && matches!(self.kind(id), Some(NodeKind::Fragment))
            && self.shadow_host(id).is_none()
            && self.template_of(id).is_none();
        if !empty_fragment && freed.iter().any(|&node| !self.is_character_data(node)) {
            self.selector_version = next_stamp();
        }
        for &node in &freed {
            if !self.enabled_sheets.is_empty() {
                self.enabled_sheets.remove(&node);
            }
            self.template_contents.remove(&node);
            self.pageless_trees.remove(&node);
            self.parsed_forms.remove(&node);
            self.nonces.remove(&node);
            self.picture_sources.remove(&node);
            self.quirks_documents.remove(&node);
            self.sources.remove(&node);
            self.inert_documents.remove(&node);
            self.frame_policies.remove(&node);
            self.content_css.remove(&node);
            self.adopted_sheets.remove(&node);
            self.preferred_sheet_titles.borrow_mut().remove(&node);
            if let Some(root) = self.shadow_roots.remove(&node) {
                self.shadow_hosts.remove(&root);
            }
            let slot = &mut self.slots[node.index()];
            if let Some(index) = self.element_ids.get_mut()
                && let Some(NodeKind::Element(element)) = slot.node.as_ref().map(|data| &data.kind)
            {
                index.update(node, element.id_attr(), None);
            }
            slot.node = None;
            slot.generation = slot.generation.wrapping_add(1);
            self.free.push(node.index() as u32);
        }
        self.write_beside_sheets(true);
        freed
    }

    // visits a node, everything below it and template contents, pruning any branch visit returns false on
    pub(crate) fn walk_subtree(&self, root: NodeId, mut visit: impl FnMut(NodeId) -> bool) {
        let has_templates = !self.template_contents.is_empty();
        let has_shadows = !self.shadow_roots.is_empty();
        let Some(root_data) = self.data(root) else {
            return;
        };
        let is_leaf = root_data.children.is_empty()
            && !(has_templates && self.template_contents.contains_key(&root))
            && !(has_shadows && self.shadow_roots.contains_key(&root));
        if is_leaf {
            visit(root);
            return;
        }
        thread_local! {
            static WALK_STACK: std::cell::RefCell<Vec<NodeId>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let mut pending = WALK_STACK.with(|cell| {
            cell.try_borrow_mut()
                .map(|mut stack| std::mem::take(&mut *stack))
                .unwrap_or_default()
        });
        pending.clear();
        pending.push(root);
        while let Some(current) = pending.pop() {
            let Some(data) = self.data(current) else {
                continue;
            };
            if !visit(current) {
                continue;
            }
            if !data.children.is_empty() {
                pending.extend_from_slice(&data.children);
            }
            if has_templates
                && matches!(&data.kind, NodeKind::Element(el) if el.name == "template")
                && let Some(content) = self.template_contents.get(&current).copied()
            {
                pending.push(content);
            }
            if has_shadows
                && matches!(data.kind, NodeKind::Element(_))
                && let Some(shadow) = self.shadow_roots.get(&current).copied()
            {
                pending.push(shadow);
            }
        }
        if pending.capacity() <= 4096 {
            pending.clear();
            WALK_STACK.with(|cell| {
                if let Ok(mut stack) = cell.try_borrow_mut()
                    && stack.capacity() < pending.capacity()
                {
                    *stack = pending;
                }
            });
        }
    }

    // a node, everything below it and the contents of templates among them
    pub fn subtree(&self, root: NodeId) -> Vec<NodeId> {
        let Some(root_data) = self.data(root) else {
            return Vec::new();
        };
        if root_data.children.is_empty()
            && self.template_contents.is_empty()
            && self.shadow_roots.is_empty()
        {
            return vec![root];
        }
        let mut nodes = Vec::with_capacity(root_data.children.len() + 1);
        self.walk_subtree(root, |node| {
            nodes.push(node);
            true
        });
        nodes
    }

    pub fn set_attribute(&mut self, id: NodeId, name: &str, value: String) -> bool {
        let Some(element) = self.element(id) else {
            return false;
        };
        let key: std::borrow::Cow<'_, str> = if element.namespace == Namespace::Html
            && name.bytes().any(|b| b.is_ascii_uppercase())
        {
            std::borrow::Cow::Owned(name.to_ascii_lowercase())
        } else {
            std::borrow::Cow::Borrowed(name)
        };
        let key_ref: &str = &key;
        // the attribute speaks for the link again, whatever script chose before
        if key_ref == "disabled" && element.name == "link" && element.attr("disabled").is_none() {
            self.disabled_sheets.remove(&id);
            self.enabled_sheets.remove(&id);
            self.rules_version += 1;
        }
        if !self.records_mutations() {
            let is_style = key_ref == "style";
            let unblocked = is_style && self.blocked_styles.remove(&id);
            let NodeKind::Element(element) = &mut self.slots[id.index()]
                .node
                .as_mut()
                .expect("verified element")
                .kind
            else {
                return false;
            };
            let (old, index) = if unblocked {
                element.attrs.remove("style");
                element
                    .attrs
                    .set_if_changed(key_ref, value)
                    .expect("removed style must insert")
            } else {
                let Some(updated) = element.attrs.set_if_changed(key_ref, value) else {
                    return true;
                };
                updated
            };
            let attr_name = key_ref;
            let new_str = element.attrs.entries[index].1.as_str();
            if attr_name == "id"
                && let Some(ids) = self.element_ids.get_mut()
            {
                ids.update(id, old.as_deref(), Some(new_str));
            }
            let custom_style = is_style
                && (unblocked
                    || old.as_deref().is_some_and(|v| v.contains("--"))
                    || new_str.contains("--"));
            let mentions_cv = is_style
                && !self.has_inline_content_visibility
                && style_mentions_content_visibility(new_str);
            let mentions_timeline = is_style
                && !self.has_inline_scroll_timeline
                && style_mentions_scroll_timeline(new_str);
            let mentions_bidi = !self.has_bidi_content
                && (attr_name == "dir" || (is_style && style_mentions_bidi(new_str)));
            let changed =
                (!is_style).then(|| attribute_change(attr_name, old.as_deref(), Some(new_str)));
            self.version += 1;
            if element.leaves_sheets_alone(attr_name) {
                self.sheet_independent_writes += 1;
            }
            self.mark_attribute(id, attr_name);
            if mentions_bidi {
                self.has_bidi_content = true;
            }
            if is_style {
                self.inline_style_version = next_stamp();
                if mentions_cv {
                    self.has_inline_content_visibility = true;
                }
                if mentions_timeline {
                    self.has_inline_scroll_timeline = true;
                }
            }
            if custom_style {
                self.custom_style_version = next_stamp();
            }
            if let Some(changed) = changed {
                self.selector_version = next_stamp();
                self.note_selector_change(id, changed);
            }
            return true;
        }
        self.edit_element(id, key_ref, |element| {
            element.attrs.insert_str(key_ref, value);
        })
        .is_some()
    }

    pub fn remove_attribute(&mut self, id: NodeId, name: &str) -> bool {
        let Some(name) = self.attribute_name(id, name) else {
            return false;
        };
        if self.attribute(id, &name).is_none() {
            return false;
        }
        // a link that loses the attribute is enabled whichever sheet set is preferred
        if name == "disabled" && self.element(id).is_some_and(|el| el.name == "link") {
            self.set_sheet_disabled(id, false);
        }
        self.edit_element(id, &name.clone(), |element| {
            element.attrs.remove(&name).is_some()
        })
        .unwrap_or(false)
    }

    // attribute names on HTML elements are case-insensitive
    fn attribute_name(&self, id: NodeId, name: &str) -> Option<String> {
        let element = self.element(id)?;
        Some(if element.namespace == Namespace::Html {
            name.to_ascii_lowercase()
        } else {
            name.to_string()
        })
    }

    pub fn attribute(&self, id: NodeId, name: &str) -> Option<&str> {
        self.element(id)?.attr(name)
    }

    pub fn has_class(&self, id: NodeId, class: &str) -> bool {
        self.element(id)
            .is_some_and(|element| element.has_class(class))
    }

    pub fn style_property(&self, id: NodeId, property: &str) -> Option<String> {
        if self.style_blocked(id) {
            return None;
        }
        self.element(id)?.style_property(property)
    }

    pub fn set_style_property(&mut self, id: NodeId, property: &str, value: String) -> bool {
        self.edit_element(id, "style", |element| {
            element.set_style_property(property, value)
        })
        .unwrap_or(false)
    }

    // copies a node, and with deep its descendants and template contents, as a new orphan
    pub fn clone_node(&mut self, id: NodeId, deep: bool) -> Option<NodeId> {
        self.clone_node_inner(id, deep, true)
    }

    fn clone_node_inner(&mut self, id: NodeId, deep: bool, orphan: bool) -> Option<NodeId> {
        let kind = self.kind(id)?.clone();
        let kind = match kind {
            NodeKind::Document => NodeKind::Fragment,
            other => other,
        };
        let copy = self.allocate_inner(kind, orphan);
        if self.script_started(id) {
            self.mark_script_started(copy);
        }
        if deep {
            let count = self.children(id).len();
            for index in 0..count {
                let child = self.children(id)[index];
                if let Some(child_copy) = self.clone_node_inner(child, true, false) {
                    self.append_raw(copy, child_copy);
                }
            }
            if let Some(content) = self.template_content(id) {
                let content_copy = self.ensure_template_content(copy)?;
                let count = self.children(content).len();
                for index in 0..count {
                    let child = self.children(content)[index];
                    if let Some(child_copy) = self.clone_node_inner(child, true, false) {
                        self.append_raw(content_copy, child_copy);
                    }
                }
            }
        }
        Some(copy)
    }

    // splits a text node at a UTF-16 offset; the tail follows it in the parent, if any
    pub fn split_text(&mut self, id: NodeId, offset: usize) -> Option<NodeId> {
        let text = self.text(id)?.to_string();
        let length = self.node_length(id);
        let (_, tail) = split_utf16(&text, offset);
        let parent = self.parent(id);
        let created = self.allocate_inner(NodeKind::Text(tail), parent.is_none());
        if let Some(parent) = parent {
            let next = self.sibling(id, true);
            self.insert_before(parent, created, next).ok()?;
            let after = self.index_in_parent(id)? + 1;
            self.update_ranges(|_, boundary| {
                if boundary.node == id && boundary.offset > offset {
                    *boundary = Boundary {
                        node: created,
                        offset: boundary.offset - offset,
                    };
                } else if boundary.node == parent && boundary.offset == after {
                    boundary.offset += 1;
                }
            });
        }
        self.replace_data(id, offset, length.saturating_sub(offset), "");
        Some(created)
    }

    pub fn element_text_content(&self, id: NodeId) -> Option<String> {
        self.element(id)?;
        Some(self.text_content(id))
    }

    // textContent: the data of character data, or every descendant text node joined
    pub fn text_content(&self, id: NodeId) -> String {
        if let Some(data) = self.character_data(id) {
            return data.to_string();
        }
        self.descendants(id)
            .filter_map(|node| self.text(node))
            .collect()
    }

    pub fn node_text_content(&self, id: NodeId) -> Option<String> {
        self.contains(id).then(|| self.text_content(id))
    }

    pub fn document_text(&self) -> String {
        self.text_content(self.root.get())
    }

    // the flat UTF-16 offset of a node in the document's concatenated text
    pub fn node_text_offset(&self, id: NodeId) -> Option<usize> {
        if !self.is_connected(id) {
            return None;
        }
        let mut offset = 0;
        for node in self.descendants(self.root.get()) {
            if node == id {
                return Some(offset);
            }
            if let Some(text) = self.text(node) {
                offset += text.encode_utf16().count();
            }
        }
        None
    }

    // the flat UTF-16 offset of every connected text node, from one walk
    pub fn text_node_offsets(&self) -> HashMap<NodeId, usize> {
        let mut offsets = HashMap::default();
        let mut position = 0;
        for node in self.descendants(self.root.get()) {
            if let Some(text) = self.text(node) {
                offsets.insert(node, position);
                position += text.encode_utf16().count();
            }
        }
        offsets
    }

    // text nodes overlapping the flat UTF-16 range [start, end), as node-local spans
    pub fn text_node_spans(&self, start: usize, end: usize) -> Vec<(NodeId, usize, usize)> {
        let mut spans = Vec::new();
        if start >= end {
            return spans;
        }
        let mut position = 0;
        for node in self.descendants(self.root.get()) {
            if position >= end {
                break;
            }
            let Some(text) = self.text(node) else {
                continue;
            };
            let length = text.encode_utf16().count();
            let from = start.max(position);
            let to = end.min(position + length);
            if from < to {
                spans.push((node, from - position, to - position));
            }
            position += length;
        }
        spans
    }

    // the text node and offset at a flat UTF-16 position, preferring the node that starts there
    pub fn text_point(&self, position: usize) -> Option<(NodeId, usize)> {
        if let Some((node, start, _)) = self.text_node_spans(position, position + 1).pop() {
            return Some((node, start));
        }
        let (node, _, end) = self
            .text_node_spans(position.checked_sub(1)?, position)
            .pop()?;
        Some((node, end))
    }

    pub fn inner_html(&self, id: NodeId) -> String {
        let mut output = String::new();
        let source = match self.template_content(id) {
            Some(content) => content,
            // what was put into a template itself is no part of its markup
            None if self.elements_named(id, "template") => return output,
            None => id,
        };
        // what is written as text here must read as text when it is parsed again
        let raw = self.element(id).is_some_and(|element| {
            element.namespace == Namespace::Html
                && is_raw_text_element(&element.name)
                && (element.name != "noscript" || self.runs_scripts(id))
        });
        for &child in self.children(source) {
            self.serialize(child, raw, &mut output);
        }
        output
    }

    pub fn outer_html(&self, id: NodeId) -> String {
        let mut output = String::new();
        self.serialize(id, false, &mut output);
        output
    }

    fn serialize(&self, id: NodeId, raw_text: bool, output: &mut String) {
        match self.kind(id) {
            Some(NodeKind::Element(element)) => {
                output.push('<');
                output.push_str(&element.name);
                for (name, value) in &element.attrs {
                    output.push(' ');
                    output.push_str(name);
                    output.push_str("=\"");
                    escape_html_attribute(value, output);
                    output.push('"');
                }
                output.push('>');
                if is_void_element(&element.name) {
                    return;
                }
                output.push_str(&self.inner_html(id));
                output.push_str("</");
                output.push_str(&element.name);
                output.push('>');
            }
            Some(NodeKind::Text(text)) if raw_text => output.push_str(text),
            Some(NodeKind::Text(text)) => escape_html(text, output),
            Some(NodeKind::Comment(text)) => {
                output.push_str("<!--");
                output.push_str(text);
                output.push_str("-->");
            }
            Some(NodeKind::Doctype(doctype)) => {
                output.push_str(&format!("<!DOCTYPE {}>", doctype.name));
            }
            Some(NodeKind::Document | NodeKind::Fragment) => {
                for &child in self.children(id) {
                    self.serialize(child, false, output);
                }
            }
            None => {}
        }
    }

    pub fn style_text(&self) -> String {
        let mut output = String::new();
        for node in self.descendants(self.root.get()) {
            if self
                .element(node)
                .is_some_and(|element| element.name == "style")
            {
                output.push_str(&self.text_content(node));
            }
        }
        output
    }

    pub fn script_text(&self) -> Vec<String> {
        self.descendants(self.root.get())
            .filter(|&node| {
                self.element(node).is_some_and(|element| {
                    element.name == "script" && element.attr("src").is_none()
                })
            })
            .map(|node| self.text_content(node))
            .collect()
    }

    pub fn script_sources(&self) -> Vec<ScriptSource> {
        self.script_elements()
            .into_iter()
            .map(|(_, source)| source)
            .collect()
    }

    pub(crate) fn script_elements(&self) -> Vec<(NodeId, ScriptSource)> {
        self.descendants(self.root.get())
            .filter_map(|node| Some((node, self.script_source(node)?)))
            .collect()
    }

    // what a script element runs, or none for other elements and for data blocks such as
    // type="application/json" or a template, which never run
    pub(crate) fn script_source(&self, node: NodeId) -> Option<ScriptSource> {
        let element = self
            .element(node)
            .filter(|element| element.name == "script")?;
        let kind = element
            .attr("type")
            .map(|kind| kind.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if kind == "importmap" {
            return Some(ScriptSource::ImportMap(self.text_content(node)));
        }
        let is_module = kind == "module";
        let runs = matches!(
            kind.as_str(),
            "" | "text/javascript"
                | "application/javascript"
                | "application/ecmascript"
                | "text/ecmascript"
                | "module"
        );
        runs.then(|| match (element.attr("src"), is_module) {
            (Some(source), true) => ScriptSource::ExternalModule(source.to_string()),
            (Some(source), false) => ScriptSource::External(source.to_string()),
            (None, true) => ScriptSource::InlineModule(self.text_content(node)),
            (None, false) => ScriptSource::Inline(self.text_content(node)),
        })
    }

    pub(crate) fn script_started(&self, node: NodeId) -> bool {
        self.started_scripts.contains(&node)
    }

    // lets the scripts of a parsed fragment run once they are inserted
    pub(crate) fn unmark_started_scripts(&mut self, fragment: NodeId) {
        let mut pending = vec![fragment];
        while let Some(node) = pending.pop() {
            self.started_scripts.remove(&node);
            pending.extend(self.children(node));
            pending.extend(self.template_content(node));
        }
    }

    pub(crate) fn mark_script_started(&mut self, node: NodeId) {
        self.started_scripts.insert(node);
    }

    pub fn stylesheet_sources(&self) -> Vec<StylesheetSource> {
        let sheets = self.stylesheet_elements();
        self.prepare_stylesheet_set(&sheets);
        sheets
            .into_iter()
            .filter(|(node, _)| !self.sheet_disabled_in_set(*node))
            .map(|(_, source)| source)
            .collect()
    }

    pub(crate) fn stylesheet_elements(&self) -> Vec<(NodeId, StylesheetSource)> {
        let mut stylesheets = Vec::new();
        let mut push_node = |node: NodeId| {
            let Some(element) = self.element(node) else {
                return;
            };
            if self.disabled_sheets.contains(&node) {
                return;
            }
            if element.name == "style" {
                let source = match self.cssom_text(node) {
                    Some(text) => StylesheetSource::Cssom(text),
                    None => StylesheetSource::Inline(self.text_content(node).into()),
                };
                stylesheets.push((node, source));
            } else if element.name == "link"
                && element.attr("rel").is_some_and(|rel| {
                    rel.split_ascii_whitespace()
                        .any(|token| token.eq_ignore_ascii_case("stylesheet"))
                })
                && let Some(href) = element.attr("href")
            {
                stylesheets.push((node, StylesheetSource::External(href.to_string())));
            }
        };
        if self.sheet_candidates.len() <= 64 {
            let mut connected: Vec<NodeId> = Vec::with_capacity(self.sheet_candidates.len());
            for &node in &self.sheet_candidates {
                if self.is_connected(node) {
                    connected.push(node);
                }
            }
            if connected.len() > 1 {
                let mut ordered: Vec<(Vec<usize>, NodeId)> = connected
                    .into_iter()
                    .map(|node| {
                        let mut path = Vec::with_capacity(4);
                        let mut current = node;
                        while let Some(parent) = self.parent(current) {
                            let pos = self
                                .children(parent)
                                .iter()
                                .position(|&child| child == current)
                                .unwrap_or(0);
                            path.push(pos);
                            current = parent;
                        }
                        path.reverse();
                        (path, node)
                    })
                    .collect();
                ordered.sort_by(|a, b| a.0.cmp(&b.0));
                for (_, node) in ordered {
                    push_node(node);
                }
            } else {
                for node in connected {
                    push_node(node);
                }
            }
        } else {
            let mut trees = vec![self.root.get()];
            while let Some(tree) = trees.pop() {
                for node in self.descendants(tree) {
                    if let Some(shadow) = self.shadow_root(node) {
                        trees.push(shadow);
                    }
                    push_node(node);
                }
            }
        }
        for (&tree, sheets) in &self.adopted_sheets {
            if self.is_connected(tree) {
                for text in sheets {
                    stylesheets.push((tree, StylesheetSource::Cssom(text.clone())));
                }
            }
        }
        stylesheets
    }

    pub(crate) fn connected_elements(&self) -> impl Iterator<Item = (NodeId, &Element)> + '_ {
        self.descendants(self.root.get())
            .filter_map(|node| self.element(node).map(|element| (node, element)))
    }

    pub(crate) fn runtime_list_key(&self) -> (NodeId, u64, u64) {
        (self.root(), self.identity(), self.runtime_list_version)
    }

    pub(crate) fn runtime_lists(&self) -> [Vec<NodeId>; 6] {
        let mut lists: [Vec<NodeId>; 6] = Default::default();
        let mut collect = |node, element: &Element| {
            if let Some(index) = element.runtime_list() {
                // a window counts and names the frames of its document's own tree alone
                if index == 5 && self.tree_root(node) != self.root.get() {
                    return;
                }
                lists[index].push(node);
                if index == 0 {
                    lists[1].push(node);
                }
            }
        };
        if let Some(candidates) = &self.runtime_candidates {
            for &node in candidates {
                if let Some(element) = self.element(node)
                    && self.is_connected(node)
                {
                    collect(node, element);
                }
            }
            for list in &mut lists {
                list.sort_by_cached_key(|&node| self.composed_place(node));
            }
        } else {
            let mut waiting = vec![self.root.get()];
            while let Some(node) = waiting.pop() {
                if let Some(element) = self.element(node) {
                    collect(node, element);
                }
                waiting.extend(self.children(node).iter().rev());
                waiting.extend(self.shadow_root(node));
            }
        }
        lists
    }

    // the way down to a node through the shadow trees above it, which orders nodes as their tags
    // come with a shadow tree ahead of its host's own children
    fn composed_place(&self, node: NodeId) -> Vec<Option<usize>> {
        let mut place = std::iter::once(node)
            .chain(self.composed_ancestors(node))
            .map(|node| self.index_in_parent(node))
            .collect::<Vec<_>>();
        place.reverse();
        place
    }

    fn element_id_index(&self) -> &ElementIds {
        self.element_ids.get_or_init(|| {
            let mut ids = ElementIds::default();
            for (i, slot) in self.slots.iter().enumerate() {
                if let Some(NodeKind::Element(element)) = slot.node.as_ref().map(|node| &node.kind)
                {
                    ids.update(
                        NodeId::new(i as u32, slot.generation),
                        None,
                        element.id_attr(),
                    );
                }
            }
            ids
        })
    }

    pub fn find_element_by_id(&self, id: &str) -> Option<NodeId> {
        if id.is_empty() {
            return None;
        }
        let ids = self.element_id_index();
        let nodes = ids.0.get(id)?;
        let root = self.root();
        let mut matches = nodes
            .iter()
            .copied()
            .filter(|&node| self.ancestors(node).any(|p| p == root));
        let first = matches.next()?;
        if matches.next().is_none() {
            return Some(first);
        }
        // duplicate ids belong to the first element in tree order, regardless of creation order
        self.connected_elements()
            .find(|(_, element)| element.id_attr() == Some(id))
            .map(|(node, _)| node)
    }

    pub fn autofocus_candidates(&self) -> Vec<NodeId> {
        self.connected_elements()
            .filter(|(_, element)| element.attrs.contains_key("autofocus"))
            .map(|(node, _)| node)
            .collect()
    }

    fn elements_named(&self, id: NodeId, name: &str) -> bool {
        self.element(id).is_some_and(|element| element.name == name)
    }

    fn closest_named(&self, id: NodeId, name: &str) -> Option<NodeId> {
        self.ancestors(id)
            .find(|&ancestor| self.elements_named(ancestor, name))
    }

    pub fn form_controls(&self, form: NodeId) -> Option<Vec<NodeId>> {
        if !self.elements_named(form, "form") {
            return None;
        }
        let scope = self.tree_root(form);
        Some(
            self.descendants(scope)
                .filter(|&node| {
                    self.element(node).is_some_and(|element| {
                        matches!(
                            element.name.as_str(),
                            "button" | "input" | "select" | "textarea"
                        )
                    }) && self.form_owner(node) == Some(form)
                })
                .collect(),
        )
    }

    pub fn form_owner(&self, id: NodeId) -> Option<NodeId> {
        let element = self.element(id)?;
        if !matches!(
            element.name.as_str(),
            "button" | "input" | "select" | "textarea"
        ) {
            return None;
        }
        if let Some(form_id) = element.attr("form") {
            if !self.is_connected(id) {
                return None;
            }
            let candidate = self.find_element_by_id(form_id)?;
            return self.elements_named(candidate, "form").then_some(candidate);
        }
        self.form_ancestor(id)
    }

    pub fn form_ancestor(&self, id: NodeId) -> Option<NodeId> {
        self.closest_named(id, "form").or_else(|| {
            let form = *self.parsed_forms.get(&id)?;
            (self.contains(form) && self.tree_root(form) == self.tree_root(id)).then_some(form)
        })
    }

    pub fn select_ancestor(&self, id: NodeId) -> Option<NodeId> {
        self.closest_named(id, "select")
    }

    pub fn label_ancestor(&self, id: NodeId) -> Option<NodeId> {
        self.closest_named(id, "label")
    }

    // the option elements of a select, skipping options of nested selects
    pub fn options(&self, select: NodeId) -> Option<Vec<NodeId>> {
        if !self.elements_named(select, "select") {
            return None;
        }
        fn collect(document: &Document, parent: NodeId, options: &mut Vec<NodeId>) {
            for child in document.element_children(parent) {
                match document.element(child).map(|element| element.name.as_str()) {
                    Some("option") => options.push(child),
                    Some("select") => {}
                    _ => collect(document, child, options),
                }
            }
        }
        let mut options = Vec::new();
        collect(self, select, &mut options);
        Some(options)
    }

    pub fn label_control(&self, label: NodeId) -> Option<NodeId> {
        let element = self.element(label)?;
        if element.name != "label" {
            return None;
        }
        if let Some(id) = element.attr("for") {
            let candidate = self.find_element_by_id(id)?;
            return self
                .element(candidate)
                .is_some_and(is_labelable)
                .then_some(candidate);
        }
        self.descendants(label)
            .find(|&node| self.element(node).is_some_and(is_labelable))
    }

    pub fn radio_group(&self, id: NodeId) -> Option<Vec<NodeId>> {
        let is_radio = |element: &Element| {
            element.name == "input"
                && element
                    .attr("type")
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("radio"))
        };
        let radio = self.element(id).filter(|element| is_radio(element))?;
        let name = radio.attr("name")?;
        let form = self.form_owner(id)?;
        Some(
            self.form_controls(form)?
                .into_iter()
                .filter(|&candidate| {
                    self.element(candidate).is_some_and(|element| {
                        is_radio(element) && element.attr("name") == Some(name)
                    })
                })
                .collect(),
        )
    }

    pub fn link_reference(&self, id: NodeId) -> Option<String> {
        std::iter::once(id)
            .chain(self.ancestors(id))
            .find_map(|node| {
                let element = self.element(node)?;
                (element.name == "a")
                    .then(|| element.attr("href").map(str::to_string))
                    .flatten()
            })
    }

    pub fn find_element_by_selector(&self, selector: &str) -> Option<NodeId> {
        self.find_element_by_selector_within(self.root.get(), selector)
    }

    pub fn find_elements_by_selector(&self, selector: &str) -> Option<Vec<NodeId>> {
        self.find_elements_by_selector_within(self.root.get(), selector)
    }

    pub fn find_element_by_selector_within(&self, scope: NodeId, selector: &str) -> Option<NodeId> {
        let selectors = crate::css::Selector::parse_list(selector).ok()?;
        let state = crate::css::StyleState::default();
        let _query = crate::css::sibling_query();
        if let Some(nodes) = self.indexed_matches(scope, &selectors, &state) {
            return nodes.first().copied();
        }
        self.matching_within(scope, &selectors, &state).next()
    }

    pub fn find_elements_by_selector_within(
        &self,
        scope: NodeId,
        selector: &str,
    ) -> Option<Vec<NodeId>> {
        let selectors = crate::css::Selector::parse_list(selector).ok()?;
        let state = crate::css::StyleState::default();
        let _query = crate::css::sibling_query();
        if let Some(nodes) = self.indexed_matches(scope, &selectors, &state) {
            return Some(nodes.to_vec());
        }
        Some(self.matching_within(scope, &selectors, &state).collect())
    }

    // matching against what the page is doing: focus, hover, checkedness and the top layer
    pub(crate) fn matches_selectors_in(
        &self,
        node: NodeId,
        selectors: &[crate::css::Selector],
        state: &crate::css::StyleState,
    ) -> bool {
        self.is_element(node)
            && selectors
                .iter()
                .any(|selector| selector.matches(self, node, None, state))
    }

    pub(crate) fn indexed_matches(
        &self,
        scope: NodeId,
        selectors: &[crate::css::Selector],
        state: &crate::css::StyleState,
    ) -> Option<&[NodeId]> {
        let [selector] = selectors else { return None };
        let id = selector.subject_id()?;
        if id.is_empty() || self.quirks() {
            return None;
        }
        let ids = if scope == self.root() {
            self.element_id_index()
        } else {
            self.element_ids.get()?
        };
        let nodes = ids.0.get(id).map_or(&[][..], Vec::as_slice);
        match nodes {
            [node]
                if self.ancestors(*node).any(|parent| parent == scope)
                    && self.matches_selectors_in(*node, selectors, state) =>
            {
                Some(nodes)
            }
            [] | [_] => Some(&[]),
            // duplicate ids need the current tree order
            _ => None,
        }
    }

    pub(crate) fn matching_within<'a>(
        &'a self,
        scope: NodeId,
        selectors: &'a [crate::css::Selector],
        state: &'a crate::css::StyleState,
    ) -> impl Iterator<Item = NodeId> + 'a {
        let tag = match selectors {
            [selector] => selector.subject_tag(),
            _ => None,
        };
        let (classes, attributes) = crate::css::Selector::blooms_of_any(selectors);
        self.descendants(scope).filter(move |&node| {
            self.element(node).is_some_and(|element| {
                tag.is_none_or(|tag| element.name == tag)
                    && element.class_bloom() & classes == classes
                    && element.attr_bloom() & attributes == attributes
            }) && self.matches_selectors_in(node, selectors, state)
        })
    }

    pub fn accessibility_tree(&self) -> AccessibilityNode {
        AccessibilityNode {
            role: "document".to_string(),
            name: String::new(),
            value: None,
            node: self.root.get(),
            disabled: false,
            focusable: false,
            children: self.accessibility_children(self.root.get()),
        }
    }

    // html and body carry no role of their own and head nothing to present, so their content
    // sits directly under the document
    fn accessibility_children(&self, id: NodeId) -> Vec<AccessibilityNode> {
        let mut children = Vec::new();
        for child in self.element_children(id) {
            match self.element(child).map(|element| element.name.as_str()) {
                Some("head") => {}
                Some("html" | "body") => children.extend(self.accessibility_children(child)),
                _ => children.extend(self.accessibility_node(child)),
            }
        }
        children
    }

    fn accessibility_node(&self, id: NodeId) -> Option<AccessibilityNode> {
        let element = self.element(id)?;
        if is_accessibility_hidden(element) {
            return None;
        }
        Some(AccessibilityNode {
            role: accessibility_role(element),
            name: self.accessibility_name(id, element),
            value: self.accessibility_value(id, element),
            node: id,
            disabled: is_accessibility_disabled(element),
            focusable: is_accessibility_focusable(element),
            children: self.accessibility_children(id),
        })
    }

    fn accessibility_name(&self, id: NodeId, element: &Element) -> String {
        if let Some(label) = element
            .attr("aria-label")
            .filter(|label| !label.trim().is_empty())
        {
            return label.trim().to_string();
        }
        if element.name == "img"
            && let Some(alt) = element.attr("alt")
        {
            return alt.to_string();
        }
        if let Some(title) = element
            .attr("title")
            .filter(|title| !title.trim().is_empty())
        {
            return title.trim().to_string();
        }
        if matches!(
            element.name.as_str(),
            "a" | "button" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "label" | "li" | "option"
        ) || self.element_children(id).next().is_none()
        {
            return self.text_content(id).trim().to_string();
        }
        if matches!(element.name.as_str(), "input" | "textarea") {
            return element
                .attr("placeholder")
                .or_else(|| element.attr("value"))
                .unwrap_or_default()
                .trim()
                .to_string();
        }
        String::new()
    }

    fn accessibility_value(&self, id: NodeId, element: &Element) -> Option<String> {
        element
            .attr("aria-valuenow")
            .or_else(|| element.attr("value"))
            .map(str::to_string)
            .or_else(|| {
                (element.name == "textarea")
                    .then(|| self.text_content(id).trim().to_string())
                    .filter(|value| !value.is_empty())
            })
    }
}

impl Element {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_ascii_lowercase(),
            namespace: Namespace::Html,
            attrs: Attributes::new(),
        }
    }

    // options, controls, canvases, videos, images and frames
    fn leaves_sheets_alone(&self, attribute: &str) -> bool {
        let of_any = matches!(attribute, "class" | "style") || attribute.starts_with("data-");
        // a base has urls of sheets mean others, and a meta may allow fewer of them
        !is_sheet_element(&self.name) && (of_any || !matches!(self.name.as_str(), "base" | "meta"))
    }

    fn runtime_list(&self) -> Option<usize> {
        match self.name.as_str() {
            "option" => Some(0),
            "button" | "input" | "select" | "textarea" | "optgroup" | "fieldset" => Some(1),
            "canvas" => Some(2),
            "video" => Some(3),
            "img" => Some(4),
            "image" | "use" if self.namespace == Namespace::Svg => Some(4),
            _ if self.is_frame() => Some(5),
            _ => None,
        }
    }

    pub(crate) fn is_auto_directed(&self) -> bool {
        (self.attrs.attr_bloom & DIR_ATTR_BLOOM) == DIR_ATTR_BLOOM
            && (self.attr("dir")).is_some_and(|dir| dir.eq_ignore_ascii_case("auto"))
    }

    // an embed or object that is told to show a document is a frame in all but its name
    pub(crate) fn is_frame(&self) -> bool {
        const DOCUMENTS: [&str; 3] = ["application/pdf", "text/html", "application/xhtml+xml"];
        const ENDINGS: [&str; 3] = [".pdf", ".html", ".htm"];
        if self.namespace != Namespace::Html {
            return false;
        }
        match self.name.as_str() {
            "frame" | "iframe" => true,
            "embed" | "object" => {
                let address = self.attr(self.frame_attribute()).unwrap_or_default().trim();
                let kind = self.attr("type").unwrap_or_default();
                let kind = kind.split(';').next().unwrap_or_default().trim();
                let path = address.split(['?', '#']).next().unwrap_or_default();
                let ends = |ending: &&str| {
                    path.len()
                        .checked_sub(ending.len())
                        .and_then(|at| path.get(at..))
                        .is_some_and(|end| end.eq_ignore_ascii_case(ending))
                };
                !address.is_empty()
                    && if kind.is_empty() {
                        ENDINGS.iter().any(ends)
                    } else {
                        DOCUMENTS
                            .iter()
                            .any(|known| kind.eq_ignore_ascii_case(known))
                    }
            }
            _ => false,
        }
    }

    // where a frame keeps the address of what it shows
    pub(crate) fn frame_attribute(&self) -> &'static str {
        if self.name == "object" { "data" } else { "src" }
    }

    fn is_image_or_media(&self) -> bool {
        matches!(
            self.name.as_str(),
            "img" | "image" | "use" | "audio" | "video" | "track"
        )
    }

    // tagName: upper case for HTML elements, as written otherwise
    pub fn tag_name(&self) -> String {
        if self.namespace == Namespace::Html {
            self.name.to_ascii_uppercase()
        } else {
            self.name.clone()
        }
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn attr(&self, name: &str) -> Option<&str> {
        if (self.attrs.attr_bloom & attr_bloom_mask(name)) == 0 {
            return None;
        }
        if let Some(value) = self.attrs.get(name) {
            return Some(value);
        }
        if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
            return self.attr_lowercase(name);
        }
        None
    }

    #[cold]
    #[inline(never)]
    fn attr_lowercase(&self, name: &str) -> Option<&str> {
        self.attrs
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    #[inline]
    pub(crate) fn id_attr(&self) -> Option<&str> {
        self.attrs.id_value()
    }

    #[inline]
    pub(crate) fn class_bloom(&self) -> u64 {
        self.attrs.class_bloom
    }

    #[inline]
    pub(crate) fn attr_bloom(&self) -> u64 {
        self.attrs.attr_bloom
    }

    #[inline]
    pub fn classes(&self) -> Classes<'_> {
        self.attrs.classes()
    }

    #[inline]
    pub(crate) fn has_class_token_plain(&self, class: &str) -> bool {
        self.attrs.contains_class_token(class)
    }

    #[inline]
    pub(crate) fn has_class_token(&self, class: &str, bloom: u64) -> bool {
        (self.attrs.class_bloom & bloom) == bloom && self.attrs.contains_class_token(class)
    }

    pub fn has_class(&self, class: &str) -> bool {
        self.attrs.class_bloom != 0 && self.has_class_token(class, class_bloom_mask(class))
    }

    pub(crate) fn set_class(&mut self, value: String) {
        self.attrs.insert("class".to_string(), value);
    }

    pub fn style_property(&self, property: &str) -> Option<String> {
        let style = self.attr("style")?;
        let property = css_property_name(property);
        style.split(';').find_map(|declaration| {
            let (name, value) = declaration.split_once(':')?;
            (name.trim().eq_ignore_ascii_case(&property)).then(|| value.trim().to_string())
        })
    }

    pub fn set_style_property(&mut self, property: &str, value: String) -> bool {
        let property = css_property_name(property);
        let mut declarations = self
            .attr("style")
            .unwrap_or("")
            .split(';')
            .filter_map(|declaration| {
                let (name, value) = declaration.split_once(':')?;
                Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
            })
            .collect::<Vec<_>>();
        if value.is_empty() {
            declarations.retain(|(name, _)| !name.eq_ignore_ascii_case(&property));
        } else if let Some(declaration) = declarations
            .iter_mut()
            .find(|(name, _)| name.eq_ignore_ascii_case(&property))
        {
            declaration.1 = value;
        } else {
            declarations.push((property, value));
        }
        let style = declarations
            .into_iter()
            .map(|(name, value)| format!("{name}: {value}"))
            .collect::<Vec<_>>()
            .join("; ");
        self.attrs.insert("style".to_string(), style);
        true
    }
}

fn accessibility_role(element: &Element) -> String {
    if let Some(role) = element.attr("role").filter(|role| !role.trim().is_empty()) {
        return role.trim().to_ascii_lowercase();
    }
    match element.name.as_str() {
        "main" => "main",
        "nav" => "navigation",
        "header" => "banner",
        "footer" => "contentinfo",
        "aside" => "complementary",
        "form" => "form",
        "button" => "button",
        "a" if element.attr("href").is_some() => "link",
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => "heading",
        "img" => "img",
        "input" => input_accessibility_role(element),
        "textarea" => "textbox",
        "select" => "combobox",
        "option" => "option",
        "ul" | "ol" => "list",
        "li" => "listitem",
        "table" => "table",
        "tr" => "row",
        "th" => "columnheader",
        "td" => "cell",
        "label" => "label",
        _ => "generic",
    }
    .to_string()
}

fn input_accessibility_role(element: &Element) -> &'static str {
    match element
        .attr("type")
        .unwrap_or("text")
        .to_ascii_lowercase()
        .as_str()
    {
        "button" | "submit" | "reset" | "image" => "button",
        "checkbox" => "checkbox",
        "radio" => "radio",
        "range" => "slider",
        "hidden" => "none",
        _ => "textbox",
    }
}

fn is_accessibility_disabled(element: &Element) -> bool {
    element.attr("disabled").is_some()
        || element
            .attr("aria-disabled")
            .is_some_and(|value| value.eq_ignore_ascii_case("true"))
}

fn is_accessibility_focusable(element: &Element) -> bool {
    if is_accessibility_disabled(element)
        || (element.name == "input"
            && element
                .attr("type")
                .is_some_and(|kind| kind.eq_ignore_ascii_case("hidden")))
    {
        return false;
    }
    if let Some(tabindex) = element.attr("tabindex") {
        return tabindex.parse::<i32>().is_ok_and(|value| value >= 0);
    }
    matches!(
        element.name.as_str(),
        "a" if element.attr("href").is_some()
    ) || matches!(
        element.name.as_str(),
        "button" | "input" | "select" | "textarea"
    )
}

fn is_accessibility_hidden(element: &Element) -> bool {
    if matches!(
        element.name.as_str(),
        "head" | "link" | "meta" | "noscript" | "script" | "style" | "template" | "title"
    ) || (element.name == "input"
        && element
            .attr("type")
            .is_some_and(|kind| kind.eq_ignore_ascii_case("hidden")))
    {
        return true;
    }
    if element.attr("hidden").is_some()
        || element
            .attr("aria-hidden")
            .is_some_and(|value| value.eq_ignore_ascii_case("true"))
    {
        return true;
    }
    let style = element
        .attr("style")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .replace(' ', "");
    style.contains("display:none") || style.contains("visibility:hidden")
}

pub(crate) fn is_labelable(element: &Element) -> bool {
    match element.name.as_str() {
        "button" | "meter" | "output" | "progress" | "select" | "textarea" => true,
        "input" => !element
            .attr("type")
            .is_some_and(|kind| kind.eq_ignore_ascii_case("hidden")),
        _ => false,
    }
}

fn css_property_name(property: &str) -> String {
    if property.starts_with("--") {
        return property.to_string();
    }
    let mut output = String::with_capacity(property.len() + 2);
    for character in property.chars() {
        if character.is_ascii_uppercase() {
            output.push('-');
            output.push(character.to_ascii_lowercase());
        } else {
            output.push(character);
        }
    }
    output
}

pub(crate) fn split_utf16(value: &str, offset: usize) -> (String, String) {
    let units = value.encode_utf16().collect::<Vec<_>>();
    let offset = offset.min(units.len());
    (
        String::from_utf16_lossy(&units[..offset]),
        String::from_utf16_lossy(&units[offset..]),
    )
}

// a page's text without the byte order mark a file may start with
fn without_mark(source: &str) -> &str {
    source.strip_prefix('\u{feff}').unwrap_or(source)
}

fn is_raw_text_element(name: &str) -> bool {
    matches!(
        name,
        "style" | "script" | "noscript" | "xmp" | "iframe" | "noembed" | "noframes" | "plaintext"
    )
}

fn escape_html(text: &str, output: &mut String) {
    for character in text.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '\u{a0}' => output.push_str("&nbsp;"),
            _ => output.push(character),
        }
    }
}

fn escape_html_attribute(text: &str, output: &mut String) {
    for character in text.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '"' => output.push_str("&quot;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '\u{a0}' => output.push_str("&nbsp;"),
            _ => output.push(character),
        }
    }
}

pub(crate) fn is_void_element(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element_named(document: &Document, name: &str) -> NodeId {
        document
            .descendants(document.root())
            .find(|&node| {
                document
                    .element(node)
                    .is_some_and(|element| element.name == name)
            })
            .expect("element should exist")
    }

    #[test]
    fn a_write_after_a_view_transition_has_a_selector_version_of_its_own() {
        for steps in 1..=4 {
            let mut doc = Document::parse("<p>x</p>").unwrap();
            let node = element_named(&doc, "p");
            doc.set_attribute(node, "class", "a".into());
            doc.start_view_transition(0);
            if steps > 1 {
                doc.capture_view_transition_old(Vec::new()).unwrap();
            }
            if steps > 2 {
                doc.activate_view_transition(Vec::new(), 0).unwrap();
            }
            if steps > 3 {
                doc.advance_view_transition(300, 0);
            }
            let seen = doc.selector_version();
            doc.change_stamp();
            doc.set_attribute(node, "class", "b".into());
            assert_ne!(doc.selector_version(), seen, "after {steps} steps");
        }
    }

    #[test]
    fn stylesheet_sources_outlive_unrelated_attribute_writes() {
        let mut doc =
            Document::parse("<style>p { color: red }</style><link rel=stylesheet><p>Hello</p>")
                .unwrap();
        let node = element_named(&doc, "p");
        let style = element_named(&doc, "style");
        let link = element_named(&doc, "link");
        let before = doc.sheets_version();
        doc.set_attribute(node, "class", "a".into());
        doc.set_attribute(node, "data-x", "1".into());
        doc.set_attribute(node, "style", "color:lime".into());
        doc.remove_attribute(node, "class");
        assert_eq!(doc.sheets_version(), before);
        doc.set_attribute(link, "media", "print".into());
        doc.set_attribute(node, "class", "b".into());
        assert_ne!(doc.sheets_version(), before);
        let before = doc.sheets_version();
        let text = doc.children(style)[0];
        assert!(doc.set_character_data(text, "p { color: blue }".into()));
        doc.set_attribute(node, "class", "c".into());
        assert_ne!(doc.sheets_version(), before);
    }

    #[test]
    fn stylesheet_sources_outlive_what_comes_and_goes_beside_them() {
        let mut doc = Document::parse("<style>p { color: red }</style><p>Hello</p>").unwrap();
        let (body, node) = (element_named(&doc, "body"), element_named(&doc, "p"));
        let style = element_named(&doc, "style");
        let before = doc.sheets_version();
        let other = doc.create_element("section");
        let text = doc.create_text("more");
        doc.append_child(other, text).unwrap();
        doc.append_child(body, other).unwrap();
        assert!(doc.set_character_data(text, "less".into()));
        doc.remove(node).unwrap();
        doc.free_tree(node);
        let sheet = doc.create_element("style");
        assert_eq!(doc.sheets_version(), before);

        let rule = doc.create_text("section { color: lime }");
        doc.append_child(sheet, rule).unwrap();
        let mut last = doc.sheets_version();
        let mut changed = |doc: &Document, what: &str| {
            assert_ne!(doc.sheets_version(), last, "{what}");
            last = doc.sheets_version();
        };
        // in a tree of its own, a shadow root, and one that is moved
        doc.append_child(other, sheet).unwrap();
        changed(&doc, "a sheet came");
        doc.remove(other).unwrap();
        changed(&doc, "a tree with a sheet went");
        let host = doc.create_element("div");
        let root = doc.attach_shadow(host, true).unwrap();
        doc.append_child(root, other).unwrap();
        doc.append_child(body, host).unwrap();
        changed(&doc, "one came in a shadow tree");
        assert!(doc.set_character_data(doc.children(style)[0], "p { color: blue }".into()));
        changed(&doc, "its text is another");
        let part = doc.create_element("b");
        doc.append_child(style, part).unwrap();
        changed(&doc, "something came into it");
    }

    #[test]
    fn small_and_large_control_lists_use_document_order() {
        let mut doc = Document::parse("<main></main>").unwrap();
        let parent = element_named(&doc, "main");
        let mut controls = Vec::new();
        for _ in 0..80 {
            let input = doc.create_element("input");
            doc.insert_before(parent, input, controls.first().copied())
                .unwrap();
            controls.insert(0, input);
            assert_eq!(doc.runtime_lists()[1], controls);
        }
        assert!(doc.runtime_candidates.is_none());
    }

    #[test]
    fn runtime_lists_follow_reordered_and_detached_elements() {
        let mut doc = Document::parse(
            "<main><input><select><option>one</option></select><button></button><aside></aside><svg><image/></svg><iframe></iframe></main>",
        ).unwrap();
        let parent = element_named(&doc, "main");
        let input = element_named(&doc, "input");
        let button = element_named(&doc, "button");
        let select = element_named(&doc, "select");
        let option = element_named(&doc, "option");
        let shadow = doc
            .attach_shadow(element_named(&doc, "aside"), true)
            .unwrap();
        doc.insert_before(parent, button, Some(input)).unwrap();
        let lists = doc.runtime_lists();
        assert_eq!(lists[0], [option]);
        assert_eq!(lists[1], [button, input, select, option]);
        assert_eq!(lists[4], [element_named(&doc, "image")]);
        assert_eq!(lists[5], [element_named(&doc, "iframe")]);
        doc.append_child(shadow, button).unwrap();
        doc.remove(select);
        assert!(doc.runtime_candidates.is_some());
        assert_eq!(doc.runtime_lists()[1], [input, button]);
        let other = doc.parse_document("<video></video><canvas></canvas>");
        let home = doc.stand_at((other, Document::new_identity()));
        let lists = doc.runtime_lists();
        assert!(lists[1].is_empty());
        assert_eq!(lists[2], [element_named(&doc, "canvas")]);
        assert_eq!(lists[3], [element_named(&doc, "video")]);
        doc.stand_at(home);
        let aside = element_named(&doc, "aside");
        doc.element_mut(aside).unwrap().name = "textarea".into();
        assert_eq!(doc.runtime_lists()[1], [input, aside, button]);
    }

    #[test]
    fn runtime_lists_reach_into_shadow_trees_in_tree_order() {
        for spare in [0, 80] {
            let images = "<img>".repeat(spare);
            let mut doc =
                Document::parse(&format!("<main><p><img></p><img></main>{images}")).unwrap();
            let host = element_named(&doc, "p");
            let outside = doc.runtime_lists()[4].clone();
            let shadow = doc.attach_shadow(host, true).unwrap();
            let inner = doc.create_element("section");
            doc.append_child(shadow, inner).unwrap();
            let nested = doc.attach_shadow(inner, false).unwrap();
            let [image, deep, frame] =
                ["img", "img", "iframe"].map(|name| doc.create_element(name));
            doc.append_child(nested, deep).unwrap();
            doc.append_child(shadow, image).unwrap();
            doc.append_child(shadow, frame).unwrap();
            assert_eq!(doc.runtime_candidates.is_none(), spare > 0);
            let lists = doc.runtime_lists();
            assert_eq!(lists[4][..2], [deep, image]);
            assert_eq!(lists[4][2..], outside);
            assert!(lists[5].is_empty());
            doc.remove(host);
            assert_eq!(doc.runtime_lists()[4], outside[1..]);
        }
    }

    #[test]
    fn id_lookup_follows_tree_order_and_the_active_document() {
        let mut doc = Document::parse(
            "<main><i id=dup></i><b id=dup></b><u id=''></u><aside></aside></main>",
        )
        .unwrap();
        let parent = element_named(&doc, "main");
        let first = element_named(&doc, "i");
        let last = element_named(&doc, "b");
        assert_eq!(doc.find_element_by_id("dup"), Some(first));
        doc.insert_before(parent, last, Some(first)).unwrap();
        assert_eq!(doc.find_element_by_id("dup"), Some(last));
        doc.remove(last);
        assert_eq!(doc.find_element_by_id("dup"), Some(first));
        let shadow = doc
            .attach_shadow(element_named(&doc, "aside"), true)
            .unwrap();
        doc.append_child(shadow, first).unwrap();
        assert_eq!(doc.find_element_by_id("dup"), None);
        let other = doc.parse_document("<html><html id=dup><p>other</p>");
        let home = doc.stand_at((other, Document::new_identity()));
        assert_eq!(
            doc.find_element_by_id("dup"),
            Some(element_named(&doc, "html"))
        );
        doc.stand_at(home);
        assert_eq!(doc.find_element_by_id("dup"), None);
        doc.append_child(parent, first).unwrap();
        assert_eq!(doc.find_element_by_id("dup"), Some(first));
        assert_eq!(doc.find_element_by_id(""), None);
    }

    #[test]
    fn content_journals_follow_only_the_original_document_while_live() {
        let mut doc = Document::parse("<main></main>").unwrap();
        let parent = element_named(&doc, "main");
        let journal = doc.content_journal();
        journal.borrow_mut().text = TextChanges::OldValue;
        let mut copy = doc.clone();
        copy.set_attribute(parent, "id", "copy".into());
        assert!(journal.borrow().entries.is_empty());

        let child = doc.create_text("first");
        doc.append_child(parent, child).unwrap();
        doc.set_character_data(child, "second".into());
        doc.remove(child);
        let entries = std::mem::take(&mut journal.borrow_mut().entries);
        assert_eq!(entries.len(), 3);
        assert!(matches!(
            &entries[0].mutation, Mutation::ChildList { added, .. } if added.as_slice() == [child]
        ));
        assert!(matches!(
            &entries[1].mutation, Mutation::CharacterData { old } if old == "first"
        ));
        assert!(matches!(
            &entries[2].mutation, Mutation::ChildList { removed, .. } if removed.as_slice() == [child]
        ));
        assert!(!doc.has_mutations());
        drop(journal);
        doc.set_attribute(parent, "id", "original".into());
        assert!(!doc.records_mutations());
    }

    #[test]
    fn id_lookup_tracks_edits_clones_and_reused_slots() {
        let mut doc = Document::parse("<main><b id=old></b></main>").unwrap();
        let parent = element_named(&doc, "main");
        let node = doc.find_element_by_id("old").unwrap();
        doc.set_attribute(node, "ID", "fresh".into());
        assert_eq!(doc.find_element_by_id("old"), None);
        assert_eq!(doc.find_element_by_id("fresh"), Some(node));
        doc.observe_mutations(true);
        doc.remove_attribute(node, "ID");
        assert_eq!(doc.find_element_by_id("fresh"), None);
        doc.set_attribute(node, "id", "fresh".into());
        assert_eq!(doc.find_element_by_id("fresh"), Some(node));
        let copy = doc.clone_node(node, true).unwrap();
        doc.remove(node);
        doc.free_tree(node);
        let reused = doc.create_element("i");
        assert_eq!(reused.index(), node.index());
        assert_ne!(reused, node);
        doc.append_child(parent, reused).unwrap();
        assert_eq!(doc.find_element_by_id("fresh"), None);
        doc.append_child(parent, copy).unwrap();
        assert_eq!(doc.find_element_by_id("fresh"), Some(copy));
        doc.element_mut(copy)
            .unwrap()
            .attrs
            .insert("id".into(), "edited".into());
        assert_eq!(doc.find_element_by_id("fresh"), None);
        assert_eq!(doc.find_element_by_id("edited"), Some(copy));
        doc.edit_element(copy, "class", |element| {
            element.attrs.insert("id".into(), "renamed".into());
        });
        assert_eq!(doc.find_element_by_id("edited"), None);
        assert_eq!(doc.find_element_by_id("renamed"), Some(copy));
        let fragment = doc.parse_fragment("<i id=added></i>").unwrap();
        assert_eq!(doc.find_element_by_id("added"), None);
        doc.append_child(parent, fragment).unwrap();
        assert!(doc.find_element_by_id("added").is_some());
    }

    #[test]
    fn parses_nested_elements_and_attributes() {
        let document =
            Document::parse(r#"<main data-kind='demo'><p>Hello <span>world</span></p></main>"#)
                .expect("document should parse");
        let html = document.document_element().expect("html should exist");
        let names = |id| {
            document
                .element_children(id)
                .filter_map(|child| document.element(child).map(|element| element.name.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(document.element(html).expect("html").name, "html");
        assert_eq!(names(html), ["head", "body"]);
        let main = element_named(&document, "main");
        let element = document.element(main).expect("main is an element");
        assert_eq!(element.attr("data-kind"), Some("demo"));
        assert_eq!(document.children(main).len(), 1);
        assert_eq!(document.text_content(main), "Hello world");
    }

    #[test]
    fn builds_implied_document_elements_and_end_tags() {
        let outline = |document: &Document| {
            let html = document.document_element().expect("html");
            document.outer_html(html)
        };
        let document = Document::parse(
            "<!doctype html><title>t</title><link rel=icon href=a><p>one<p>two<ul><li>a<li>b</ul><dl><dt>x<dd>y</dl><select><option>1<option>2</select><table><tr><td>c<td>d<tr><th>e</table></p><h1>h<h2>i</h2>",
        )
        .expect("document should parse");
        assert_eq!(
            outline(&document),
            "<html><head><title>t</title><link rel=\"icon\" href=\"a\"></head><body><p>one</p><p>two</p><ul><li>a</li><li>b</li></ul><dl><dt>x</dt><dd>y</dd></dl><select><option>1</option><option>2</option></select><table><tbody><tr><td>c</td><td>d</td></tr><tr><th>e</th></tr></tbody></table><p></p><h1>h</h1><h2>i</h2></body></html>"
        );
        let explicit = Document::parse(
            "<html lang=en><head><style>p{}</style></head>\n<body class=app><p>x</p></body></html>\n<body id=late>",
        )
        .expect("document should parse");
        assert_eq!(
            outline(&explicit),
            "<html lang=\"en\"><head><style>p{}</style></head>\n<body class=\"app\" id=\"late\"><p>x</p>\n</body></html>"
        );
        let empty = Document::parse("").expect("an empty document parses");
        assert_eq!(outline(&empty), "<html><head></head><body></body></html>");
        let svg = Document::parse("<svg><p>kept</p></svg>").expect("document should parse");
        assert_eq!(
            outline(&svg),
            "<html><head></head><body><svg></svg><p>kept</p></body></html>"
        );
    }

    #[test]
    fn keeps_comments_and_template_contents_out_of_the_tree_text() {
        let document = Document::parse(
            "<main>a<!-- note -->b<template id='row'><li>item</li></template></main>",
        )
        .expect("document should parse");
        let main = element_named(&document, "main");
        assert_eq!(document.children(main).len(), 4);
        assert_eq!(
            document.character_data(document.children(main)[1]),
            Some(" note ")
        );
        assert_eq!(document.text_content(main), "ab");
        let template = document
            .find_element_by_id("row")
            .expect("template should exist");
        assert!(document.children(template).is_empty());
        let content = document
            .template_content(template)
            .expect("template has content");
        assert_eq!(document.text_content(content), "item");
        assert_eq!(
            document.outer_html(main),
            "<main>a<!-- note -->b<template id=\"row\"><li>item</li></template></main>"
        );
    }

    #[test]
    fn turns_bogus_declarations_into_comments_as_the_html_parser_does() {
        let document = Document::parse("<!DOCTYPE html><p>down <!> up<?php x ?><!x-y z></p>")
            .expect("document should parse");
        let p = element_named(&document, "p");
        let data: Vec<_> = document
            .children(p)
            .iter()
            .map(|child| document.character_data(*child).unwrap_or_default())
            .collect();
        assert_eq!(data, ["down ", "", " up", "?php x ?", "x-y z"]);
        assert_eq!(
            document.outer_html(p),
            "<p>down <!----> up<!--?php x ?--><!--x-y z--></p>"
        );
    }

    #[test]
    fn reads_the_document_title_and_collapses_its_whitespace() {
        let document = Document::parse(
            "<html><head><title>  Ceri\n  Settings </title></head><body><p>body</p></body></html>",
        )
        .expect("document should parse");
        assert_eq!(document.title().as_deref(), Some("Ceri Settings"));
        assert_eq!(document.body(), Some(element_named(&document, "body")));
        assert_eq!(document.head(), Some(element_named(&document, "head")));

        let untitled = Document::parse("<main><title> </title></main>").expect("should parse");
        assert_eq!(untitled.title(), None);
    }

    #[test]
    fn builds_accessibility_roles_names_and_nodes() {
        let document = Document::parse(
            r#"<main><h1>Settings</h1><button aria-label="Save changes">Save</button><input type="checkbox" aria-label="Enable sync" disabled><a href="/help">Help</a><p hidden>secret</p></main>"#,
        )
        .expect("document should parse");
        let tree = document.accessibility_tree();
        assert_eq!(tree.role, "document");
        let main = &tree.children[0];
        assert_eq!(main.role, "main");
        assert_eq!(main.node, element_named(&document, "main"));
        let summary = main
            .children
            .iter()
            .map(|child| {
                (
                    child.role.as_str(),
                    child.name.as_str(),
                    child.disabled,
                    child.focusable,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            summary,
            vec![
                ("heading", "Settings", false, false),
                ("button", "Save changes", false, true),
                ("checkbox", "Enable sync", true, false),
                ("link", "Help", false, true),
            ]
        );
    }

    #[test]
    fn decodes_entities_and_collects_styles() {
        let document =
            Document::parse("<style>.accent { color: #fff; }</style><p>A &amp; B &#x21;</p>")
                .expect("document should parse");
        assert_eq!(document.style_text(), ".accent { color: #fff; }");
        let paragraph = element_named(&document, "p");
        assert_eq!(document.text_content(paragraph), "A & B !");
        assert_eq!(document.inner_html(paragraph), "A &amp; B !");
    }

    #[test]
    fn builds_broken_markup_as_other_browsers_do() {
        let body = |source: &str| {
            let document = Document::parse(&format!("<!doctype html><body>{source}"))
                .expect("document should parse");
            let body = document.body().expect("body exists");
            document.inner_html(body)
        };
        for (source, built) in [
            // what a table can't hold goes in front of it, its hidden inputs aside
            (
                "<table>a<tr><tool-tip>b</tool-tip><td>c</td><input type=hidden></tr> </table>",
                "a<tool-tip>b</tool-tip><table><tbody><tr><td>c</td><input type=\"hidden\"></tr> </tbody></table>",
            ),
            (
                "<table><tr><td>a<table><td>b</table>c<td>d</table>",
                "<table><tbody><tr><td>a<table><tbody><tr><td>b</td></tr></tbody></table>c</td><td>d</td></tr></tbody></table>",
            ),
            ("<b><p>a</b>b</p>", "<b></b><p><b>a</b>b</p>"),
            (
                "<p><b class=x>a<p>b",
                "<p><b class=\"x\">a</b></p><p><b class=\"x\">b</b></p>",
            ),
            (
                "<a href=1>a<div><a href=2>b",
                "<a href=\"1\">a</a><div><a href=\"1\"></a><a href=\"2\">b</a></div>",
            ),
            ("<div/>a<br/>b", "<div>a<br>b</div>"),
            ("<div>a</span></p>b", "<div>a<p></p>b</div>"),
            (
                "<svg><path/><g/></svg><svg viewbox=1><lineargradient/><div>",
                "<svg><path></path><g></g></svg><svg viewBox=\"1\"><linearGradient></linearGradient></svg><div></div>",
            ),
            (
                "<svg><title><b>a</b></title><![CDATA[<b>]]>",
                "<svg><title><b>a</b></title>&lt;b&gt;</svg>",
            ),
            (
                "a < b <3 &amp &notit; &#x80;<a title='&copy=1&copy;'>",
                "a &lt; b &lt;3 &amp; \u{ac}it; \u{20ac}<a title=\"&amp;copy=1\u{a9}\"></a>",
            ),
            (
                "<textarea>\n<b>a</textarea><title>&lt;</title>",
                "<textarea>&lt;b&gt;a</textarea><title>&lt;</title>",
            ),
            (
                "<script><!--<script></script>a</script>b",
                "<script><!--<script></script>a</script>b",
            ),
            ("a<!--b--!>c<!--d", "a<!--b-->c<!--d-->"),
            ("a<div class='b", "a"),
        ] {
            assert_eq!(body(source), built, "{source}");
        }
    }

    #[test]
    fn reads_fragments_as_their_context_holds_them() {
        let mut document = Document::new();
        for (context, source, built) in [
            ("tr", "<td>a<td>b", "<td>a</td><td>b</td>"),
            ("div", "<td>a<td>b", "ab"),
            ("table", "<tr><td>a", "<tbody><tr><td>a</td></tr></tbody>"),
            ("template", "<tr><td>a", "<tr><td>a</td></tr>"),
            ("title", "<b>&amp;</title>", "&lt;b&gt;&amp;&lt;/title&gt;"),
        ] {
            let context = document.create_element(context);
            let (fragment, _) = document.parse_fragment_in(Some(context), source);
            assert_eq!(document.inner_html(fragment), built, "{source}");
        }
        let svg = document.create_element_ns(Namespace::Svg, "svg");
        let (fragment, _) = document.parse_fragment_in(Some(svg), "<circle/><clippath>");
        let namespaces: Vec<_> = (document.children(fragment).iter())
            .filter_map(|&child| document.element(child))
            .map(|element| (element.name.as_str(), element.namespace))
            .collect();
        assert_eq!(
            namespaces,
            [("circle", Namespace::Svg), ("clipPath", Namespace::Svg)]
        );
        for (source, unfinished) in [
            ("<p>a</p>", false),
            ("<p>a", true),
            ("<p>a</p", true),
            ("a<!--", true),
            ("<script>a", true),
            ("a<", true),
        ] {
            assert_eq!(
                document.parse_fragment_in(None, source).1,
                unfinished,
                "{source}"
            );
        }
    }

    #[test]
    fn controls_keep_the_form_a_table_took_them_out_of() {
        let mut document = Document::parse(
            "<table><form id=f><tr><td><input id=a></td></tr></form></table><input id=b>",
        )
        .expect("document should parse");
        let find = |document: &Document, id| document.find_element_by_id(id).expect("exists");
        let (form, input) = (find(&document, "f"), find(&document, "a"));
        assert!(!document.is_inclusive_ancestor(form, input));
        assert_eq!(document.form_owner(input), Some(form));
        assert_eq!(document.form_owner(find(&document, "b")), None);
        assert_eq!(document.form_controls(form), Some(vec![input]));
        document.remove(form);
        assert_eq!(document.form_owner(input), None);
    }

    #[test]
    fn recovers_from_unterminated_tags() {
        let document = Document::parse("<main").expect("document should parse");
        let body = document.body().expect("body exists");
        assert!(document.children(body).is_empty());
    }

    #[test]
    fn preserves_script_text_that_contains_comparison_operators() {
        let document = Document::parse(
            "<script>if (count < 2) { count = count + 1; }</script><button id='go'>go</button>",
        )
        .expect("document should parse");
        assert_eq!(
            document.script_text(),
            vec!["if (count < 2) { count = count + 1; }".to_string()]
        );
        let script = element_named(&document, "script");
        assert_eq!(
            document.inner_html(script),
            "if (count < 2) { count = count + 1; }"
        );
    }

    #[test]
    fn edits_style_properties_and_removes_empty_ones() {
        let mut document = Document::parse("<button id='go' style='color: red'>go</button>")
            .expect("document should parse");
        let button = document
            .find_element_by_id("go")
            .expect("button should exist");
        assert!(document.set_style_property(button, "backgroundColor", "#fff".to_string()));
        assert_eq!(
            document
                .style_property(button, "background-color")
                .as_deref(),
            Some("#fff")
        );
        assert!(document.set_style_property(button, "color", String::new()));
        assert_eq!(
            document.attribute(button, "style"),
            Some("background-color: #fff")
        );
    }

    #[test]
    fn document_id_queries_index_misses_and_keep_tree_order_after_edits() {
        let mut document =
            Document::parse("<!doctype html><main><i id=first></i><b id=last></b></main>").unwrap();
        let main = document.find_element_by_selector("main").unwrap();
        assert!(
            document
                .find_element_by_selector_within(main, "#missing")
                .is_none()
        );
        assert!(document.element_ids.get().is_none());
        assert!(document.find_element_by_selector("#missing").is_none());
        assert!(document.element_ids.get().is_some());
        let first = document.find_element_by_selector("main > i#first").unwrap();
        let last = document.find_element_by_selector("#last").unwrap();
        assert!(document.find_element_by_selector("b#first").is_none());
        assert!(
            document
                .find_element_by_selector_within(first, "#first")
                .is_none()
        );

        assert!(document.set_attribute(last, "id", "first".into()));
        assert_eq!(
            document.find_elements_by_selector("#first").unwrap(),
            [first, last]
        );
        document.append_child(main, first).unwrap();
        assert_eq!(document.find_element_by_selector("#first"), Some(last));
        document.remove_attribute(last, "id");
        assert_eq!(
            document.find_elements_by_selector("#first").unwrap(),
            [first]
        );
        assert!(document.find_element_by_selector("#last").is_none());
    }

    #[test]
    fn finds_selectors_in_document_order_and_within_a_scope() {
        let document = Document::parse(
            "<main class='shell'><p data-check='first'>one</p><section><p class='card' data-check='second'>two</p></section><p class='direct' data-check='third'>three</p></main>",
        )
        .expect("document should parse");
        let texts = |nodes: Vec<NodeId>| {
            nodes
                .into_iter()
                .map(|node| document.text_content(node))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            texts(
                document
                    .find_elements_by_selector("[data-check]")
                    .expect("valid")
            ),
            vec!["one", "two", "three"]
        );
        let section = document
            .find_element_by_selector("section")
            .expect("section");
        assert_eq!(
            texts(
                document
                    .find_elements_by_selector_within(section, "[data-check]")
                    .expect("valid")
            ),
            vec!["two"]
        );
        assert!(document.find_element_by_selector(".shell .card").is_some());
        assert!(
            document
                .find_element_by_selector(".shell > .direct")
                .is_some()
        );
        assert!(document.find_element_by_selector("section.card").is_none());
        assert!(document.find_elements_by_selector("p[").is_none());
        assert_eq!(
            document
                .find_element_by_selector_within(section, ".shell .card")
                .map(|node| document.text_content(node)),
            Some("two".to_string())
        );
    }

    #[test]
    fn resolves_forms_labels_options_and_radio_groups() {
        let document = Document::parse(
            "<form id='profile'><input id='name' name='name'><fieldset><textarea name='note'></textarea></fieldset><select id='pick'><option>a</option><optgroup><option>b</option></optgroup></select><input type='radio' name='size' id='small'><input type='radio' name='size' id='large'></form><input id='outside' form='profile'><label id='explicit' for='name'>Name</label><label id='wrapped'><span>Remember</span><input id='remember' type='checkbox'></label>",
        )
        .expect("document should parse");
        let id = |value: &str| document.find_element_by_id(value).expect("element exists");
        let form = id("profile");
        assert_eq!(
            document.form_controls(form).map(|controls| controls.len()),
            Some(6)
        );
        assert_eq!(document.form_owner(id("outside")), Some(form));
        assert_eq!(document.form_owner(id("name")), Some(form));
        assert_eq!(
            document.options(id("pick")).map(|options| options.len()),
            Some(2)
        );
        assert_eq!(document.label_control(id("explicit")), Some(id("name")));
        assert_eq!(document.label_control(id("wrapped")), Some(id("remember")));
        assert_eq!(
            document.radio_group(id("small")),
            Some(vec![id("small"), id("large")])
        );
    }

    #[test]
    fn inserting_before_a_trailing_anchor_keeps_the_anchor_last() {
        let mut document = Document::parse("<main><!--end--></main>").unwrap();
        let parent = element_named(&document, "main");
        let anchor = document.children(parent)[0];
        for index in 0..256 {
            let row = document.create_element("div");
            document.insert_before(parent, row, Some(anchor)).unwrap();
            assert_eq!(document.index_in_parent(row), Some(index));
            assert_eq!(document.sibling(anchor, false), Some(row));
        }
        let first = document.children(parent)[0];
        document.insert_before(parent, first, Some(anchor)).unwrap();
        assert_eq!(document.index_in_parent(first), Some(255));
        assert_eq!(document.remove(first), Some((parent, 255)));
        assert_eq!(document.index_in_parent(anchor), Some(255));
    }

    #[test]
    fn the_sibling_at_an_edit_boundary_keeps_its_position() {
        let mut document =
            Document::parse("<main><i></i><b></b><!--end--><small></small></main>").unwrap();
        let list = element_named(&document, "main");
        let removed = document.children(list)[1];
        let marker = document.children(list)[2];
        assert_eq!(document.index_in_parent(marker), Some(2));
        document.remove(removed).unwrap();
        assert_eq!(
            document.known_child_index(document.children(list), marker),
            Some(1)
        );
        let fragment = document.parse_fragment("<b></b><a></a>").unwrap();
        document
            .insert_before(list, fragment, Some(marker))
            .unwrap();
        assert_eq!(
            document.known_child_index(document.children(list), marker),
            Some(3)
        );
        assert_eq!(
            document.sibling(marker, false),
            Some(element_named(&document, "a"))
        );
    }

    #[test]
    fn sibling_positions_follow_reorders_fragments_and_slot_reuse() {
        let mut document = Document::parse(
            "<ul><li class=seed></li>gap<li></li><!--x--><li></li><li></li></ul><ol></ol>",
        )
        .unwrap();
        let list = element_named(&document, "ul");
        let other = element_named(&document, "ol");
        let [a, gap, b, comment, c, d] = *document.children(list) else {
            panic!("expected four items with text and a comment");
        };
        let selected =
            |document: &Document, selector| document.find_elements_by_selector(selector).unwrap();
        assert_eq!(selected(&document, ".seed + li"), [b]);
        assert_eq!(selected(&document, ".seed ~ li"), [b, c, d]);
        document.insert_before(list, d, Some(b)).unwrap();
        let copy = document.clone();
        assert_eq!(copy.index_in_parent(b), Some(3));
        assert_eq!(copy.sibling(b, true), Some(comment));
        assert_eq!(copy.element_sibling(b, true), Some(c));
        assert_eq!(selected(&document, ".seed + li"), [d]);
        assert_eq!(selected(&document, ".seed ~ li"), [d, b, c]);

        let fragment = document.create_fragment();
        document.append_child(fragment, d).unwrap();
        document.append_child(fragment, b).unwrap();
        document.append_child(other, fragment).unwrap();
        assert_eq!(document.element_sibling(c, false), Some(a));
        assert_eq!(document.sibling(gap, true), Some(comment));
        assert_eq!(document.sibling(b, false), Some(d));
        assert_eq!(selected(&document, ".seed ~ li"), [c]);
        assert_eq!(selected(&copy, ".seed ~ li"), [d, b, c]);

        document.remove(b).unwrap();
        assert_eq!(document.index_in_parent(b), None);
        document.free_tree(b);
        let fresh = document.create_element("li");
        assert_eq!(fresh.index(), b.index());
        document.insert_before(other, fresh, Some(d)).unwrap();
        assert_eq!(document.sibling(b, true), None);
        assert_eq!(document.index_in_parent(fresh), Some(0));
        assert_eq!(document.element_sibling(d, false), Some(fresh));
    }

    #[test]
    fn inserts_moves_and_removes_nodes_with_stable_ids() {
        let mut document = Document::parse(
            "<main id='source'><p id='move'>move</p><p id='stay'>stay</p></main><main id='target'><p id='reference'>reference</p></main>",
        )
        .expect("document should parse");
        let id = |document: &Document, value: &str| {
            document.find_element_by_id(value).expect("element exists")
        };
        let (source, target) = (id(&document, "source"), id(&document, "target"));
        let (moved, stay, reference) = (
            id(&document, "move"),
            id(&document, "stay"),
            id(&document, "reference"),
        );
        assert_eq!(
            document.insert_before(target, moved, Some(reference)),
            Ok(vec![moved])
        );
        assert_eq!(document.children(source), &[stay]);
        assert_eq!(document.children(target), &[moved, reference]);
        assert_eq!(document.parent(moved), Some(target));
        assert_eq!(
            document.insert_before(moved, target, None),
            Err(DomError::HierarchyRequest)
        );
        assert_eq!(
            document.insert_before(source, moved, Some(reference)),
            Err(DomError::NotFound)
        );
        assert_eq!(document.remove(moved), Some((target, 0)));
        assert!(!document.is_connected(moved));
        assert_eq!(document.text_content(moved), "move");
        assert!(document.find_element_by_id("move").is_none());
        assert_eq!(document.append_child(stay, moved), Ok(vec![moved]));
        assert!(document.is_connected(moved));
        assert_eq!(document.append_child(target, moved), Ok(vec![moved]));
        assert_eq!(document.remove(moved), Some((target, 1)));
        assert_eq!(document.children(target), &[reference]);
    }

    #[test]
    fn parsing_keeps_detached_roots_but_not_their_attached_children_in_orphans() {
        let mut document = Document::new();
        let other = document.create_element("aside");
        let fragment = document
            .parse_fragment("<p>a<!-- mark -->b</p><template><span>c</span></template>")
            .expect("fragment");
        let template = document.children(fragment)[1];
        let content = document.template_content(template).unwrap();
        assert_eq!(document.take_orphans(), vec![other, fragment]);
        assert_eq!(document.text_content(content), "c");
    }

    #[test]
    fn ordinary_tags_keep_their_namespaces_across_svg_integration_points() {
        let doc = Document::parse(concat!(
            "<html><head><title>Card</title></head><body><main>",
            "<svg><foreignObject><div id='inside'><svg><circle id='dot'/></svg></div>",
            "</foreignObject><circle id='outer'/></svg><p id='after'>Done</p>",
            "</main></body></html>"
        ))
        .unwrap();
        for (id, namespace) in [
            ("inside", Namespace::Html),
            ("dot", Namespace::Svg),
            ("outer", Namespace::Svg),
            ("after", Namespace::Html),
        ] {
            let node = doc.find_element_by_id(id).unwrap();
            assert_eq!(doc.element(node).unwrap().namespace, namespace);
        }
        assert_eq!(doc.title().as_deref(), Some("Card"));
        assert_eq!(doc.text_content(doc.body().unwrap()), "Done");
    }

    #[test]
    fn slot_assignments_follow_renames_reordering_and_light_children() {
        let mut doc=Document::parse("<div id=host><template shadowrootmode=open><slot name=a></slot><slot name=a></slot><slot></slot></template><i slot=a></i>text</div>").unwrap();
        let host = doc.find_element_by_id("host").unwrap();
        let root = doc.shadow_root(host).unwrap();
        let [first, next, default] = *doc.children(root) else {
            panic!()
        };
        let [item, text] = *doc.children(host) else {
            panic!()
        };
        assert_eq!(doc.assigned_slot(item), Some(first));
        assert_eq!(doc.assigned_nodes(first), [item]);
        assert!(doc.assigned_nodes(next).is_empty());
        assert_eq!(doc.assigned_nodes(default), [text]);
        doc.set_attribute(first, "name", "b".into());
        assert_eq!(doc.assigned_slot(item), Some(next));
        assert!(doc.assigned_nodes(first).is_empty());
        doc.set_attribute(item, "slot", "b".into());
        assert_eq!(doc.assigned_nodes(first), [item]);
        doc.remove_attribute(item, "slot");
        assert_eq!(doc.assigned_nodes(default), [item, text]);
        doc.remove_attribute(first, "name");
        assert_eq!(doc.assigned_slot(item), Some(first));
        assert_eq!(doc.assigned_nodes(first), [item, text]);
        doc.append_child(root, first).unwrap();
        assert_eq!(doc.assigned_slot(item), Some(default));
        assert_eq!(doc.assigned_nodes(default), [item, text]);
        doc.append_child(host, item).unwrap();
        assert_eq!(doc.assigned_nodes(default), [text, item]);
    }

    #[test]
    fn whole_document_parse_still_attaches_declarative_shadow_templates() {
        let doc = Document::parse(
            "<main id='host'><template shadowrootmode='open'><b>shadow</b></template>light</main>",
        )
        .expect("document");
        let host = doc.find_element_by_id("host").unwrap();
        assert_eq!(doc.text_content(host), "light");
        assert_eq!(doc.text_content(doc.shadow_root(host).unwrap()), "shadow");
    }

    #[test]
    fn builds_detached_trees_and_inserts_fragments() {
        let mut document = Document::parse("<ul id='list'></ul>").expect("document should parse");
        let list = document
            .find_element_by_id("list")
            .expect("list should exist");
        let fragment = document.create_fragment();
        let first = document.create_element("li");
        let text = document.create_text("one");
        document.append_child(first, text).expect("text appends");
        let second = document.create_element("LI");
        document.append_child(fragment, first).expect("li appends");
        document.append_child(fragment, second).expect("li appends");
        assert_eq!(
            document.element(second).map(Element::tag_name),
            Some("LI".to_string())
        );
        assert_eq!(
            document.append_child(list, fragment),
            Ok(vec![first, second])
        );
        assert!(document.children(fragment).is_empty());
        assert_eq!(document.inner_html(list), "<li>one</li><li></li>");
        assert_eq!(document.tree_order(first, second), Ordering::Less);
        assert_eq!(document.tree_order(text, list), Ordering::Greater);
    }

    #[test]
    fn empty_and_drained_fragments_preserve_the_selector_version() {
        let mut document = Document::new();
        let initial = document.selector_version();
        let empty = document.create_fragment();
        assert_eq!(document.selector_version(), initial);
        assert_eq!(document.free_tree(empty), vec![empty]);
        assert_eq!(document.selector_version(), initial);

        let fragment = document.create_fragment();
        assert_eq!(fragment.index(), empty.index());
        assert!(!document.contains(empty));
        assert_eq!(document.selector_version(), initial);
        let host = document.create_element("main");
        assert_ne!(document.selector_version(), initial);
        document.append_child(fragment, host).unwrap();
        let before = document.selector_version();
        document.append_child(document.root(), fragment).unwrap();
        let inserted = document.selector_version();
        assert_ne!(inserted, before);
        assert_eq!(document.free_tree(fragment), vec![fragment]);
        assert_eq!(document.selector_version(), inserted);

        let shadow = document.attach_shadow(host, true).unwrap();
        assert_eq!(shadow.index(), fragment.index());
        assert!(!document.contains(fragment));
        assert_ne!(document.selector_version(), inserted);
    }

    #[test]
    fn frees_orphaned_trees_and_rejects_their_stale_ids() {
        let mut document = Document::parse("<main id='root'><p id='gone'>gone</p></main>")
            .expect("document should parse");
        assert!(document.take_orphans().is_empty());
        let gone = document.find_element_by_id("gone").expect("paragraph");
        let text = document.children(gone)[0];
        document.remove(gone);
        assert_eq!(document.take_orphans(), vec![gone]);
        assert_eq!(document.free_tree(gone).len(), 2);
        assert!(!document.contains(gone));
        assert!(!document.contains(text));
        let reused = document.create_element("p");
        assert!(document.contains(reused));
        assert!(!document.contains(gone));
        let root = document.find_element_by_id("root").expect("main");
        assert!(document.free_tree(root).is_empty());
    }

    #[test]
    fn clones_splits_and_parses_fragments() {
        let mut document = Document::parse("<p id='text'>hello world</p>").expect("should parse");
        let paragraph = document.find_element_by_id("text").expect("paragraph");
        let copy = document.clone_node(paragraph, true).expect("clone");
        assert_eq!(document.outer_html(copy), "<p id=\"text\">hello world</p>");
        let shallow = document.clone_node(paragraph, false).expect("clone");
        assert!(document.children(shallow).is_empty());
        let text = document.children(paragraph)[0];
        let tail = document.split_text(text, 5).expect("split");
        assert_eq!(document.children(paragraph), &[text, tail]);
        assert_eq!(document.character_data(tail), Some(" world"));
        let fragment = document
            .parse_fragment("<b>bold</b> text")
            .expect("fragment parses");
        assert_eq!(document.children(fragment).len(), 2);
        // an end tag with nothing open to close is dropped
        let stray = document.parse_fragment("<b></i>").expect("fragment parses");
        assert_eq!(document.inner_html(stray), "<b></b>");
        assert_eq!(document.node_text_offset(tail), Some(5));
        assert_eq!(document.text_point(7), Some((tail, 2)));
    }

    #[test]
    fn class_cache_tracks_attribute_inserts_updates_and_removals() {
        let mut element = Element::new("div");
        assert_eq!(element.class_bloom(), 0);
        assert!(element.classes().next().is_none());
        assert!(!element.has_class("alpha"));

        element.attrs.insert("data-a".to_string(), "1".to_string());
        element
            .attrs
            .insert("class".to_string(), "  alpha   beta\tgamma ".to_string());
        element.attrs.insert("id".to_string(), "box1".to_string());
        assert_eq!(element.id_attr(), Some("box1"));
        assert_eq!(
            element.classes().collect::<Vec<_>>(),
            vec!["alpha", "beta", "gamma"]
        );
        assert!(element.has_class("alpha"));
        assert!(element.has_class("beta"));
        assert!(element.has_class_token("gamma", class_bloom_mask("gamma")));
        assert!(!element.has_class("delta"));

        // removing an earlier attribute shifts cached indices without losing class or id
        element.attrs.remove("data-a");
        assert_eq!(element.id_attr(), Some("box1"));
        assert!(element.has_class("beta"));

        element.set_class("alpha gamma".to_string());
        assert_eq!(
            element.classes().collect::<Vec<_>>(),
            vec!["alpha", "gamma"]
        );
        assert!(!element.has_class("beta"));

        element.set_class("alpha gamma delta".to_string());
        assert!(element.has_class("delta"));

        element.attrs.remove("class");
        assert_eq!(element.class_bloom(), 0);
        assert!(element.classes().next().is_none());
        assert!(!element.has_class("alpha"));
        assert_eq!(element.id_attr(), Some("box1"));
    }

    #[test]
    fn decode_entities_handles_html5_named_references_and_bare_ampersand() {
        assert_eq!(
            tokens::decode_text(
                "Rust&rsquo;s crate&mdash;registry &copy; 2026 &hellip;",
                tokens::Nul::Dropped
            ),
            "Rust\u{2019}s crate\u{2014}registry \u{00a9} 2026 \u{2026}"
        );
        assert_eq!(
            tokens::decode_text("a & b &rsquo;c&unknown; &nbsp;d", tokens::Nul::Dropped),
            "a & b \u{2019}c&unknown; \u{00a0}d"
        );
    }

    #[test]
    fn class_cache_handles_empty_single_and_whitespace_only_values() {
        let mut element = Element::new("div");
        element.attrs.insert("class".to_string(), String::new());
        assert_eq!(element.class_bloom(), 0);
        assert!(element.classes().next().is_none());

        element
            .attrs
            .insert("class".to_string(), "solo".to_string());
        assert_eq!(element.class_bloom(), class_bloom_mask("solo"));
        assert_eq!(element.classes().collect::<Vec<_>>(), vec!["solo"]);
        assert!(element.has_class("solo"));
        assert!(!element.has_class("other"));

        element
            .attrs
            .insert("class".to_string(), " \t\n\r\u{000c}".to_string());
        assert_eq!(element.class_bloom(), 0);
        assert!(element.classes().next().is_none());
    }

    #[test]
    fn tokenizer_byte_find_handles_multibyte_utf8_and_quotes() {
        let document = Document::parse_markup(
            "<p id='p' title=\"caf\u{00e9} \u{2603} > ok\" data-alt='a \u{4e2d} b'>x < y \u{1f600} z</p>",
        )
        .expect("document should parse");
        let p = document.find_element_by_id("p").expect("p");
        let element = document.element(p).expect("element");
        assert_eq!(element.attr("title"), Some("caf\u{00e9} \u{2603} > ok"));
        assert_eq!(element.attr("data-alt"), Some("a \u{4e2d} b"));
        assert_eq!(document.text_content(p), "x < y \u{1f600} z");
    }

    #[test]
    fn tags_opened_without_end_stop_nesting() {
        let document = Document::parse_markup(&format!("{}end", "<div>".repeat(5_000)))
            .expect("document should parse");
        let mut deepest = document.root();
        let mut depth = 0;
        while let Some(&child) = document.children(deepest).last() {
            deepest = child;
            depth += 1;
        }
        assert!(depth <= tree::MAX_DEPTH + 2, "{depth} deep");
        assert_eq!(document.text_content(document.root()), "end");
    }
}
