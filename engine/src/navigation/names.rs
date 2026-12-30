// the classes and ids a page uses, for a host that has more selectors to hide things by than it
// could give every page

use super::Browser;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};

// no selector of anyone's list names one as long as this
const LONGEST: usize = 128;

#[derive(Default)]
pub(crate) struct KnownNames {
    // the document, and how often what its selectors read was written to
    looked_at: Option<(u64, u64)>,
    names: HashSet<u64>,
}

impl KnownNames {
    pub(crate) fn document(&self) -> Option<u64> {
        self.looked_at.map(|(document, _)| document)
    }
}

impl Browser {
    pub(crate) fn has_changed_names(&self, known: &KnownNames) -> bool {
        self.names_stamp()
            .is_some_and(|stamp| known.looked_at != Some(stamp))
    }

    fn names_stamp(&self) -> Option<(u64, u64)> {
        let document = &self.page.as_ref()?.document;
        Some((self.document_id()?, document.borrow().selector_version()))
    }

    // the ones that are not known yet, each with its sign. what is inside of components is left
    // out, as a host's styles do not reach there
    pub(crate) fn new_names(&self, known: &mut KnownNames) -> Vec<String> {
        let Some((page, stamp)) = self.page.as_ref().zip(self.names_stamp()) else {
            return Vec::new();
        };
        if known.document() != Some(stamp.0) {
            known.names.clear();
        }
        known.looked_at = Some(stamp);
        let document = page.document.borrow();
        let mut found = Vec::new();
        let mut note = |sign: char, name: &str| {
            if name.is_empty() || name.len() > LONGEST {
                return;
            }
            let mut hasher = DefaultHasher::new();
            (sign, name).hash(&mut hasher);
            if known.names.insert(hasher.finish()) {
                found.push(format!("{sign}{name}"));
            }
        };
        for element in document
            .descendants(document.root())
            .filter_map(|node| document.element(node))
        {
            element.classes().for_each(|name| note('.', name));
            if let Some(id) = element.attr("id") {
                note('#', id);
            }
        }
        found
    }
}
