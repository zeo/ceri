// layers laid over a picture row by row, which threads share. a layer that has the picture's own
// pixels gives its rows as they are, one with a pixel for many or a turned one works them out

use super::{
    BlendMode, Canvas, DeviceBounds, Mask, NO_COLOR, Paint, Ramp, RampShape, RampTable,
    TransformedLayer, conic_offset, in_bytes,
};
use crate::css::Color;
use crate::layout::Rect;
use crate::scaled::{Beyond, Room, Scaled, Step, Texels, premultiplied};
use crate::threads::{share_rows, sharers};
use crate::transform::{Matrix, Unmapping};
use std::ops::Range;

pub(super) trait Rows: Sync {
    // what a thread works them out in
    type Room: Default;
    // the pixels that are worth a thread of their own
    const WORTH_ONE: usize;

    fn row<'a>(&'a self, row: u32, columns: Range<u32>, room: &'a mut Self::Room) -> &'a [[u8; 4]];

    // those of so many columns of a row that all are clear outside of
    fn seen(&self, _row: u32, columns: Range<u32>) -> Range<u32> {
        columns
    }
}

// a layer with the picture's own pixels, and the column and row of the picture it starts at
struct Even<'a> {
    pixels: &'a [u8],
    width: usize,
    at: (i64, i64),
}

impl Rows for Even<'_> {
    type Room = ();
    const WORTH_ONE: usize = 512 * 1024;

    fn row<'a>(&'a self, row: u32, columns: Range<u32>, (): &'a mut ()) -> &'a [[u8; 4]] {
        let down = (i64::from(row) - self.at.1) as usize;
        let across = (i64::from(columns.start) - self.at.0) as usize;
        &self.pixels.as_chunks::<4>().0[down * self.width + across..][..columns.len()]
    }
}

// the pixels of a mask along one axis of which one stands for so many more like it
#[derive(Clone, Copy, Default)]
pub(super) struct Fold {
    pub(super) from: u32,
    pub(super) cut: u32,
}

impl Fold {
    // where all of the whole pixels between two places are the same
    pub(super) fn between(first: f32, last: f32) -> Self {
        let (first, last) = (first.ceil().max(0.0), last.floor());
        if last - first <= 1.0 {
            return Self::default();
        }
        Self {
            from: first as u32,
            cut: (last - first) as u32 - 1,
        }
    }
}

// a color through a mask
pub(super) struct Tinted<'a> {
    mask: &'a [u8],
    width: usize,
    // the column and row of the picture the mask starts at
    at: (i64, i64),
    folds: [Fold; 2],
    // the color through each value of the mask, premultiplied
    through: [[u8; 4]; 256],
}

impl<'a> Tinted<'a> {
    pub(super) fn new(
        mask: &'a [u8],
        width: usize,
        at: (i64, i64),
        folds: [Fold; 2],
        color: Color,
    ) -> Self {
        let alpha = u32::from(color.alpha);
        let part = |channel: u8| (u32::from(channel) * alpha + 127) / 255;
        let color = [part(color.red), part(color.green), part(color.blue), alpha];
        // as skia has it
        let through = |covered: usize| color.map(|part| ((part * (covered as u32 + 1)) >> 8) as u8);
        let mut table = [[0; 4]; 256];
        for (covered, pixel) in table.iter_mut().enumerate().skip(1) {
            *pixel = through(covered);
        }
        Self {
            mask,
            width,
            at,
            folds,
            through: table,
        }
    }
}

impl Rows for Tinted<'_> {
    type Room = Vec<[u8; 4]>;
    const WORTH_ONE: usize = 256 * 1024;

    fn row<'a>(&'a self, row: u32, columns: Range<u32>, room: &'a mut Self::Room) -> &'a [[u8; 4]] {
        let [across, down] = self
            .folds
            .map(|fold| (fold.from as usize, fold.cut as usize));
        let row = (i64::from(row) - self.at.1) as usize;
        let row = row.min(down.0).max(row.saturating_sub(down.1));
        let mask = &self.mask[row * self.width..][..self.width];
        room.resize(columns.len(), [0; 4]);
        // the columns before the one that stands for more, those it stands for, and the rest
        let first = (i64::from(columns.start) - self.at.0) as usize;
        let before = across.0.saturating_sub(first).min(room.len());
        let same = (across.0 + across.1).saturating_sub(first);
        let same = same.clamp(before, room.len());
        let tint = |room: &mut [[u8; 4]], mask: &[u8]| {
            for (pixel, covered) in room.iter_mut().zip(mask) {
                *pixel = self.through[usize::from(*covered)];
            }
        };
        tint(&mut room[..before], &mask[first.min(self.width)..]);
        room[before..same].fill(self.through[usize::from(mask[across.0])]);
        if same < room.len() {
            tint(&mut room[same..], &mask[first + same - across.1..]);
        }
        room
    }
}

