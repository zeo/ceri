// the memory of a picture, which can be larger than the picture. one that goes up or down as a
// whole is not copied: it begins at another row of its memory instead

use super::Moved;
use crate::threads::share_rows;
use std::ops::{Deref, DerefMut, Index, IndexMut, Range, RangeFrom, RangeTo};
use std::slice::SliceIndex;

#[derive(Debug, Default)]
pub(super) struct Pixels {
    held: Vec<u8>,
    start: usize,
    length: usize,
    lent: Option<Lent>,
}

// some rows of another picture, in place of memory of its own. they are asked for by where they
// are in that picture, which has so many bytes before them
#[derive(Debug)]
struct Lent {
    bytes: *mut u8,
    before: usize,
}

// it stands for the &mut [u8] that it is made from
unsafe impl Send for Lent {}
unsafe impl Sync for Lent {}

// a place in a picture, given by one in the whole of it
pub(super) trait Place: SliceIndex<[u8]> {
    fn after(self, before: usize) -> Self;
}

impl Place for usize {
    fn after(self, before: usize) -> Self {
        self - before
    }
}

impl Place for Range<usize> {
    fn after(self, before: usize) -> Self {
        self.start - before..self.end - before
    }
}

impl Place for RangeFrom<usize> {
    fn after(self, before: usize) -> Self {
        self.start - before..
    }
}

impl Place for RangeTo<usize> {
    fn after(self, before: usize) -> Self {
        ..self.end - before
    }
}

impl<P: Place> Index<P> for Pixels {
    type Output = P::Output;

    fn index(&self, place: P) -> &P::Output {
        &(**self)[place.after(self.before())]
    }
}

impl<P: Place> IndexMut<P> for Pixels {
    fn index_mut(&mut self, place: P) -> &mut P::Output {
        let before = self.before();
        &mut (**self)[place.after(before)]
    }
}

// for half of the picture again, in whole pixels
fn with_room(length: usize) -> usize {
    length + length / 8 * 4
}

impl From<Vec<u8>> for Pixels {
    fn from(held: Vec<u8>) -> Self {
        Self {
            start: 0,
            length: held.len(),
            held,
            lent: None,
        }
    }
}

impl From<Pixels> for Vec<u8> {
    fn from(mut pixels: Pixels) -> Self {
        pixels.held.truncate(pixels.start + pixels.length);
        pixels.held.drain(..pixels.start);
        pixels.held
    }
}

impl Clone for Pixels {
    // with as much room, as the copy of a picture that scrolls is what scrolls on
    fn clone(&self) -> Self {
        let mut held = Vec::with_capacity(self.held.capacity());
        held.extend_from_slice(self);
        held.into()
    }
}

impl PartialEq for Pixels {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Deref for Pixels {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match &self.lent {
            // the rows are lent to this alone for as long as it is there
            Some(lent) => unsafe { std::slice::from_raw_parts(lent.bytes, self.length) },
            None => &self.held[self.shown()],
        }
    }
}

impl DerefMut for Pixels {
    fn deref_mut(&mut self) -> &mut [u8] {
        let shown = self.shown();
        match &mut self.lent {
            Some(lent) => unsafe { std::slice::from_raw_parts_mut(lent.bytes, self.length) },
            None => &mut self.held[shown],
        }
    }
}

impl Pixels {
    // all in one color, with the room to scroll
    pub(super) fn filled(pixel: [u8; 4], count: usize) -> Self {
        let mut held = Vec::with_capacity(count + count / 2);
        held.resize(count, pixel);
        held.into_flattened().into()
    }

    fn shown(&self) -> Range<usize> {
        self.start..self.start + self.length
    }

    fn before(&self) -> usize {
        self.lent.as_ref().map_or(0, |lent| lent.before)
    }

    // has threads work on so many of these rows each, as on a picture that holds no others
    pub(super) fn share(
        &mut self,
        rows: Range<usize>,
        stride: usize,
        threads: usize,
        work: impl Fn(&mut Pixels, Range<usize>) + Sync,
    ) {
        let bytes = &mut self[rows.start * stride..rows.end * stride];
        share_rows(bytes, stride, threads, |nth, part| {
            let first = rows.start + nth;
            let mut lent = Pixels {
                held: Vec::new(),
                start: 0,
                length: part.len(),
                lent: Some(Lent {
                    bytes: part.as_mut_ptr(),
                    before: first * stride,
                }),
            };
            work(&mut lent, first..first + part.len() / stride);
        });
    }

