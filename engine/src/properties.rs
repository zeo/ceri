use crate::hashing::HashMap;
use std::sync::OnceLock;

// the css properties a declaration block holds, one to a line: a longhand alone, a shorthand
// with the longhands it sets, and an alias with the property it stands for
static NAMES: &str = include_str!("properties.txt");

#[derive(Clone, Copy, Debug)]
pub(crate) struct Property {
    pub(crate) name: &'static str,
    longhands: &'static str,
}

impl Property {
    pub(crate) fn longhands(self) -> impl Iterator<Item = &'static str> {
        self.longhands.split(' ')
    }

    pub(crate) fn is_shorthand(self) -> bool {
        self.longhands != self.name
    }
}

// the names in order, aliases among them
pub(crate) fn names() -> impl Iterator<Item = &'static str> {
    NAMES
        .lines()
        .filter_map(|line| line.split([':', ' ']).next())
}

fn table() -> &'static HashMap<&'static str, Property> {
    static TABLE: OnceLock<HashMap<&'static str, Property>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = HashMap::default();
        let mut aliases = Vec::new();
        for line in NAMES.lines() {
            if let Some((alias, name)) = line.split_once(" = ") {
                aliases.push((alias, name));
                continue;
            }
            let (name, longhands) = line.split_once(": ").unwrap_or((line, line));
            table.insert(name, Property { name, longhands });
        }
        for (alias, name) in aliases {
            if let Some(&property) = table.get(name) {
                table.insert(alias, property);
            }
        }
        table
    })
}

pub(crate) fn find(name: &str) -> Option<Property> {
    table().get(name).copied()
}

// the name of the property a name stands for
pub(crate) fn standard(name: &str) -> &str {
    find(name).map_or(name, |property| property.name)
}

// the css name, an alias kept as one, that script spells as a member of a style object
pub(crate) fn scripted(key: &str) -> Option<&'static str> {
    let spelled = |name: &str| table().get_key_value(name).map(|(name, _)| *name);
    if key == "cssFloat" {
        return spelled("float");
    }
    if !key.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return spelled(key);
    }
    if key.contains('-') {
        return None;
    }
    let mut name = String::with_capacity(key.len() + 4);
    if key.starts_with("webkit") {
        name.push('-');
    }
    for letter in key.chars() {
        if letter.is_ascii_uppercase() {
            name.push('-');
        }
        name.push(letter.to_ascii_lowercase());
    }
    spelled(&name)
}