// a row that all others are like
pub(super) struct Alike {
    pixels: Vec<[u8; 4]>,
    left: u32,
}

impl Alike {
    pub(super) fn new(pixels: Vec<[u8; 4]>, left: u32) -> Self {
        Self { pixels, left }
    }
}

impl Rows for Alike {
    type Room = ();
    const WORTH_ONE: usize = 512 * 1024;

    fn row<'a>(&'a self, _row: u32, columns: Range<u32>, (): &'a mut ()) -> &'a [[u8; 4]] {
        let at = |column: u32| (column - self.left) as usize;
        &self.pixels[at(columns.start)..at(columns.end)]
    }
}

// a few pixels that come again and again both ways
pub(super) struct Tiled {
    pixels: Vec<[u8; 4]>,
    width: u32,
    // the column and row of the picture that the first of them is for
    at: (u32, u32),
}

impl Rows for Tiled {
    type Room = Vec<[u8; 4]>;
    const WORTH_ONE: usize = 256 * 1024;

    fn row<'a>(&'a self, row: u32, columns: Range<u32>, room: &'a mut Self::Room) -> &'a [[u8; 4]] {
        let width = self.width as usize;
        let down = (row - self.at.1) as usize % (self.pixels.len() / width);
        let line = &self.pixels[down * width..][..width];
        let mut from = (columns.start - self.at.0) as usize % width;
        room.clear();
        while room.len() < columns.len() {
            let more = (width - from).min(columns.len() - room.len());
            room.extend_from_slice(&line[from..][..more]);
            from = 0;
        }
        room
    }
}

// a paint that has one color along each row
pub(super) struct Painted<'a>(pub(super) &'a Paint);

impl Rows for Painted<'_> {
    type Room = Vec<[u8; 4]>;
    const WORTH_ONE: usize = 64 * 1024;

    fn row<'a>(&'a self, row: u32, columns: Range<u32>, room: &'a mut Self::Room) -> &'a [[u8; 4]] {
        let color = self
            .0
            .color_at((columns.start as f32 + 0.5, row as f32 + 0.5));
        let color = premultiplied(color);
        if room.len() != columns.len() || room.first() != Some(&color) {
            room.clear();
            room.resize(columns.len(), color);
        }
        room
    }
}

// a gradient over an area that its tile covers, worked out many pixels at a time. what each of them
// is goes by its own column and row alone
pub(super) struct Graded<'a> {
    ramp: &'a Ramp,
    table: &'a RampTable,
    area: DeviceBounds,
    // where its tile begins, and whether it comes again within the area
    corner: (f32, f32),
    repeat: (bool, bool),
}

impl<'a> Graded<'a> {
    pub(super) fn new(ramp: &'a Ramp, area: DeviceBounds) -> Self {
        let along = |(from, to): (u32, u32), repeat: bool, corner: f32, size: f32| {
            let nth = |pixel: u32| ((pixel as f32 + 0.5 - corner) / size).floor();
            let one = repeat && nth(from) == nth(to - 1);
            match one {
                true => (corner + nth(from) * size, false),
                false => (corner, repeat),
            }
        };
        let (corner, size, repeat) = (ramp.corner, ramp.size, ramp.repeat);
        let across = along((area.left, area.right), repeat.0, corner.0, size.0);
        let down = along((area.top, area.bottom), repeat.1, corner.1, size.1);
        Self {
            ramp,
            table: ramp.table(),
            area,
            corner: (across.0, down.0),
            repeat: (across.1, down.1),
        }
    }

    // a tile of a few pixels that comes again both ways
    pub(super) fn small_tile(&self) -> Option<Tiled> {
        if self.repeat != (true, true) {
            return None;
        }
        // one that ends between two pixels is whole again after a few
        let whole = |size: f32| {
            let many = (1..=4_u8).map(|times| size * f32::from(times));
            let mut whole = many.filter(|size| size.fract() == 0.0 && *size <= 256.0);
            let first = whole.next().filter(|size| *size >= 1.0);
            first.map(|size| size as u32)
        };
        let DeviceBounds {
            left,
            top,
            right,
            bottom,
        } = self.area;
        let (width, height) = (whole(self.ramp.size.0)?, whole(self.ramp.size.1)?);
        if u64::from(width) * u64::from(height) * 2
            > u64::from(right - left) * u64::from(bottom - top)
        {
            return None;
        }
        let (mut pixels, mut room) = (Vec::new(), Vec::new());
        for row in top..top + height {
            pixels.extend_from_slice(self.row(row, left..left + width, &mut room));
        }
        let at = (left, top);
        Some(Tiled { pixels, width, at })
    }

