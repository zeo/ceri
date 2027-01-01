// the text of a style sheet, held once however many elements of a page bring the same: every
// component of a kind has its sheets in a shadow tree of its own

use std::cell::RefCell;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::rc::{Rc, Weak};

thread_local! {
    static HELD: RefCell<Held> = RefCell::default();
}

#[derive(Default)]
struct Held {
    by_hash: crate::hashing::HashMap<u64, Vec<Weak<str>>>,
    // how many there may be until those nobody has any more are looked for
    until: usize,
}

// two of them are equal when they are the same one, which is known without reading them
#[derive(Clone, Debug)]
pub(crate) struct SheetString(Rc<str>);

impl From<&str> for SheetString {
    fn from(text: &str) -> Self {
        let mut hasher = crate::hashing::Fast::default();
        text.hash(&mut hasher);
        let hash = hasher.finish();
        HELD.with_borrow_mut(|held| {
            if held.by_hash.len() > held.until {
                held.by_hash.retain(|_, texts| {
                    texts.retain(|text| text.strong_count() > 0);
                    !texts.is_empty()
                });
                held.until = held.by_hash.len() * 2 + 64;
            }
            let alike = held.by_hash.entry(hash).or_default();
            let known = (alike.iter().filter_map(Weak::upgrade)).find(|known| **known == *text);
            Self(known.unwrap_or_else(|| {
                let text: Rc<str> = text.into();
                alike.push(Rc::downgrade(&text));
                text
            }))
        })
    }
}

impl Default for SheetString {
    fn default() -> Self {
        "".into()
    }
}

impl Deref for SheetString {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl PartialEq for SheetString {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for SheetString {}

impl Hash for SheetString {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.as_ptr().hash(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_text_is_held_once_and_no_longer_than_it_is_used() {
        let first = SheetString::from("p { color: red }");
        let again = SheetString::from(String::from("p { color: red }").as_str());
        assert!(first == again && first.as_ptr() == again.as_ptr());
        assert!(first != SheetString::from("p { color: lime }"));
        for number in 0..5_000 {
            let _ = SheetString::from(format!("p {{ order: {number} }}").as_str());
        }
        let held = HELD.with_borrow(|held| held.by_hash.len());
        assert!(held < 500, "{held}");
        assert!(SheetString::from("p { color: red }") == first);
    }
}
