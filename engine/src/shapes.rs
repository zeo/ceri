// what small shapes drawn on canvases lately cover, as a page that draws a picture over again
// mostly draws the shapes it drew before

use crate::hashing::HashMap;
use crate::svg::{Affine, Coverage, Pen, Segment};
use std::cell::RefCell;

// a shape with more segments or pixels than this is not kept
const MAX_SEGMENTS: usize = 64;
const MAX_PIXELS: usize = 1 << 14;
// the bytes each of the two halves holds
const HALF: usize = 1 << 21;

type Kept = HashMap<Box<[u32]>, Coverage>;

#[derive(Default)]
struct Shapes {
    // the shapes used since the halves last changed places, and those used before that
    recent: Kept,
    older: Kept,
    bytes: usize,
    key: Vec<u32>,
}

impl Shapes {
    fn keep(&mut self, key: Box<[u32]>, coverage: Coverage) {
        // about what the map itself takes for an entry
        const ENTRY: usize = 64;
        let bytes = ENTRY + key.len() * 4 + coverage.values.len();
        if self.bytes + bytes > HALF {
            self.older = std::mem::take(&mut self.recent);
            self.bytes = 0;
        }
        self.bytes += bytes;
        self.recent.insert(key, coverage);
    }

    fn find(&mut self) -> Option<Coverage> {
        if let Some(coverage) = self.recent.get(self.key.as_slice()) {
            return Some(coverage.clone());
        }
        let (key, coverage) = self.older.remove_entry(self.key.as_slice())?;
        self.keep(key, coverage.clone());
        Some(coverage)
    }
}

thread_local! {
    static SHAPES: RefCell<Shapes> = RefCell::default();
}

// lets go of the kept shapes, as a page at rest does of what speeds up its next frame
pub(crate) fn forget() {
    SHAPES.take();
}

// what a path covers, from the last time the same one was drawn or else worked out by `make`,
// which may use nothing but the other arguments
pub(crate) fn coverage(
    path: &[Segment],
    matrix: Affine,
    pen: Option<Pen<'_>>,
    even_odd: bool,
    size: (u32, u32),
    make: impl FnOnce() -> Option<Coverage>,
) -> Option<Coverage> {
    if path.len() > MAX_SEGMENTS || pen.is_some_and(|pen| pen.dash.len() > MAX_SEGMENTS) {
        return make();
    }
    let found = SHAPES.with_borrow_mut(|shapes| {
        write_key(&mut shapes.key, path, matrix, pen, even_odd, size);
        shapes.find()
    });
    if found.is_some() {
        return found;
    }
    let made = make()?;
    if made.values.len() <= MAX_PIXELS {
        SHAPES.with_borrow_mut(|shapes| {
            let key = shapes.key.as_slice().into();
            shapes.keep(key, made.clone());
        });
    }
    Some(made)
}

// everything the coverage depends on, bit for bit; each part tells how long it is, so two
// different shapes never write the same key
fn write_key(
    key: &mut Vec<u32>,
    path: &[Segment],
    matrix: Affine,
    pen: Option<Pen<'_>>,
    even_odd: bool,
    size: (u32, u32),
) {
    key.clear();
    key.extend([size.0, size.1, even_odd.into()]);
    key.extend(matrix.map(f32::to_bits));
    match pen {
        None => key.push(0),
        Some(pen) => {
            key.extend([1, pen.cap as u32, pen.join as u32, pen.dash.len() as u32]);
            key.extend([pen.width, pen.miter_limit, pen.dash_offset].map(f32::to_bits));
            key.extend(pen.dash.iter().map(|length| length.to_bits()));
        }
    }
    for segment in path {
        let (kind, points): (u32, &[(f32, f32)]) = match segment {
            Segment::Move(point) => (0, &[*point]),
            Segment::Line(point) => (1, &[*point]),
            Segment::Cubic(first, second, end) => (2, &[*first, *second, *end]),
            Segment::Close => (3, &[]),
        };
        key.push(kind);
        for (x, y) in points {
            key.extend([x.to_bits(), y.to_bits()]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svg::{IDENTITY, LineCap, LineJoin};

    fn square(x: f32) -> Vec<Segment> {
        vec![
            Segment::Move((x, 1.0)),
            Segment::Line((x + 4.0, 1.0)),
            Segment::Line((x + 4.0, 5.0)),
            Segment::Close,
        ]
    }

    // the coverage, and whether it had to be worked out
    fn draw(path: &[Segment], pen: Option<Pen<'_>>, even_odd: bool) -> (Vec<u8>, bool) {
        let mut made = false;
        let size = (300, 300);
        let coverage = coverage(path, IDENTITY, pen, even_odd, size, || {
            made = true;
            crate::svg::path_coverage(path, IDENTITY, pen, even_odd, size)
        });
        (coverage.expect("a shape on the surface").values, made)
    }

    #[test]
    fn a_shape_drawn_again_covers_the_same_and_any_difference_is_another_shape() {
        forget();
        let pen = Pen {
            width: 2.0,
            cap: LineCap::Butt,
            join: LineJoin::Miter,
            miter_limit: 10.0,
            dash: &[],
            dash_offset: 0.0,
        };
        let pens = [
            pen,
            Pen { width: 3.0, ..pen },
            Pen {
                cap: LineCap::Round,
                ..pen
            },
            Pen {
                join: LineJoin::Bevel,
                ..pen
            },
            Pen {
                miter_limit: 1.0,
                ..pen
            },
            Pen {
                dash: &[2.0, 1.0],
                ..pen
            },
            Pen {
                dash: &[2.0, 1.0],
                dash_offset: 1.0,
                ..pen
            },
        ];
        let mut shapes = vec![
            (square(1.0), None, false),
            (square(1.5), None, false),
            (square(1.0), None, true),
        ];
        shapes.extend(pens.map(|pen| (square(1.0), Some(pen), false)));
        let first = shapes
            .iter()
            .map(|(path, pen, even_odd)| draw(path, *pen, *even_odd))
            .collect::<Vec<_>>();
        for ((path, pen, even_odd), (values, made)) in shapes.iter().zip(first) {
            assert!(made, "{pen:?} {even_odd}");
            assert_eq!(draw(path, *pen, *even_odd), (values, false));
        }
        forget();
        assert!(draw(&square(1.0), None, false).1);
    }

    #[test]
    fn kept_shapes_take_bounded_memory_and_those_in_use_stay() {
        forget();
        let used = square(0.25);
        draw(&used, None, false);
        for step in 0..40_000 {
            draw(&square(step as f32 / 256.0 + 1.0), None, false);
            if step % 100 == 0 {
                assert!(!draw(&used, None, false).1, "after {step} others");
            }
        }
        SHAPES.with_borrow(|shapes| {
            assert!(!shapes.older.is_empty());
            assert!(shapes.bytes <= HALF);
        });
        forget();
    }
}