    // how far down its tile a row is
    fn down(&self, row: u32) -> f32 {
        let down = row as f32 + 0.5 - self.corner.1;
        match self.repeat.1 {
            true => down.rem_euclid(self.ramp.size.1),
            false => down,
        }
    }

    // the pixels from a column on, all of a tile that begins at such a place across
    fn grade(&self, pixels: &mut [[u8; 4]], column: u32, tile: f32, down: f32) {
        const MANY: usize = 256;
        let (mut offsets, mut places) = ([0.0_f32; MANY], [0_i32; MANY]);
        let (first, last) = self.ramp.ends();
        let (colors, steps) = (&*self.table.colors, self.table.steps_per_offset);
        for (nth, pixels) in pixels.chunks_mut(MANY).enumerate() {
            let offsets = &mut offsets[..pixels.len()];
            let places = &mut places[..pixels.len()];
            let column = column as i32 + (nth * MANY) as i32;
            match self.ramp.shape {
                RampShape::Linear(start, axis) => {
                    let term = (down - start.1) * axis.1;
                    for (at, offset) in offsets.iter_mut().enumerate() {
                        let across = (column + at as i32) as f32 + 0.5 - tile;
                        *offset = (across - start.0) * axis.0 + term;
                    }
                }
                RampShape::Radial(center, radii) => {
                    let along = (down - center.1) / radii.1;
                    for (at, offset) in offsets.iter_mut().enumerate() {
                        let across = (column + at as i32) as f32 + 0.5 - tile;
                        let beside = (across - center.0) / radii.0;
                        *offset = (beside * beside + along * along).sqrt();
                    }
                }
                RampShape::Conic(center, from, steep) => {
                    for (at, offset) in offsets.iter_mut().enumerate() {
                        let across = (column + at as i32) as f32 + 0.5 - tile;
                        let beside = (across - center.0) * steep;
                        *offset = conic_offset(beside, down - center.1, from);
                    }
                }
            }
            // the first color is for what is before the steps, which a ramp that comes again never
            // has, and the last one for what is after them
            let (mut least, mut most) = (0.0, (colors.len() - 1) as f32);
            if self.ramp.repeating {
                (least, most) = (1.0, most - 1.0);
                let span = last - first;
                let once = 1.0 / span;
                for offset in offsets.iter_mut() {
                    let turns = (*offset - first) * once;
                    let held = if turns > -1e9 { turns } else { -1e9 };
                    let held = if held < 1e9 { held } else { 1e9 };
                    // within the range of whole numbers by now
                    let whole = unsafe { held.to_int_unchecked::<i32>() } as f32;
                    let whole = if whole > turns { whole - 1.0 } else { whole };
                    *offset -= whole * span;
                }
            }
            for (place, offset) in places.iter_mut().zip(offsets.iter()) {
                let step = (*offset - first) * steps + 1.0;
                let step = if step > least { step } else { least };
                let step = if step < most { step } else { most };
                // between the two by now, which also replaced what is no number
                *place = unsafe { step.to_int_unchecked() };
            }
            let mut split = false;
            for (pixel, place) in pixels.iter_mut().zip(places.iter()) {
                *pixel = colors[*place as usize];
                split |= *pixel == NO_COLOR;
            }
            if split {
                for (pixel, offset) in pixels.iter_mut().zip(offsets.iter()) {
                    if *pixel == NO_COLOR {
                        *pixel = in_bytes(self.ramp.sample(*offset));
                    }
                }
            }
        }
    }
}

impl Rows for Graded<'_> {
    type Room = Vec<[u8; 4]>;
    const WORTH_ONE: usize = 128 * 1024;

    fn row<'a>(&'a self, row: u32, columns: Range<u32>, room: &'a mut Self::Room) -> &'a [[u8; 4]] {
        room.resize(columns.len(), [0; 4]);
        let (corner, size, down) = (self.corner.0, self.ramp.size.0, self.down(row));
        if !self.repeat.0 {
            self.grade(room, columns.start, corner, down);
            return room;
        }
        let mut column = columns.start;
        while column < columns.end {
            let nth = ((column as f32 + 0.5 - corner) / size).floor();
            let next = (corner + (nth + 1.0) * size - 0.5).ceil();
            let end = (next as u32).clamp(column + 1, columns.end);
            let pixels = (column - columns.start) as usize..(end - columns.start) as usize;
            self.grade(&mut room[pixels], column, corner + nth * size, down);
            column = end;
        }
        room
    }

    fn seen(&self, row: u32, columns: Range<u32>) -> Range<u32> {
        let Some((first, last)) = self.table.seen else {
            return columns.start..columns.start;
        };
        if self.repeat.0 || self.ramp.repeating {
            return columns;
        }
        // where along the ramp it begins and ends to show, if it does not do so all the way
        let from = self.ramp.ends().0;
        let at = |step: usize| from + step as f32 / self.table.steps_per_offset;
        let begins = (first > 0).then(|| at(first - 1));
        let ends = (last + 1 < self.table.colors.len()).then(|| at(last));
        let down = self.down(row);
        let (low, high) = match self.ramp.shape {
            RampShape::Linear(start, axis) => {
                let place = |offset: f32| (offset - (down - start.1) * axis.1) / axis.0 + start.0;
                let (begins, ends) = (begins.map(place), ends.map(place));
                match axis.0 > 0.0 {
                    true => (begins, ends),
                    false => (ends, begins),
                }
            }
            RampShape::Radial(center, radii) => {
                let along = (down - center.1) / radii.1;
                let reach = ends.map(|ends| {
                    let beside = ends * ends - along * along;
                    beside.max(0.0).sqrt() * radii.0
                });
                let low = reach.map(|reach| center.0 - reach);
                (low, reach.map(|reach| center.0 + reach))
            }
            RampShape::Conic(..) => (None, None),
        };
        // with two pixels more on both sides, as all this is rounded
        let held = |across: f32| {
            (across + self.corner.0).clamp(columns.start as f32, columns.end as f32) as u32
        };
        let low = low.map_or(columns.start, |low| held(low - 2.0));
        let high = high.map_or(columns.end, |high| held(high + 2.0));
        low..high.max(low)
    }
}

