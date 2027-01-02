// what has the same look along most of its sides: borders with round corners, and box shadows that
// are blurred. how much of each pixel one covers is kept as a mask, made for the least box with the
// same corners: between them one column and one row stand for all those that look the same, so
// boxes of many sizes share a mask

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use super::rows::{Fold, Tinted};
use super::{Canvas, DeviceBounds, Shape};
use crate::css::{BlendMode, Color};
use crate::filter::{MAX_MASK_SIGMA, blur_mask};

// from this deviation on a blur changes a pixel
pub(super) const LEAST_SIGMA: f32 = 1.0 / 3.0;

// how far from an edge a blur leaves a trace of it
pub(super) fn reach(sigma: f32) -> f32 {
    3.0 * sigma.min(MAX_MASK_SIGMA) + 1.5
}

// two shapes in device pixels, and what is drawn of them
#[derive(Clone, Copy, PartialEq)]
pub(super) struct Framed {
    pub(super) shape: Shape,
    pub(super) frame: Shape,
    pub(super) drawn: Drawn,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Drawn {
    // the shape but for what is in the frame, as a border is, the frame being the padding box
    Ring,
    // the shape blurred by this deviation, outside of the frame, which is the border box
    Shadow(f32),
    // the frame, which is the padding box, but for the shape blurred
    InsetShadow(f32),
}

struct Mask {
    of: Framed,
    covered: Rc<[u8]>,
    used: u64,
}

#[derive(Default)]
pub(super) struct Masks {
    kept: Vec<Mask>,
    clock: u64,
}

impl Masks {
    const MOST: usize = 128;
    const MOST_BYTES: usize = 8 * 1024 * 1024;
    const MOST_BYTES_OF_ONE: usize = 4 * 1024 * 1024;

    fn of(&mut self, framed: Framed, size: (usize, usize)) -> Rc<[u8]> {
        self.clock += 1;
        if let Some(mask) = self.kept.iter_mut().find(|mask| mask.of == framed) {
            mask.used = self.clock;
            return mask.covered.clone();
        }
        let covered: Rc<[u8]> = framed.mask(size).into();
        let bytes = |masks: &[Mask]| masks.iter().map(|mask| mask.covered.len()).sum::<usize>();
        while self.kept.len() >= Self::MOST
            || !self.kept.is_empty() && bytes(&self.kept) + covered.len() > Self::MOST_BYTES
        {
            let oldest = (0..self.kept.len()).min_by_key(|&nth| self.kept[nth].used);
            self.kept.swap_remove(oldest.expect("some are kept"));
        }
        self.kept.push(Mask {
            of: framed,
            covered: covered.clone(),
            used: self.clock,
        });
        covered
    }
}

thread_local! {
    static MASKS: RefCell<Masks> = RefCell::default();
}

pub(super) fn forget() {
    MASKS.take();
}

// the greatest radii at the left, the top, the right and the bottom of a shape
fn rounded(shape: &Shape) -> [f32; 4] {
    let [a, b, c, d] = shape.radii;
    [a.0.max(d.0), a.1.max(b.1), b.0.max(c.0), c.1.max(d.1)]
}

impl Framed {
    fn sigma(&self) -> Option<f32> {
        match self.drawn {
            Drawn::Ring => None,
            Drawn::Shadow(sigma) | Drawn::InsetShadow(sigma) => Some(sigma),
        }
    }

    // how far past the shape that is drawn it goes, and past the edges that are in it
    fn reach(&self) -> f32 {
        self.sigma().map_or(0.0, reach)
    }

    // the one of the two that what is drawn lies around
    fn outer(&self) -> Shape {
        match self.drawn {
            Drawn::InsetShadow(_) => self.frame,
            _ => self.shape,
        }
    }

    // what stays the same from one pixel to the next along either axis, for shapes that start
    // within a mask
    fn folds(&self) -> [Fold; 2] {
        let [shape, frame] =
            [(&self.shape, self.reach().max(1.0)), (&self.frame, 1.0)].map(|(shape, past)| {
                let [left, top, right, bottom] = rounded(shape);
                let across = (shape.x, shape.width, left, right);
                let down = (shape.y, shape.height, top, bottom);
                [across, down].map(|(start, length, near, far)| {
                    (start + near + past, start + length - far - past)
                })
            });
        let fold = |axis: usize| {
            let (one, other) = (shape[axis], frame[axis]);
            Fold::between(one.0.max(other.0), one.1.min(other.1))
        };
        [fold(0), fold(1)]
    }

    fn folded(self, [across, down]: [Fold; 2]) -> Self {
        let fold = |shape: Shape| Shape {
            width: shape.width - across.cut as f32,
            height: shape.height - down.cut as f32,
            ..shape
        };
        Self {
            shape: fold(self.shape),
            frame: fold(self.frame),
            ..self
        }
    }

