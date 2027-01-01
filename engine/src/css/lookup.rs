// finds the few of many compounds that can concern an element or a changed key

use super::*;

#[derive(Clone, Debug, Default)]
pub(super) struct Lookup {
    // each under one plain part it asks an element for, the most telling one
    by_id: HashMap<String, Vec<usize>>,
    by_class: HashMap<String, Vec<usize>>,
    by_tag: HashMap<String, Vec<usize>>,
    plain: Vec<usize>,
    by_key: HashMap<u64, Vec<usize>>,
    any_key: Vec<usize>,
}

impl Lookup {
    pub(super) fn of_siblings<'a>(uses: impl Iterator<Item = &'a SiblingUse>) -> Self {
        let mut found = Self::default();
        for (index, used) in uses.enumerate() {
            let SiblingUse { fit, keys, .. } = used;
            found.add(index, (&fit.id, &fit.classes, &fit.tag), keys);
        }
        found
    }

    pub(super) fn of_anchors<'a>(anchors: impl Iterator<Item = &'a HasAnchor>) -> Self {
        let mut found = Self::default();
        for (index, anchor) in anchors.enumerate() {
            let parts = (&anchor.id, &anchor.classes, &anchor.tag);
            found.add(index, parts, &anchor.keys);
        }
        found
    }

    // by what the arguments of the anchors end at
    pub(super) fn of_ends<'a>(anchors: impl Iterator<Item = &'a HasAnchor>) -> Self {
        let mut found = Self::default();
        for (index, anchor) in anchors.enumerate() {
            match anchor.relative.selector.parts.last() {
                Some(SelectorPart { compound, .. }) => {
                    let parts = (&compound.id, &compound.classes, &compound.tag);
                    found.add(index, parts, &Keys::default());
                }
                None => found.plain.push(index),
            }
        }
        found
    }

    fn add(
        &mut self,
        index: usize,
        (id, classes, tag): (&Option<String>, &Vec<String>, &Option<String>),
        keys: &Keys,
    ) {
        let place = if let Some(id) = id {
            self.by_id.entry(id.clone()).or_default()
        } else if let Some(class) = classes.first() {
            self.by_class.entry(class.clone()).or_default()
        } else if let Some(tag) = tag {
            self.by_tag.entry(tag.clone()).or_default()
        } else {
            &mut self.plain
        };
        place.push(index);
        if keys.any {
            self.any_key.push(index);
            return;
        }
        for &key in &keys.hashes {
            self.by_key.entry(key).or_default().push(index);
        }
    }

    // those that can fit the element, each once
    pub(super) fn each_for(&self, element: &Element, mut visit: impl FnMut(usize)) {
        self.each_told(element, &mut visit);
        self.plain.iter().for_each(|&index| visit(index));
    }

    // those that an id, a class or a tag of the element tells of
    pub(super) fn each_told(&self, element: &Element, mut visit: impl FnMut(usize)) {
        let of_id = element.id_attr().and_then(|id| self.by_id.get(id));
        let of_tag = self.by_tag.get(&element.name);
        let of_classes = element
            .classes()
            .filter_map(|class| self.by_class.get(class));
        for found in of_classes.chain(of_id).chain(of_tag) {
            found.iter().for_each(|&index| visit(index));
        }
    }

    // those that may fit any element
    pub(super) fn untold(&self) -> &[usize] {
        &self.plain
    }

    // those that read one of the keys, some more than once
    pub(super) fn reading<'a>(&'a self, changed: &'a Changed) -> impl Iterator<Item = usize> + 'a {
        let all = changed.any.then(|| self.by_key.values()).into_iter();
        let keyed = changed.hashes.iter().filter_map(|key| self.by_key.get(key));
        let found = all.flatten().chain(keyed).chain([&self.any_key]);
        found.flatten().copied()
    }
}