// one of another size, and the column and row of the picture that its first ones are for
pub(super) struct Placed<'a> {
    pub(super) scaled: Scaled<'a>,
    pub(super) at: (u32, u32),
}

impl Rows for Placed<'_> {
    type Room = Room;
    const WORTH_ONE: usize = 128 * 1024;

    fn row<'a>(&'a self, row: u32, columns: Range<u32>, room: &'a mut Room) -> &'a [[u8; 4]] {
        let columns = (columns.start - self.at.0) as usize..(columns.end - self.at.0) as usize;
        self.scaled.row((row - self.at.1) as usize, columns, room)
    }
}

// a layer that is drawn transformed: each pixel is pulled back through the inverse projection,
// and what is beyond the layer's edges is clear, which smooths them
pub(super) struct Turned<'a> {
    layer: &'a TransformedLayer,
    unmapping: Unmapping,
    // the layout point at the picture's corner, and its pixels to one of layout
    corner: (f32, f32),
    scale: f32,
}

// a place in a layer, in parts of its pixels across and down. whole numbers come out the same
// whatever part of the row or of the layer is at hand
pub(super) type Place = (i64, i64);

const PARTS: f64 = (1_u64 << 32) as f64;

pub(super) fn place((across, down): (f32, f32)) -> Place {
    (parts(across.into()), parts(down.into()))
}

fn parts(pixels: f64) -> i64 {
    // a place that is exactly between two steps of what is told apart goes to the same one always
    const NUDGE: i64 = 1 << 12;
    (pixels * PARTS).round() as i64 + NUDGE
}

// where a row of the picture goes in a layer: its column numbered 0, and how far on the next one
// and the next row are
struct Way {
    from: Place,
    step: Place,
    down: Place,
}

impl Way {
    #[inline(always)]
    fn place(&self, column: u32) -> Place {
        let column = i64::from(column);
        let along = |from: i64, step: i64| from.wrapping_add(step.wrapping_mul(column));
        (
            along(self.from.0, self.step.0),
            along(self.from.1, self.step.1),
        )
    }

    // the places about a pixel's own whose mean it is in a layer that has more pixels than show,
    // from two of them on the other side as well
    fn about(&self) -> Option<[Place; 2]> {
        let (step, down) = (self.step, self.down);
        let fine = (step.0 as f64).hypot(step.1 as f64) > FINE * PARTS;
        fine.then_some([
            ((step.0 + down.0) / 4, (step.1 + down.1) / 4),
            ((step.0 - down.0) / 4, (step.1 - down.1) / 4),
        ])
    }
}

// from how many of its pixels to one that shows a layer is drawn finer than it shows
const FINE: f64 = 1.5;

impl<'a> Turned<'a> {
    // how many pixels of the picture along each side can go into one before it is laid, which are
    // half of those that one of the layer covers, or one where that is too few to gain by it
    fn pixels_in_one(&self) -> u32 {
        let Some([a, b, _, d, e, _]) = self.unmapping.plane() else {
            return 1;
        };
        let step = a.hypot(d).max(b.hypot(e)) * self.layer.canvas.scale / self.scale;
        match (0.5 / step).log2() {
            times if times >= 1.0 => 1 << (times as u32).min(6),
            _ => 1,
        }
    }