    // from another corner
    fn moved(self, (x, y): (f32, f32)) -> Self {
        // so that the same box comes out the same wherever it is
        let round = |value: f32| (value * 256.0).round() / 256.0;
        let moved = |shape: Shape| Shape {
            x: round(shape.x - x),
            y: round(shape.y - y),
            width: round(shape.width),
            height: round(shape.height),
            ..shape
        };
        Self {
            shape: moved(self.shape),
            frame: moved(self.frame),
            ..self
        }
    }

    fn mask(&self, (width, height): (usize, usize)) -> Vec<u8> {
        let columns = 0..width as u32;
        // how much of the pixels of a row a shape covers, from the first it touches on
        let cover = |shape: &Shape, row: usize, put: &mut dyn FnMut(Range<usize>, u8)| {
            let y = row as f32 + 0.5;
            let inner = self.drawn == Drawn::Ring && std::ptr::eq(shape, &self.frame);
            // the distance to the inner edge of an elliptic corner is an estimate, which finds some
            // of the pixels beside the shape covered too
            let near = if inner { 1.0 } else { 0.0 };
            let (start, length) = (shape.x - near, shape.width + 2.0 * near);
            let touched = super::narrow_axis(columns.clone(), start, length);
            let empty = shape.width <= 0.0 || shape.height <= 0.0 || touched.is_empty();
            let beside = 0.5 + near;
            if empty || shape.y - y >= beside || y - shape.y - shape.height >= beside {
                return;
            }
            let whole = shape.whole_run(y, touched.clone());
            for column in (touched.start..whole.start).chain(whole.end..touched.end) {
                let center = (column as f32 + 0.5, y);
                let covered = match inner {
                    true => shape.inner_coverage(center),
                    false => shape.coverage(center),
                };
                let column = column as usize;
                put(column..column + 1, (covered * 255.0 + 0.5) as u8);
            }
            put(whole.start as usize..whole.end as usize, 255);
        };
        let mut mask = vec![0; width * height];
        for (row, pixels) in mask.chunks_exact_mut(width).enumerate() {
            cover(&self.shape, row, &mut |run, covered| {
                pixels[run].fill(covered)
            });
        }
        if let Some(sigma) = self.sigma() {
            blur_mask(&mut mask, (width, height), sigma);
        }
        let part = |value: u8, share: u8| {
            let product = u32::from(value) * u32::from(share) + 128;
            ((product + (product >> 8)) >> 8) as u8
        };
        if let Drawn::InsetShadow(_) = self.drawn {
            let blurred = std::mem::replace(&mut mask, vec![0; width * height]);
            let rows = mask.chunks_exact_mut(width);
            for (row, (pixels, blurred)) in rows.zip(blurred.chunks_exact(width)).enumerate() {
                cover(&self.frame, row, &mut |run, covered| {
                    for (pixel, blurred) in pixels[run.clone()].iter_mut().zip(&blurred[run]) {
                        *pixel = part(255 - blurred, covered);
                    }
                });
            }
        } else {
            for (row, pixels) in mask.chunks_exact_mut(width).enumerate() {
                cover(&self.frame, row, &mut |run, covered| match covered {
                    255 => pixels[run].fill(0),
                    _ => pixels[run].iter_mut().for_each(|pixel| {
                        *pixel = part(*pixel, 255 - covered);
                    }),
                });
            }
        }
        mask
    }

