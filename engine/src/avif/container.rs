// the boxes of a HEIF file as far as a still picture needs them: which item is the picture,
// where the data of each is and what is said about it

use super::error;
use crate::image::ImageError;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

type Read<T> = Result<T, ImageError>;
type Kind = [u8; 4];

// what this decoder knows of the properties a file can say are essential
const KNOWN: [&Kind; 13] = [
    b"av1C", b"ispe", b"pixi", b"colr", b"auxC", b"irot", b"imir", b"clap", b"a1op", b"lsel",
    b"a1lx", b"pasp", b"clli",
];
const ALPHA: [&[u8]; 2] = [
    b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha\0",
    b"urn:mpeg:hevc:2015:auxid:1\0",
];

pub(super) struct Bytes<'a>(pub(super) &'a [u8]);

impl<'a> Bytes<'a> {
    fn take(&mut self, count: usize) -> Read<&'a [u8]> {
        let (taken, rest) =
            (self.0.split_at_checked(count)).ok_or_else(|| error("a box is cut short"))?;
        self.0 = rest;
        Ok(taken)
    }

    // a number of so many bytes, 0 where it has none
    pub(super) fn number(&mut self, length: usize) -> Read<u64> {
        let bytes = self.take(length)?;
        Ok(bytes
            .iter()
            .fold(0, |value, &byte| value << 8 | u64::from(byte)))
    }

    pub(super) fn short(&mut self) -> Read<u32> {
        Ok(self.number(2)? as u32)
    }

    pub(super) fn long(&mut self) -> Read<u32> {
        Ok(self.number(4)? as u32)
    }

    // the number of an item or how many there are, which has grown over the versions of a box
    pub(super) fn count(&mut self, long: bool) -> Read<u32> {
        if long { self.long() } else { self.short() }
    }

    // the version of a box that has one, and its flags
    pub(super) fn version(&mut self) -> Read<(u32, u32)> {
        let both = self.long()?;
        Ok((both >> 24, both & 0xff_ffff))
    }

    fn next_box(&mut self) -> Read<Option<(Kind, Bytes<'a>)>> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let whole = self.0.len();
        let size = self.long()? as u64;
        let kind = self.take(4)?.try_into().expect("four bytes");
        let size = match size {
            0 => whole as u64,
            1 => self.number(8)?,
            size => size,
        };
        let header = (whole - self.0.len()) as u64;
        let length = size
            .checked_sub(header)
            .and_then(|length| usize::try_from(length).ok());
        let length = length.ok_or_else(|| error("a box is smaller than its header"))?;
        Ok(Some((kind, Bytes(self.take(length)?))))
    }
}

// the brands of a file say so, whichever comes first
pub(crate) fn is_avif(bytes: &[u8]) -> bool {
    let Some((size, rest)) = bytes.split_first_chunk::<4>() else {
        return false;
    };
    let size = (u32::from_be_bytes(*size) as usize).saturating_sub(4);
    let Some(brands) = rest[..size.min(rest.len())].strip_prefix(b"ftyp") else {
        return false;
    };
    (brands.as_chunks::<4>().0.iter().enumerate())
        .any(|(place, brand)| place != 1 && (brand == b"avif" || brand == b"avis"))
}

#[derive(Default)]
struct Item {
    kind: Kind,
    // where its parts start and how long they are, in the file or in the box for data
    parts: Vec<(u64, u64)>,
    inside: bool,
    // the places of its properties among those of all items
    properties: Vec<usize>,
    // the items it is made from
    sources: Vec<u32>,
    alpha: Option<u32>,
    premultiplied: Vec<u32>,
}

pub(super) struct Container<'a> {
    file: &'a [u8],
    data: &'a [u8],
    pub(super) primary: u32,
    items: BTreeMap<u32, Item>,
    properties: Vec<(Kind, &'a [u8])>,
}