    // the same where the layer is neither turned nor leant, only larger or smaller
    fn along_the_axes(&self, bounds: DeviceBounds) -> Option<Placed<'a>> {
        let [_, b, _, d, ..] = self.unmapping.plane()?;
        if b != 0.0 || d != 0.0 {
            return None;
        }
        let canvas = &self.layer.canvas;
        // in 1024ths, which there are numbers for wherever in a layer it is
        let pixels = |place: i64| (place >> 22) as f32 / 1024.0;
        let across = |column: u32| {
            let place = self.way(bounds.top)?.place(column).0;
            Some(Step::at(pixels(place), canvas.width, Beyond::Clear))
        };
        let down = |row: u32| {
            let place = self.way(row)?.place(bounds.left).1;
            Some(Step::at(pixels(place), canvas.height, Beyond::Clear))
        };
        Some(Placed {
            scaled: Scaled::new(
                Texels::Premultiplied(canvas.pixels.as_chunks().0),
                canvas.width,
                (bounds.left..bounds.right)
                    .map(across)
                    .collect::<Option<_>>()?,
                (bounds.top..bounds.bottom)
                    .map(down)
                    .collect::<Option<_>>()?,
            ),
            at: (bounds.left, bounds.top),
        })
    }

    fn way(&self, row: u32) -> Option<Way> {
        let [a, b, c, d, e, f] = self.unmapping.plane()?.map(f64::from);
        let (layer, scale) = (self.layer, f64::from(self.scale));
        let finer = f64::from(layer.canvas.scale);
        let x = 0.5 / scale + f64::from(self.corner.0);
        let y = (f64::from(row) + 0.5) / scale + f64::from(self.corner.1);
        let place = |at: f64, origin: f32, cut: f32| {
            parts((at - f64::from(origin)) * finer - 0.5) - ((cut as i64) << 32)
        };
        let along = |by: f64| (by * finer / scale * PARTS).round() as i64;
        Some(Way {
            from: (
                place(a * x + b * y + c, layer.origin.0, layer.cut.0),
                place(d * x + e * y + f, layer.origin.1, layer.cut.1),
            ),
            step: (along(a), along(d)),
            down: (along(b), along(e)),
        })
    }
}

impl Rows for Turned<'_> {
    type Room = Vec<[u8; 4]>;
    const WORTH_ONE: usize = 48 * 1024;

    fn row<'a>(&'a self, row: u32, columns: Range<u32>, room: &'a mut Self::Room) -> &'a [[u8; 4]] {
        let canvas = &self.layer.canvas;
        room.clear();
        room.resize(columns.len(), [0; 4]);
        let Some(way) = self.way(row) else {
            let spot = |column: u32, (across, down): (f32, f32)| {
                let x = (column as f32 + 0.5 + across) / self.scale + self.corner.0;
                let y = (row as f32 + 0.5 + down) / self.scale + self.corner.1;
                let (x, y) = self.unmapping.point(x, y)?;
                Some((
                    (x - self.layer.origin.0) * canvas.scale - 0.5 - self.layer.cut.0,
                    (y - self.layer.origin.1) * canvas.scale - 0.5 - self.layer.cut.1,
                ))
            };
            let middle = (columns.start + columns.end) / 2;
            let fine = [0.0, 1.0].map(|across| spot(middle, (across, 0.0)));
            let fine = matches!(fine, [Some(one), Some(next)]
                if f64::from((next.0 - one.0).hypot(next.1 - one.1)) > FINE);
            let sample = |at: Option<(f32, f32)>| at.map_or([0; 4], |at| canvas.sample(place(at)));
            for (column, pixel) in columns.zip(&mut *room) {
                *pixel = if fine {
                    let about = [(-0.25, -0.25), (0.25, -0.25), (-0.25, 0.25), (0.25, 0.25)];
                    mean(about.map(|by| sample(spot(column, by))))
                } else {
                    sample(spot(column, (0.0, 0.0)))
                };
            }
            return room;
        };
        let about = way.about();
        let (width, height) = (f64::from(canvas.width), f64::from(canvas.height));
        // which of the columns have their places from one to another along both sides
        let first = f64::from(columns.start);
        let pixels = |place: i64| place as f64 / PARTS;
        let step = (pixels(way.step.0), pixels(way.step.1));
        let begin = (
            pixels(way.from.0) + step.0 * first,
            pixels(way.from.1) + step.1 * first,
        );
        let inside = |least: f64, most: (f64, f64)| {
            let mut run = 0.0_f64..columns.len() as f64;
            // a layer squeezed flat can be smaller than what a pixel reads of it
            if most.0 < least || most.1 < least {
                run.end = 0.0;
            }
            for (from, step, most) in [(begin.0, step.0, most.0), (begin.1, step.1, most.1)] {
                if step.abs() < 1e-9 {
                    if from < least || from > most {
                        run.end = 0.0;
                    }
                    continue;
                }
                let (one, other) = ((least - from) / step, (most - from) / step);
                run.start = run.start.max(one.min(other));
                run.end = run.end.min(one.max(other));
            }
            run
        };
        // how far from its own place a pixel reads
        let kept =
            (about.iter().flatten()).fold(0, |most, at| at.0.abs().max(at.1.abs()).max(most));
        let kept = pixels(kept).ceil();
        let reached = inside(-1.0 - kept, (width + kept, height + kept));
        let first = reached.start.floor().max(0.0) as usize;
        let last = ((reached.end.ceil() + 1.0).max(0.0) as usize).min(columns.len());
        // what needs no look at the edges
        let whole = inside(kept, (width - 1.0 - kept, height - 1.0 - kept));
        let whole_first = (whole.start.ceil() as usize + 1).clamp(first, last.max(first));
        let whole_last =
            ((whole.end.floor() - 1.0).max(0.0) as usize).clamp(whole_first, last.max(whole_first));
        let place = |nth: usize| way.place(columns.start + nth as u32);
        for nth in (first..whole_first).chain(whole_last..last) {
            let (across, down) = place(nth);
            room[nth] = match about {
                None => canvas.sample((across, down)),
                Some([(a, b), (c, d)]) => mean([
                    canvas.sample((across + a, down + b)),
                    canvas.sample((across - a, down - b)),
                    canvas.sample((across + c, down + d)),
                    canvas.sample((across - c, down - d)),
                ]),
            };
        }
        let pixels = canvas.pixels.as_chunks::<4>().0;
        let wide = canvas.width as usize;
        let run = whole_first..whole_last;
        let Some([(a, b), (c, d)]) = about else {
            for nth in run {
                room[nth] = between(pixels, wide, place(nth));
            }
            return room;
        };
        for nth in run {
            let (across, down) = place(nth);
            room[nth] = mean([
                between(pixels, wide, (across + a, down + b)),
                between(pixels, wide, (across - a, down - b)),
                between(pixels, wide, (across + c, down + d)),
                between(pixels, wide, (across - c, down - d)),
            ]);
        }
        room
    }
}