    // does what `Moved::apply` does, which copies all that moves
    pub(super) fn apply(&mut self, moved: Moved, stride: usize) {
        let Some(rows) = self.length.checked_div(stride) else {
            return;
        };
        let [left, top, right, bottom] = moved.area.map(|edge| edge as usize);
        let far = moved.by.1.unsigned_abs() as usize;
        let wide = right.saturating_sub(left) * 4;
        // what stays beside the area is copied instead, and what comes into view with it
        let copied = rows * (stride - wide.min(stride)) + far * stride;
        if moved.by.0 != 0
            || (top, bottom) != (0, rows)
            || far == 0
            || far > rows / 2
            || copied * 2 > self.length
        {
            return moved.apply(self, stride);
        }
        let up = moved.by.1 < 0;
        let way = far * stride;
        let room = match up {
            true => self.held.capacity() - self.shown().end,
            false => self.start,
        };
        if room < way {
            self.make_room(up);
        }
        let from = self.start;
        let to = if up { from + way } else { from - way };
        self.hold(to);
        let mut keep = |row: usize| {
            let comes = if up { row + far >= rows } else { row < far };
            let stays = match comes {
                true => [0..stride, 0..0],
                false => [0..left * 4, right * 4..stride],
            };
            for part in stays {
                let source = from + row * stride + part.start;
                let target = to + row * stride + part.start;
                self.held.copy_within(source..source + part.len(), target);
            }
        };
        // no row is read once it was written
        match up {
            true => (0..rows).rev().for_each(&mut keep),
            false => (0..rows).for_each(&mut keep),
        }
        self.start = to;
    }

    fn hold(&mut self, start: usize) {
        if self.held.len() < start + self.length {
            self.held.resize(start + self.length, 0);
        }
    }

    // puts the picture at the end of its memory that it goes away from
    fn make_room(&mut self, up: bool) {
        let whole = self.held.capacity().max(with_room(self.length));
        let start = if up { 0 } else { (whole - self.length) / 4 * 4 };
        if whole == self.held.capacity() {
            self.hold(start);
            let shown = self.shown();
            self.held.copy_within(shown, start);
        } else {
            let mut held = Vec::with_capacity(whole);
            held.resize(start, 0);
            held.extend_from_slice(self);
            self.held = held;
        }
        self.start = start;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::random_pages::{Dice, seeds};

    #[test]
    fn a_picture_that_begins_elsewhere_shows_what_a_moved_one_does() {
        let (mut begun_elsewhere, mut moves) = (0, 0);
        for seed in seeds(200) {
            let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let (width, height) = (8 + dice.below(40), 1 + dice.below(50));
            let stride = width * 4;
            let mut plain: Vec<u8> = (0..stride * height)
                .map(|at| (at * 7 % 251) as u8)
                .collect();
            let mut pixels = match dice.below(2) {
                0 => Pixels::from(plain.clone()),
                _ => Pixels::filled([0; 4], width * height),
            };
            pixels.copy_from_slice(&plain);
            for step in 0..60 {
                let left = [0, 0, 1, 3][dice.below(4)];
                let right = width - [0, 1, 2, 5][dice.below(4)];
                let (top, bottom) = match dice.below(6) {
                    0 => (height / 4, height - height / 4),
                    _ => (0, height),
                };
                let moved = Moved {
                    area: [left, top, right, bottom].map(|edge| edge as u32),
                    by: (
                        [0, 0, 0, 0, 0, 2, -3][dice.below(7)],
                        dice.below(2 * height + 3) as i32 - height as i32 - 1,
                    ),
                };
                let began = pixels.start;
                pixels.apply(moved, stride);
                moved.apply(&mut plain, stride);
                moves += 1;
                begun_elsewhere += usize::from(pixels.start != began);
                assert!(*pixels == *plain, "seed {seed}, step {step}: {moved:?}");
                // what is painted in between lands in both
                let at = dice.below(plain.len());
                (pixels[at], plain[at]) = (step as u8, step as u8);
                if dice.below(9) == 0 {
                    pixels = pixels.clone();
                }
            }
            assert!(pixels.held.len() <= plain.len() * 3 / 2);
            assert!(Vec::from(pixels) == plain, "seed {seed}");
        }
        assert!(begun_elsewhere * 10 > moves, "{begun_elsewhere} of {moves}");
    }
}