impl<'a> Container<'a> {
    pub(super) fn read(file: &'a [u8]) -> Read<Self> {
        let mut container = Self {
            file,
            data: &[],
            primary: 0,
            items: BTreeMap::new(),
            properties: Vec::new(),
        };
        let mut boxes = Bytes(file);
        while let Some((kind, mut inner)) = boxes.next_box()? {
            if &kind == b"meta" {
                inner.version()?;
                container.read_meta(inner)?;
                return Ok(container);
            }
        }
        Err(error("no items"))
    }

    fn read_meta(&mut self, mut boxes: Bytes<'a>) -> Read<()> {
        let mut parts = Vec::new();
        while let Some((kind, mut inner)) = boxes.next_box()? {
            match &kind {
                b"pitm" => {
                    let (version, _) = inner.version()?;
                    self.primary = inner.count(version > 0)?;
                }
                b"idat" => self.data = inner.0,
                _ => parts.push((kind, inner)),
            }
        }
        // in the order in which they build on each other, whatever order they have
        let mut take = |wanted: &Kind| {
            let place = parts.iter().position(|(kind, _)| kind == wanted)?;
            Some(parts.swap_remove(place).1)
        };
        let [items, properties, references, places] =
            [b"iinf", b"iprp", b"iref", b"iloc"].map(|kind| take(kind).unwrap_or(Bytes(&[])));
        self.read_items(items)?;
        self.read_properties(properties)?;
        self.read_references(references)?;
        self.read_places(places)
    }

    fn read_items(&mut self, mut boxes: Bytes) -> Read<()> {
        let (version, _) = boxes.version()?;
        boxes.count(version > 0)?;
        while let Some((kind, mut entry)) = boxes.next_box()? {
            let (version, _) = entry.version()?;
            if &kind == b"infe" && version >= 2 {
                let number = entry.count(version > 2)?;
                let _protection = entry.short()?;
                let kind = entry.take(4)?.try_into().expect("four bytes");
                let item = Item {
                    kind,
                    ..Item::default()
                };
                self.items.insert(number, item);
            }
        }
        Ok(())
    }