    // the parts in the middle that nothing is drawn in, as left, top, right and bottom
    fn holes(&self, corner: (i64, i64), folds: [Fold; 2]) -> [[i64; 4]; 2] {
        if let Drawn::InsetShadow(_) = self.drawn {
            let along = |corner: i64, fold: Fold| {
                let from = corner + i64::from(fold.from);
                (from, from + i64::from(fold.cut))
            };
            let (across, down) = (along(corner.0, folds[0]), along(corner.1, folds[1]));
            return [[across.0, down.0, across.1, down.1]; 2];
        }
        // the frame between the rows of its corners, and between the columns of them
        let Shape {
            x,
            y,
            width,
            height,
            ..
        } = self.frame;
        let [left, top, right, bottom] = rounded(&self.frame);
        let inside = |left: f32, top: f32, right: f32, bottom: f32| {
            [
                (x + left).ceil() as i64,
                (y + top).ceil() as i64,
                (x + width - right).floor() as i64,
                (y + height - bottom).floor() as i64,
            ]
        };
        [inside(0.0, top, 0.0, bottom), inside(left, 0.0, right, 0.0)]
    }
}

impl Canvas {
    pub(super) fn lay_framed(&mut self, framed: Framed, color: Color, bounds: DeviceBounds) {
        let reach = framed.reach();
        let drawn = framed.outer();
        let corner = (
            (drawn.x - reach).floor() as i64,
            (drawn.y - reach).floor() as i64,
        );
        let local = framed.moved((corner.0 as f32, corner.1 as f32));
        let folds = local.folds();
        // the blur takes rows and columns in fours
        let size = |start: f32, length: f32, cut: u32| {
            // and a pixel more, as what rounding takes off an edge can be all there is of one
            let end = (start + length + reach).ceil().max(0.0) as usize + 1;
            (end - cut as usize).next_multiple_of(4)
        };
        let drawn = local.outer();
        let size = (
            size(drawn.x, drawn.width, folds[0].cut),
            size(drawn.y, drawn.height, folds[1].cut),
        );
        if size.0.saturating_mul(size.1) > Masks::MOST_BYTES_OF_ONE {
            // one with too little the same is made for what is painted now, and for as much about
            // that as the blur reads
            let about = reach.ceil() as i64;
            let corner = (
                i64::from(bounds.left) - about,
                i64::from(bounds.top) - about,
            );
            let size = [bounds.right - bounds.left, bounds.bottom - bounds.top]
                .map(|length| (length as usize + 2 * about as usize).next_multiple_of(4));
            let mask = framed
                .moved((corner.0 as f32, corner.1 as f32))
                .mask((size[0], size[1]));
            let tinted = Tinted::new(&mask, size[0], corner, [Fold::default(); 2], color);
            self.lay(&tinted, bounds, 1.0, BlendMode::Normal);
            return;
        }
        let mask = MASKS.with_borrow_mut(|masks| masks.of(local.folded(folds), size));
        let tinted = Tinted::new(&mask, size.0, corner, folds, color);
        let [rows, columns] = framed.holes(corner, folds);
        for part in bounds.around(rows) {
            for part in part.around(columns) {
                self.lay(&tinted, part, 1.0, BlendMode::Normal);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Rect;

    #[test]
    fn a_shadow_is_the_same_from_a_mask_without_its_middle() {
        let corners = [(12.0, 12.0), (3.0, 20.0), (0.0, 0.0), (30.0, 8.0)];
        let boxes = [
            ([(0.0, 0.0); 4], (40.0, 30.0, 180.0, 120.0)),
            (corners, (40.3, 29.5, 180.6, 120.2)),
            ([(60.0, 60.0); 4], (40.0, 30.0, 180.0, 120.0)),
            (corners, (-60.0, 50.0, 190.0, 400.0)),
            (corners, (100.0, 60.0, 24.0, 30.0)),
        ];
        let clip = Rect {
            x: 31.0,
            y: 47.0,
            width: 90.0,
            height: 60.0,
        };
        for (radii, (x, y, width, height)) in boxes {
            for (blur, inset) in [(1.0, false), (3.0, true), (9.0, false), (9.0, true)] {
                for clip in [None, Some(clip)] {
                    let frame = Shape {
                        x,
                        y,
                        width,
                        height,
                        radii,
                    };
                    let shape = Shape {
                        x: x + 2.0,
                        y: y + 3.0,
                        ..frame.outset(if inset { -4.0 } else { 2.0 })
                    };
                    let color = Color::rgba(10, 90, 30, 200);
                    let fresh = || Canvas::scaled(260.0, 190.0, 1.5, Color::WHITE);
                    let (mut folded, mut whole) = (fresh(), fresh());
                    let fill = crate::paint::ShadowFill {
                        shape,
                        blur,
                        frame,
                        inset,
                        color,
                    };
                    folded.fill_shadow(fill, clip);
                    let sigma = blur * 0.75;
                    let shadow = Framed {
                        shape: whole.device_shape(shape),
                        frame: whole.device_shape(frame),
                        drawn: match inset {
                            true => Drawn::InsetShadow(sigma),
                            false => Drawn::Shadow(sigma),
                        },
                    };
                    // from well beyond the picture on
                    let size = (1024, 1024);
                    let mask = shadow.moved((-200.0, -200.0)).mask(size);
                    let unfolded = [Fold::default(); 2];
                    let tinted = Tinted::new(&mask, size.0, (-200, -200), unfolded, color);
                    let all = clip.unwrap_or(Rect {
                        x: 0.0,
                        y: 0.0,
                        width: 260.0,
                        height: 190.0,
                    });
                    let bounds = DeviceBounds::of(&whole, all, None).expect("some of it shows");
                    whole.lay(&tinted, bounds, 1.0, BlendMode::Normal);
                    assert!(
                        folded.pixels == whole.pixels,
                        "{frame:?} blurred {blur} inset {inset} in {clip:?}"
                    );
                }
            }
        }
    }
}
