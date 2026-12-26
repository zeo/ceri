use std::collections::HashMap;
use std::rc::Rc;

use super::object::ObjectHandle;

const ENTRIES: usize = 1024;

// where reading a property ends up
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Found {
    Own(u32),
    Held(ObjectHandle, u32),
    Missing,
}

#[derive(Clone)]
struct Entry {
    shape_id: u32,
    key: u32,
    epoch: u32,
    prototype: Option<ObjectHandle>,
    found: Found,
}

// what reads at places that see too many shapes for their own cache found, for all of them
// together. shape id and key zero stand for none
pub(super) struct Lookups {
    entries: Box<[Entry]>,
    keys: HashMap<Rc<str>, u32, std::hash::BuildHasherDefault<crate::hashing::Fast>>,
}

impl Default for Lookups {
    fn default() -> Self {
        let empty = Entry {
            shape_id: 0,
            key: 0,
            epoch: 0,
            prototype: None,
            found: Found::Missing,
        };
        Self {
            entries: vec![empty; ENTRIES].into(),
            keys: HashMap::default(),
        }
    }
}

impl Lookups {
    pub(super) fn key(&mut self, name: &str) -> u32 {
        if let Some(&key) = self.keys.get(name) {
            return key;
        }
        let key = self.keys.len() as u32 + 1;
        self.keys.insert(name.into(), key);
        key
    }

    #[inline(always)]
    fn place(shape_id: u32, key: u32) -> usize {
        (shape_id ^ key.wrapping_mul(0x9E37_79B1) >> 16) as usize % ENTRIES
    }

    // an own property is settled by the shape, anything else also by the prototypes
    #[inline(always)]
    pub(super) fn find(
        &self,
        shape_id: u32,
        key: u32,
        prototype: Option<&ObjectHandle>,
        epoch: u32,
    ) -> Option<&Found> {
        let entry = &self.entries[Self::place(shape_id, key)];
        let matches = entry.shape_id == shape_id
            && entry.key == key
            && (matches!(entry.found, Found::Own(_))
                || (entry.epoch == epoch && entry.prototype.as_ref() == prototype));
        matches.then_some(&entry.found)
    }

    pub(super) fn remember(
        &mut self,
        shape_id: u32,
        key: u32,
        prototype: Option<&ObjectHandle>,
        epoch: u32,
        found: Found,
    ) {
        self.entries[Self::place(shape_id, key)] = Entry {
            shape_id,
            key,
            epoch,
            prototype: prototype.cloned(),
            found,
        };
    }
}
