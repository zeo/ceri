// what something was made from, told apart by a number instead of by looking through it

use std::ops::{Deref, DerefMut};

// a value with a number that no value had before, and another one whenever it may have changed
pub(crate) struct Watched<T> {
    value: T,
    number: u64,
}

impl<T> Watched<T> {
    pub(super) fn number(this: &Self) -> u64 {
        this.number
    }
}

impl<T> From<T> for Watched<T> {
    fn from(value: T) -> Self {
        Self {
            value,
            number: crate::css::next_identity(),
        }
    }
}

impl<T: Default> Default for Watched<T> {
    fn default() -> Self {
        T::default().into()
    }
}

impl<T> Deref for Watched<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for Watched<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.number = crate::css::next_identity();
        &mut self.value
    }
}
