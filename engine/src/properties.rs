use crate::hashing::HashMap;
use std::sync::OnceLock;

// the css properties a declaration block holds, one to a line: a longhand alone, a shorthand
// with the longhands it sets, and an alias with the property it stands for
static NAMES: &str = include_str!("properties.txt");

#[derive(Clone, Copy, Debug)]
pub(crate) struct Property {
    pub(crate) name: &'static str,
}

pub(crate) fn find(name: &str) -> Option<Property> {
    static TABLE: OnceLock<HashMap<&'static str, Property>> = OnceLock::new();
    TABLE
        .get_or_init(|| {
            let mut table = HashMap::default();
            let mut aliases = Vec::new();
            for line in NAMES.lines() {
                if let Some((alias, name)) = line.split_once(" = ") {
                    aliases.push((alias, name));
                    continue;
                }
                let name = line.split(": ").next().unwrap_or(line);
                table.insert(name, Property { name });
            }
            for (alias, name) in aliases {
                if let Some(&property) = table.get(name) {
                    table.insert(alias, property);
                }
            }
            table
        })
        .get(name)
        .copied()
}

// the name of the property a name stands for
pub(crate) fn standard(name: &str) -> &str {
    find(name).map_or(name, |property| property.name)
}

// the css name of a property as script spells it on a style object
pub(crate) fn scripted(key: &str) -> Option<Property> {
    if key == "cssFloat" {
        return find("float");
    }
    if !key.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return find(key);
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
    find(&name)
}
