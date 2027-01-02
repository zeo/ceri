// box shadows that are blurred. how much of each pixel one covers is kept as a mask, made for the
// least box with the same corners: between them one column and one row stand for all those that
// look the same, so boxes of many sizes share a mask

use std::cell::RefCell;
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

// in device pixels
#[derive(Clone, Copy, PartialEq)]
pub(super) struct BlurredShadow {
    pub(super) shape: Shape,
    // the border box an outer shadow stays outside of, or the padding box an inset one fills
    pub(super) frame: Shape,
    pub(super) sigma: f32,
    pub(super) inset: bool,
}

struct Mask {
    of: BlurredShadow,
    covered: Rc<[u8]>,
    used: u64,
}

#[derive(Default)]
pub(super) struct Masks {
    kept: Vec<Mask>,
    clock: u64,
}

impl Masks {
    const MOST: usize = 64;
    const MOST_BYTES: usize = 8 * 1024 * 1024;
    const MOST_BYTES_OF_ONE: usize = 4 * 1024 * 1024;

    fn of(&mut self, shadow: BlurredShadow, size: (usize, usize)) -> Rc<[u8]> {
        self.clock += 1;
        if let Some(mask) = self.kept.iter_mut().find(|mask| mask.of == shadow) {
            mask.used = self.clock;
            return mask.covered.clone();
        }
        let covered: Rc<[u8]> = shadow.mask(size).into();
        let bytes = |masks: &[Mask]| masks.iter().map(|mask| mask.covered.len()).sum::<usize>();
        while self.kept.len() >= Self::MOST
            || !self.kept.is_empty() && bytes(&self.kept) + covered.len() > Self::MOST_BYTES
        {
            let oldest = (0..self.kept.len()).min_by_key(|&nth| self.kept[nth].used);
            self.kept.swap_remove(oldest.expect("some are kept"));
        }
        self.kept.push(Mask {
            of: shadow,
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

impl BlurredShadow {
    // what stays the same from one pixel to the next along either axis, for shapes that start
    // within a mask
    fn folds(&self) -> [Fold; 2] {
        let reach = reach(self.sigma);
        let [shape, frame] = [(&self.shape, reach), (&self.frame, 1.0)].map(|(shape, past)| {
            let [a, b, c, d] = shape.radii;
            let across = (shape.x, shape.width, a.0.max(d.0), b.0.max(c.0));
            let down = (shape.y, shape.height, a.1.max(b.1), c.1.max(d.1));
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
        let cover = |shape: &Shape, row: usize, put: &mut dyn FnMut(std::ops::Range<usize>, u8)| {
            let y = row as f32 + 0.5;
            let touched = super::narrow_axis(columns.clone(), shape.x, shape.width);
            let empty = shape.width <= 0.0 || shape.height <= 0.0 || touched.is_empty();
            if empty || shape.y - y >= 0.5 || y - shape.y - shape.height >= 0.5 {
                return;
            }
            let whole = shape.whole_run(y, touched.clone());
            for column in (touched.start..whole.start).chain(whole.end..touched.end) {
                let covered = shape.coverage((column as f32 + 0.5, y));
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
        blur_mask(&mut mask, (width, height), self.sigma);
        let part = |value: u8, share: u8| {
            let product = u32::from(value) * u32::from(share) + 128;
            ((product + (product >> 8)) >> 8) as u8
        };
        if self.inset {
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
}

impl Canvas {
    pub(super) fn lay_shadow(&mut self, shadow: BlurredShadow, color: Color, bounds: DeviceBounds) {
        let reach = reach(shadow.sigma);
        let drawn = if shadow.inset {
            shadow.frame
        } else {
            shadow.shape
        };
        let corner = (
            (drawn.x - reach).floor() as i64,
            (drawn.y - reach).floor() as i64,
        );
        let local = shadow.moved((corner.0 as f32, corner.1 as f32));
        let folds = local.folds();
        // the blur takes rows and columns in fours
        let size = |start: f32, length: f32, cut: u32| {
            // and a pixel more, as what rounding takes off an edge can be all there is of one
            let end = (start + length + reach).ceil().max(0.0) as usize + 1;
            (end - cut as usize).next_multiple_of(4)
        };
        let drawn = if shadow.inset {
            local.frame
        } else {
            local.shape
        };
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
            let mask = shadow
                .moved((corner.0 as f32, corner.1 as f32))
                .mask((size[0], size[1]));
            let tinted = Tinted::new(&mask, size[0], corner, [Fold::default(); 2], color);
            self.lay(&tinted, bounds, 1.0, BlendMode::Normal);
            return;
        }
        let mask = MASKS.with_borrow_mut(|masks| masks.of(local.folded(folds), size));
        let tinted = Tinted::new(&mask, size.0, corner, folds, color);
        for part in bounds.around(shadow.hole(corner, folds)) {
            self.lay(&tinted, part, 1.0, BlendMode::Normal);
        }
    }
}

impl BlurredShadow {
    // the part in the middle that the shadow does not reach, as left, top, right and bottom
    fn hole(&self, corner: (i64, i64), folds: [Fold; 2]) -> [i64; 4] {
        if self.inset {
            let along = |corner: i64, fold: Fold| {
                let from = corner + i64::from(fold.from);
                (from, from + i64::from(fold.cut))
            };
            let (across, down) = (along(corner.0, folds[0]), along(corner.1, folds[1]));
            return [across.0, down.0, across.1, down.1];
        }
        let Shape {
            x,
            y,
            width,
            height,
            radii: [a, b, c, d],
        } = self.frame;
        [
            x.ceil() as i64,
            (y + a.1.max(b.1)).ceil() as i64,
            (x + width).floor() as i64,
            (y + height - c.1.max(d.1)).floor() as i64,
        ]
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
                    let shadow = BlurredShadow {
                        shape: whole.device_shape(shape),
                        frame: whole.device_shape(frame),
                        sigma: blur * 0.75,
                        inset,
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