// what lies at a place with pixels on all sides
#[inline(always)]
fn between(pixels: &[[u8; 4]], wide: usize, (across, down): Place) -> [u8; 4] {
    let (left, top) = ((across >> 32) as usize, (down >> 32) as usize);
    let pair = |row: usize| -> [[u8; 4]; 2] {
        let pair = pixels[row * wide + left..][..2].try_into();
        pair.expect("two pixels")
    };
    tap(pair(top), pair(top + 1), past((across, down)))
}

// how far a place is beyond the pixel it is at, in 256ths
#[inline(always)]
fn past((across, down): Place) -> (u16, u16) {
    (((across >> 24) & 255) as u16, ((down >> 24) & 255) as u16)
}

#[inline(always)]
fn mean(of: [[u8; 4]; 4]) -> [u8; 4] {
    // every other channel has room for the sum of four
    let (mut even, mut odd) = (0x0002_0002_u32, 0x0002_0002_u32);
    for pixel in of {
        let pixel = u32::from_le_bytes(pixel);
        even += pixel & 0x00FF_00FF;
        odd += (pixel >> 8) & 0x00FF_00FF;
    }
    (((even >> 2) & 0x00FF_00FF) | (((odd >> 2) & 0x00FF_00FF) << 8)).to_le_bytes()
}

