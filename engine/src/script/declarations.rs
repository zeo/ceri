use super::geometry::shortest_sides;
use super::specified::{read_text, value_text};
use crate::css::Declaration;
use crate::properties;
use std::borrow::Cow;

// the declarations of a style attribute, as script reads and edits them
#[derive(Debug, Default, PartialEq)]
pub(super) struct DeclarationBlock(Vec<Declaration>);

// shorthands made of their longhands in order, where one left out repeats the one across
const SIDES: [&str; 11] = [
    "margin",
    "padding",
    "inset",
    "border-width",
    "border-style",
    "border-color",
    "scroll-margin",
    "scroll-padding",
    "gap",
    "overflow",
    "overscroll-behavior",
];

fn longhands(name: &str) -> Vec<&str> {
    match properties::find(name) {
        Some(property) => property.longhands().collect(),
        None => vec![name],
    }
}

fn is_shorthand(name: &str) -> bool {
    properties::find(name).is_some_and(|property| property.is_shorthand())
}

// whether one property sets everything another does
fn covers(name: &str, other: &str) -> bool {
    name == other || is_shorthand(name) && contains(name, other)
}

fn contains(shorthand: &str, other: &str) -> bool {
    let own = longhands(shorthand);
    longhands(other)
        .iter()
        .all(|longhand| own.contains(longhand))
}

// what a declaration gives one of the longhands its property sets, where the engine can tell
fn part(held: &Declaration, longhand: &str) -> Option<String> {
    let place = SIDES.contains(&held.property.as_str()).then(|| {
        longhands(&held.property)
            .iter()
            .position(|own| *own == longhand)
    });
    let Some(Some(place)) = place else {
        return held.part(longhand);
    };
    if crate::css::find_var_function(&held.value).is_some() {
        return None;
    }
    let words = crate::css::split_words(&held.value);
    let word = (words.get(place))
        .or_else(|| words.get(place.checked_sub(2)?))
        .or_else(|| words.first())?;
    Some(word.to_string())
}

fn family(name: &str) -> &str {
    match name {
        "top" | "right" | "bottom" | "left" => "inset",
        "width" | "height" | "inline-size" | "block-size" => "size",
        "min-width" | "min-height" | "max-width" | "max-height" => &name[..3],
        _ => name.split('-').next().unwrap_or_default(),
    }
}

// whether two properties may set one thing between them, as a logical side and a physical one do
fn overlaps(name: &str, other: &str) -> bool {
    let logical = |name: &str| {
        name.split('-')
            .any(|part| matches!(part, "inline" | "block"))
    };
    if name == other || family(name) == family(other) && logical(name) != logical(other) {
        return true;
    }
    (is_shorthand(name) || is_shorthand(other)) && {
        let others = longhands(other);
        longhands(name).iter().any(|own| others.contains(own))
    }
}

impl DeclarationBlock {
    // what is kept of a block's text: the last valid declaration of each property
    pub(super) fn parse(text: &str) -> Self {
        let mut block = Self::default();
        for mut declaration in crate::css::style_declarations(text) {
            declaration.value = value_text(&declaration.property, &declaration.value);
            let stands = |held: &Declaration| held.important && !declaration.important;
            if (block.0.iter())
                .any(|held| stands(held) && covers(&held.property, &declaration.property))
            {
                continue;
            }
            let name = &declaration.property;
            let wide = is_shorthand(name);
            block.0.retain(|held| {
                let replaced = held.property == *name || wide && contains(name, &held.property);
                stands(held) || !replaced
            });
            block.0.push(declaration);
        }
        block
    }

    // the same for an at-rule's descriptors, where the last of each name counts
    pub(super) fn descriptors(text: &str) -> Self {
        let mut block = Self::default();
        for declaration in crate::css::descriptor_declarations(text) {
            block.0.retain(|held| held.property != declaration.property);
            block.0.push(declaration);
        }
        block
    }

    // declares a property, or takes it out for an empty value, and says whether that changed
    // anything; a value the property does not take changes nothing
    pub(super) fn edit(&mut self, name: &str, value: &str, important: bool) -> bool {
        if value.is_empty() {
            return self.remove(properties::standard(name));
        }
        if self.holds(name, value, important) {
            return false;
        }
        let Some(mut declaration) = crate::css::style_declaration(name, value, important) else {
            return false;
        };
        declaration.value = value_text(&declaration.property, &declaration.value);
        if self.holds(&declaration.property, &declaration.value, important) {
            return false;
        }
        self.set(declaration);
        true
    }