    // all properties, and which of them each item has
    fn read_properties(&mut self, mut boxes: Bytes<'a>) -> Read<()> {
        while let Some((kind, mut inner)) = boxes.next_box()? {
            match &kind {
                b"ipco" => {
                    while let Some((kind, property)) = inner.next_box()? {
                        self.properties.push((kind, property.0));
                    }
                }
                b"ipma" => {
                    let (version, flags) = inner.version()?;
                    let long = flags & 1 == 1;
                    let essential = if long { 1 << 15 } else { 1 << 7 };
                    for _ in 0..inner.long()? {
                        let mut item = self.items.get_mut(&inner.count(version > 0)?);
                        if item
                            .as_ref()
                            .is_some_and(|item| !item.properties.is_empty())
                        {
                            return Err(error("an item is described twice"));
                        }
                        for _ in 0..inner.number(1)? {
                            let link = inner.number(1 + usize::from(long))? as usize;
                            let place = (link & !essential).checked_sub(1);
                            let (Some(item), Some(place)) = (&mut item, place) else {
                                continue;
                            };
                            let property = self.properties.get(place);
                            let (kind, _) = property.ok_or_else(|| error("no such property"))?;
                            if link & essential != 0 && !KNOWN.contains(&kind) {
                                // nobody is to use the item who does not know this
                                item.kind = Kind::default();
                            }
                            item.properties.push(place);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn read_references(&mut self, mut boxes: Bytes) -> Read<()> {
        if boxes.0.is_empty() {
            return Ok(());
        }
        let (version, _) = boxes.version()?;
        let mut used = BTreeSet::new();
        while let Some((kind, mut entry)) = boxes.next_box()? {
            let from = entry.count(version > 0)?;
            let mut to = Vec::new();
            for _ in 0..entry.short()? {
                to.push(entry.count(version > 0)?);
            }
            let name = self.properties(from, b"auxC").next();
            let name = name.and_then(|name| name.get(4..)).unwrap_or_default();
            let Some(item) = self.items.get_mut(&from) else {
                continue;
            };
            match &kind {
                b"dimg" => {
                    if !to.iter().all(|&of| used.insert(of)) {
                        return Err(error("an item is used twice"));
                    }
                    item.sources.extend(to);
                }
                b"prem" => item.premultiplied = to,
                b"auxl"
                    if matches!(&item.kind, b"av01" | b"grid")
                        && ALPHA.iter().any(|alpha| name.starts_with(alpha)) =>
                {
                    for of in to {
                        if let Some(item) = self.items.get_mut(&of) {
                            item.alpha = Some(item.alpha.map_or(from, |other| other.min(from)));
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn read_places(&mut self, mut places: Bytes) -> Read<()> {
        let (version, _) = places.version()?;
        let sizes = places.short()? as usize;
        let size = |place: usize| sizes >> (12 - 4 * place) & 15;
        for _ in 0..places.count(version > 1)? {
            let number = places.count(version > 1)?;
            let method = if version > 0 { places.short()? & 15 } else { 0 };
            let _file = places.short()?;
            let base = places.number(size(2))?;
            let count = places.short()?;
            if method > 1 || count > 1 && size(0) + size(1) == 0 {
                return Err(error("an item is placed in an unknown way"));
            }
            let mut item = self.items.get_mut(&number);
            if let Some(item) = &mut item {
                item.inside = method == 1;
            }
            for _ in 0..count {
                if version > 0 {
                    places.take(size(3))?;
                }
                let start = base.checked_add(places.number(size(0))?);
                let start = start.ok_or_else(|| error("an item is too far away"))?;
                let length = places.number(size(1))?;
                if let Some(item) = &mut item
                    && length > 0
                {
                    item.parts.push((start, length));
                }
            }
        }
        Ok(())
    }

    fn item(&self, number: u32) -> Read<&Item> {
        self.items.get(&number).ok_or_else(|| error("no such item"))
    }

    pub(super) fn kind(&self, number: u32) -> Read<Kind> {
        Ok(self.item(number)?.kind)
    }

    pub(super) fn sources(&self, number: u32) -> Read<&[u32]> {
        Ok(&self.item(number)?.sources)
    }

    pub(super) fn alpha(&self, number: u32) -> Option<u32> {
        self.items.get(&number)?.alpha
    }

    pub(super) fn premultiplied(&self, number: u32, alpha: u32) -> bool {
        (self.items.get(&number)).is_some_and(|item| item.premultiplied.contains(&alpha))
    }

    // the properties of a kind, without the headers of their boxes
    pub(super) fn properties(&self, number: u32, kind: &Kind) -> impl Iterator<Item = &'a [u8]> {
        (self.items.get(&number).into_iter())
            .flat_map(|item| &item.properties)
            .map(|&place| self.properties[place])
            .filter(move |(other, _)| other == kind)
            .map(|(_, property)| property)
    }

    // the bytes of an item, of which there may be so many, or else as many as the file has
    pub(super) fn data(&self, number: u32, most: Option<usize>) -> Read<Cow<'a, [u8]>> {
        let item = self.item(number)?;
        let source = if item.inside { self.data } else { self.file };
        let most = most.unwrap_or(self.file.len());
        let mut whole: Cow<[u8]> = Cow::default();
        for &(start, length) in &item.parts {
            let part = usize::try_from(start)
                .ok()
                .zip(usize::try_from(length).ok())
                .and_then(|(start, length)| source.get(start..start.checked_add(length)?))
                .ok_or_else(|| error("an item lies outside of the file"))?;
            if whole.len() + part.len() > most {
                return Err(error("an item has more data than it needs"));
            }
            if whole.is_empty() {
                whole = Cow::Borrowed(part);
            } else {
                whole.to_mut().extend_from_slice(part);
            }
        }
        Ok(whole)
    }
}