// what lies between four pixels, so many 256ths on from the left and from the top
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn tap(above: [[u8; 4]; 2], below: [[u8; 4]; 2], (right, down): (u16, u16)) -> [u8; 4] {
    use std::arch::x86_64::*;
    let whole = |pair: [[u8; 4]; 2]| {
        let pair: &[u8; 8] = pair.as_flattened().try_into().expect("two pixels");
        i64::from_le_bytes(*pair)
    };
    // these are in every x86_64 processor
    unsafe {
        let wide = |pair| _mm_unpacklo_epi8(_mm_cvtsi64_si128(whole(pair)), _mm_setzero_si128());
        // in 128ths, which leaves room for a sign
        let both = _mm_srli_epi16::<1>(_mm_add_epi16(
            _mm_mullo_epi16(wide(above), _mm_set1_epi16((256 - down) as i16)),
            _mm_mullo_epi16(wide(below), _mm_set1_epi16(down as i16)),
        ));
        let apart = _mm_sub_epi16(_mm_unpackhi_epi64(both, both), both);
        let on = _mm_mulhi_epi16(apart, _mm_set1_epi16((right << 7) as i16));
        let sum = _mm_add_epi16(
            _mm_add_epi16(both, _mm_slli_epi16::<1>(on)),
            _mm_set1_epi16(64),
        );
        let whole = _mm_srli_epi16::<7>(sum);
        _mm_cvtsi128_si32(_mm_packus_epi16(whole, whole)).to_le_bytes()
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn tap(above: [[u8; 4]; 2], below: [[u8; 4]; 2], (right, down): (u16, u16)) -> [u8; 4] {
    std::array::from_fn(|channel| {
        let of = |at: usize| {
            let (above, below) = (i32::from(above[at][channel]), i32::from(below[at][channel]));
            (above * (256 - i32::from(down)) + below * i32::from(down)) / 2
        };
        let (left, apart) = (of(0), of(1) - of(0));
        let on = (apart * (i32::from(right) << 7)) >> 16;
        ((left + on * 2 + 64) >> 7) as u8
    })
}

impl Canvas {
    // what shows at a place between the pixels, which is clear beyond the edges
    pub(super) fn sample(&self, place: Place) -> [u8; 4] {
        let (width, height) = (i64::from(self.width), i64::from(self.height));
        let (left, top) = (place.0 >> 32, place.1 >> 32);
        if left < -1 || top < -1 || left >= width || top >= height {
            return [0; 4];
        }
        let pixels = self.pixels.as_chunks::<4>().0;
        let pair = |row: i64| {
            [left, left + 1].map(|column| {
                if row < 0 || row >= height || column < 0 || column >= width {
                    [0; 4]
                } else {
                    pixels[(row * width + column) as usize]
                }
            })
        };
        tap(pair(top), pair(top + 1), past(place))
    }

    // how much of each of these pixels of a row the masks let through
    fn let_through(&self, row: u32, columns: Range<u32>, shares: &mut Vec<f32>) {
        shares.clear();
        shares.resize(columns.len(), 1.0);
        for mask in &self.masks {
            if let Mask::Alpha {
                left,
                top,
                width,
                alpha,
            } = mask
            {
                let held = row
                    .checked_sub(*top)
                    .and_then(|down| alpha.get(down as usize * *width as usize..))
                    .map_or(&[][..], |rest| &rest[..rest.len().min(*width as usize)]);
                let before = left
                    .saturating_sub(columns.start)
                    .min(columns.end - columns.start);
                let (clear, rest) = shares.split_at_mut(before as usize);
                clear.fill(0.0);
                let skipped = columns.start.saturating_sub(*left) as usize;
                let held = held.get(skipped..).unwrap_or_default();
                for (share, alpha) in rest.iter_mut().zip(held) {
                    *share *= f32::from(*alpha) / 255.0;
                }
                let beyond = held.len().min(rest.len());
                rest[beyond..].fill(0.0);
                continue;
            }
            let middle = row as f32 + 0.5;
            let (touched, whole) = match mask {
                Mask::Rounded(shape) => shape.runs(middle, columns.clone()),
                Mask::Background(shape) => {
                    (columns.clone(), shape.whole_run(middle, columns.clone()))
                }
                _ => (columns.clone(), columns.start..columns.start),
            };
            let at = |column: u32| (column - columns.start) as usize;
            shares[..at(touched.start)].fill(0.0);
            shares[at(touched.end)..].fill(0.0);
            for column in (touched.start..whole.start).chain(whole.end..touched.end) {
                let share = &mut shares[at(column)];
                if *share > 0.0 {
                    *share *= mask.coverage((column as f32 + 0.5, middle));
                }
            }
        }
    }

    // lays a layer over this surface inside the bounds, at the given group opacity
    pub(super) fn lay<R: Rows>(
        &mut self,
        layer: &R,
        bounds: DeviceBounds,
        opacity: f32,
        mode: BlendMode,
    ) {
        let [left, top, right, bottom] =
            self.within_masks([bounds.left, bounds.top, bounds.right, bounds.bottom]);
        if left >= right || top >= bottom {
            return;
        }
        let opacity = opacity.clamp(0.0, 1.0);
        let columns = left..right;
        let stride = self.width as usize * 4;
        let threads = sharers(columns.len() * (bottom - top) as usize, R::WORTH_ONE);
        let unmasked_all = self.masks_cover_rect(left, top, right, bottom);
        let mut pixels = std::mem::take(&mut self.pixels);
        let onto = &*self;
        let rows = top as usize * stride..bottom as usize * stride;
        share_rows(&mut pixels[rows], stride, threads, |first, part| {
            let (mut room, mut shares) = (R::Room::default(), Vec::new());
            for (nth, targets) in part.chunks_mut(stride).enumerate() {
                let row = top + (first + nth) as u32;
                let columns = layer.seen(row, columns.clone());
                if columns.is_empty() {
                    continue;
                }
                let (left, right) = (columns.start, columns.end);
                let source = layer.row(row, columns.clone(), &mut room);
                let target = &mut targets[left as usize * 4..right as usize * 4];
                let target = target.as_chunks_mut::<4>().0;
                let whole = if unmasked_all {
                    columns.clone()
                } else {
                    onto.masks_whole_run(row as f32 + 0.5, columns.clone())
                };
                let whole = (whole.start - left) as usize..(whole.end - left) as usize;
                crate::blend::lay_row(
                    &mut target[whole.clone()],
                    &source[whole.clone()],
                    opacity,
                    mode,
                );
                for part in [0..whole.start, whole.end..target.len()] {
                    if part.is_empty() {
                        continue;
                    }
                    let columns = left + part.start as u32..left + part.end as u32;
                    onto.let_through(row, columns, &mut shares);
                    crate::blend::lay_shares(
                        &mut target[part.clone()],
                        &source[part],
                        (&shares, opacity),
                        mode,
                    );
                }
            }
        });
        self.pixels = pixels;
    }

    // the layer's pixels inside the bounds, at the place it has on this surface
    pub(super) fn lay_layer(
        &mut self,
        (pixels, size, shift, scale): (&[u8], (u32, u32), (f32, f32), f32),
        bounds: DeviceBounds,
        opacity: f32,
        mode: BlendMode,
    ) {
        let origin = |from: f32, to: f32| ((from - to) * self.scale).round() as i64;
        let at = (origin(shift.0, self.shift.0), origin(shift.1, self.shift.1));
        let many = (self.scale / scale).round().max(1.0) as u32;
        let end = |at: i64, length: u32| at + i64::from(length) * i64::from(many);
        let left = i64::from(bounds.left).max(at.0);
        let top = i64::from(bounds.top).max(at.1);
        let right = i64::from(bounds.right).min(end(at.0, size.0));
        let bottom = i64::from(bounds.bottom).min(end(at.1, size.1));
        if right <= left || bottom <= top {
            return;
        }
        let bounds = DeviceBounds {
            left: left as u32,
            top: top as u32,
            right: right as u32,
            bottom: bottom as u32,
        };
        let size = (size.0 as usize, size.1 as usize);
        if many == 1 {
            let width = size.0;
            return self.lay(&Even { pixels, width, at }, bounds, opacity, mode);
        }
        let many = many as usize;
        let steps = |from: u32, to: u32, at: i64, length: usize| {
            let place = |pixel: u32| (i64::from(pixel) - at) as usize;
            crate::coarse::steps(place(from)..place(to), many, length)
        };
        let layer = Placed {
            scaled: Scaled::new(
                Texels::Premultiplied(pixels.as_chunks().0),
                size.0 as u32,
                steps(bounds.left, bounds.right, at.0, size.0),
                steps(bounds.top, bounds.bottom, at.1, size.1),
            ),
            at: (bounds.left, bounds.top),
        };
        self.lay(&layer, bounds, opacity, mode);
    }

    // draws a layer transformed
    pub(super) fn lay_turned(
        &mut self,
        layer: &TransformedLayer,
        transform: &Matrix,
        bounds: DeviceBounds,
        opacity: f32,
        mode: BlendMode,
    ) {
        let Some(unmapping) = transform.unmapping() else {
            return;
        };
        let turned = Turned {
            layer,
            unmapping,
            corner: self.shift,
            scale: self.scale,
        };
        if let Some(scaled) = turned.along_the_axes(bounds) {
            return self.lay(&scaled, bounds, opacity, mode);
        }
        // one that has a pixel for many of the picture is turned with one for several as well, and
        // made larger then
        let many = turned.pixels_in_one();
        if many == 1 {
            return self.lay(&turned, bounds, opacity, mode);
        }
        // counted from where the layer's corner is shown, which goes along when the page scrolls
        let origin = transform.map_point(layer.origin.0, layer.origin.1);
        let origin = origin.unwrap_or(self.shift);
        let start = |at: f32, shift: f32, first: u32| {
            let corner = ((at - shift) * self.scale).round() as i64;
            let first = i64::from(first) - i64::from(many);
            first - (first - corner).rem_euclid(i64::from(many))
        };
        let left = start(origin.0, self.shift.0, bounds.left);
        let top = start(origin.1, self.shift.1, bounds.top);
        let count = |from: i64, to: u32| ((i64::from(to) - from) as u32).div_ceil(many) + 1;
        let scale = self.scale / many as f32;
        let mut small = Canvas::transparent(
            Rect {
                x: self.shift.0 + left as f32 / self.scale,
                y: self.shift.1 + top as f32 / self.scale,
                width: count(left, bounds.right) as f32 / scale,
                height: count(top, bounds.bottom) as f32 / scale,
            },
            scale,
        );
        let all = DeviceBounds {
            left: 0,
            top: 0,
            right: small.width,
            bottom: small.height,
        };
        let turned = Turned {
            corner: small.shift,
            scale,
            ..turned
        };
        small.lay(&turned, all, 1.0, BlendMode::Normal);
        self.composite(small, bounds, opacity, mode);
    }
}