    // the text the style is read from again
    pub(super) fn text(&self) -> String {
        self.written(|held| Cow::Borrowed(&held.value))
    }

    // the text script reads
    pub(super) fn read(&self) -> String {
        self.written(|held| Cow::Owned(read_text(&held.property, held.value.clone())))
    }

    fn written(&self, value: impl Fn(&Declaration) -> Cow<'_, str>) -> String {
        let mut text = String::new();
        for declaration in &self.0 {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&declaration.property);
            text.push_str(": ");
            text.push_str(&value(declaration));
            if declaration.important {
                text.push_str(" !important");
            }
            text.push(';');
        }
        text
    }

    pub(super) fn declarations(&self) -> &[Declaration] {
        &self.0
    }

    // every longhand the block sets, which is what its length counts
    pub(super) fn names(&self) -> Vec<&str> {
        let mut names = Vec::new();
        for declaration in &self.0 {
            for name in longhands(&declaration.property) {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        names
    }

    // a property's value as script reads it, and whether it is important
    pub(super) fn get(&self, name: &str) -> Option<(String, bool)> {
        let (value, important) = self.held(name)?;
        Some((read_text(name, value), important))
    }

    fn held(&self, name: &str) -> Option<(String, bool)> {
        let setter = |important: bool| {
            self.0
                .iter()
                .rposition(|held| (held.important || !important) && covers(&held.property, name))
        };
        let composed = SIDES.contains(&name);
        if let Some(at) = setter(true).or_else(|| setter(false)) {
            let held = &self.0[at];
            if held.property != name {
                return Some((part(held, name)?, held.important));
            }
            let amended = self.0.iter().enumerate().any(|(index, other)| {
                (index > at || other.important && !held.important)
                    && index != at
                    && covers(name, &other.property)
            });
            if !amended || !composed {
                return Some((held.value.clone(), held.important));
            }
        }
        if !composed {
            return None;
        }
        let parts = longhands(name)
            .into_iter()
            .map(|longhand| self.held(longhand))
            .collect::<Option<Vec<_>>>()?;
        let important = parts[0].1;
        if parts.iter().any(|part| part.1 != important) {
            return None;
        }
        let values = parts.into_iter().map(|part| part.0).collect();
        Some((shortest_sides(values), important))
    }

    // where a property is declared, when nothing else in the block has a say in it
    fn place(&self, name: &str) -> Option<usize> {
        let at = self.0.iter().position(|held| held.property == *name)?;
        let alone = !self.0.iter().enumerate().any(|(index, held)| {
            index != at && (index > at || held.important) && overlaps(name, &held.property)
        });
        alone.then_some(at)
    }

    pub(super) fn holds(&self, name: &str, value: &str, important: bool) -> bool {
        self.place(name).is_some_and(|at| {
            let held = &self.0[at];
            held.value == value && held.important == important
        })
    }

    pub(super) fn set(&mut self, declaration: Declaration) {
        let name = &declaration.property;
        if let Some(at) = self.place(name) {
            self.0[at] = declaration;
            return;
        }
        let wide = is_shorthand(name);
        self.0
            .retain(|held| held.property != *name && !(wide && contains(name, &held.property)));
        if !declaration.important {
            while let Some(at) =
                (self.0.iter()).position(|held| held.important && covers(&held.property, name))
                && self.carve(at, name)
            {}
        }
        self.0.push(declaration);
    }

    // whether the block changed; a shorthand that cannot be taken apart, such as one holding a
    // var(), stays whole
    pub(super) fn remove(&mut self, name: &str) -> bool {
        let held = self.0.len();
        self.0.retain(|held| !covers(name, &held.property));
        let mut changed = self.0.len() != held;
        while let Some(at) = (self.0.iter()).rposition(|held| covers(&held.property, name))
            && self.carve(at, name)
        {
            changed = true;
        }
        changed
    }

    // replaces a shorthand by the longhands it sets besides those of one property
    fn carve(&mut self, at: usize, name: &str) -> bool {
        let held = &self.0[at];
        let rest = longhands(&held.property)
            .into_iter()
            .filter(|longhand| !covers(name, longhand))
            .filter_map(|longhand| {
                Some(Declaration {
                    property: longhand.to_string(),
                    value: part(held, longhand)?,
                    important: held.important,
                })
            })
            .collect::<Vec<_>>();
        let carved = !rest.is_empty();
        if carved {
            self.0.splice(at..=at, rest);
        }
        carved
    }
}
