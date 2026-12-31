// which names the elements above one have, so that a selector which asks for another is turned
// down before it is matched

use super::*;

const WORDS: usize = 32;

// the names, each by one bit its hash picks. a page is some twenty elements deep with a few names
// on each, which leaves nine bits in ten clear
#[derive(Clone)]
pub(super) struct NamesAbove([u64; WORDS]);

#[derive(Clone, Copy)]
enum Kind {
    Class = 1,
    Id,
    Attribute,
    Tag,
}

// the bit, and never the first one, which stands for none
fn place(kind: Kind, name: &str) -> u16 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ kind as u64;
    for byte in name.bytes() {
        // the case of an attribute name matters in some elements only
        let byte = match kind {
            Kind::Attribute => byte.to_ascii_lowercase(),
            _ => byte,
        };
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    ((hash ^ (hash >> 32)) as usize % (WORDS * 64 - 1) + 1) as u16
}

impl NamesAbove {
    fn add(&mut self, element: &Element) {
        let mut add = |kind, name: &str| {
            let place = place(kind, name);
            self.0[usize::from(place / 64)] |= 1 << (place % 64);
        };
        add(Kind::Tag, &element.name);
        for class in element.classes() {
            add(Kind::Class, class);
        }
        if let Some(id) = element.id_attr() {
            add(Kind::Id, id);
        }
        for name in element.attrs.keys() {
            if !matches!(name.as_str(), "class" | "id" | "style") {
                add(Kind::Attribute, name);
            }
        }
    }
}

// the names a selector asks for above the element it styles, the telling ones first
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) struct AskedAbove([u16; 4]);

impl AskedAbove {
    fn of(mut places: Vec<(u8, u16)>) -> Self {
        places.sort_unstable();
        places.dedup();
        let mut asked = Self::default();
        for (slot, (_, place)) in asked.0.iter_mut().zip(places) {
            *slot = place;
        }
        asked
    }

    pub(super) fn of_parts(parts: &[SelectorPart]) -> Self {
        let mut places = Vec::new();
        for index in (1..parts.len()).rev() {
            let compound = &parts[index - 1].compound;
            // :host is in the tree around the one the element is in
            if compound.mentions_host() {
                break;
            }
            // what is above a sibling is above the element too
            if parts[index].is_beside() {
                continue;
            }
            let classes = compound.classes.iter();
            places.extend(classes.map(|class| (0, place(Kind::Class, class))));
            places.extend(compound.id.iter().map(|id| (0, place(Kind::Id, id))));
            for attribute in &compound.attributes {
                let (AttributeSelector::Exists(name) | AttributeSelector::Match { name, .. }) =
                    attribute;
                if !["class", "id", "style"]
                    .iter()
                    .any(|own| name.eq_ignore_ascii_case(own))
                {
                    places.push((1, place(Kind::Attribute, name)));
                }
            }
            places.extend(compound.tag.iter().map(|tag| (2, place(Kind::Tag, tag))));
        }
        Self::of(places)
    }

    pub(super) fn of_fits(fits: &[Fit]) -> Self {
        let mut places = Vec::new();
        for fit in fits {
            let classes = fit.classes.iter();
            places.extend(classes.map(|class| (0, place(Kind::Class, class))));
            places.extend(fit.id.iter().map(|id| (0, place(Kind::Id, id))));
            places.extend(fit.tag.iter().map(|tag| (2, place(Kind::Tag, tag))));
        }
        Self::of(places)
    }

    #[inline]
    pub(super) fn may_be_in(self, names: &NamesAbove) -> bool {
        self.0
            .iter()
            .all(|&place| place == 0 || names.0[usize::from(place / 64)] & (1 << (place % 64)) != 0)
    }
}

struct Known {
    document: u64,
    selector_version: u64,
    // by the element right above
    below: HashMap<NodeId, Rc<NamesAbove>>,
    none: Rc<NamesAbove>,
}

thread_local! {
    static KNOWN: RefCell<Known> = RefCell::new(Known {
        document: 0,
        selector_version: 0,
        below: HashMap::default(),
        none: Rc::new(NamesAbove([0; WORDS])),
    });
}

pub(super) fn forget() {
    KNOWN.with_borrow_mut(|known| known.below = HashMap::default());
}

pub(super) fn names_above(document: &Document, node: NodeId) -> Rc<NamesAbove> {
    let of = (document.identity(), document.selector_version());
    KNOWN.with_borrow_mut(|known| {
        if (known.document, known.selector_version) != of {
            (known.document, known.selector_version) = of;
            known.below.clear();
        }
        let mut missing = Vec::new();
        let mut above = document.parent_element(node);
        let mut names = loop {
            let Some(parent) = above else {
                break known.none.clone();
            };
            if let Some(names) = known.below.get(&parent) {
                break names.clone();
            }
            missing.push(parent);
            above = document.parent_element(parent);
        };
        for parent in missing.into_iter().rev() {
            if let Some(element) = document.element(parent) {
                Rc::make_mut(&mut names).add(element);
            }
            known.below.insert(parent, names.clone());
        }
        names
    })
}
