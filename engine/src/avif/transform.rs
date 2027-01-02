// the inverse transforms of AV1, which add what a block's coefficients stand for to its
// prediction. several lines are transformed at a time, first the rows and then the columns

use super::coefficients::COLUMN;
use super::lanes::Lanes;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Cosine,
    Sine,
    // the sine transform turned over
    Flipped,
    Identity,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Type {
    pub(super) down: Kind,
    pub(super) across: Kind,
}

pub(super) const PLAIN: Type = Type {
    down: Kind::Cosine,
    across: Kind::Cosine,
};

// a block's coefficients, column after column
pub(super) type Coefficients = [i32; COLUMN * 32];

// what a block goes through: the lines that are transformed, and what its rows come to, as many
// lanes for each as it is wide
pub(super) struct Steps {
    lines: [Line; 64],
    values: [Line; 32 * 64 / LANES],
}

impl Default for Steps {
    fn default() -> Self {
        Self {
            lines: [Line::ZERO; _],
            values: [Line::ZERO; _],
        }
    }
}

// how many rows and columns from the first on can have coefficients, and the sum of their sizes
pub(super) struct Extent {
    pub(super) rows: usize,
    pub(super) columns: usize,
    pub(super) total: u32,
}

// the value one place holds in each of eight lines that are transformed together
type Line = Lanes<i32>;

const LANES: usize = 8;

impl Lanes<i32> {
    pub(super) const ZERO: Self = Self([0; LANES]);

    #[inline(always)]
    fn plus(self, other: Self) -> Self {
        self.with(other, i32::wrapping_add)
    }

    #[inline(always)]
    fn minus(self, other: Self) -> Self {
        self.with(other, i32::wrapping_sub)
    }

    // a product with a number of 12 binary places
    #[inline(always)]
    fn times(self, factor: i32) -> Self {
        self.each(|value| round(value.wrapping_mul(factor), 12))
    }
}

#[inline(always)]
fn round(value: i32, places: u32) -> i32 {
    value.wrapping_add((1 << places) >> 1) >> places
}

const HALF_ROOT: i32 = 2896;

// 4096 times the cosine of so many 128ths of half a turn
const fn cosine(angle: usize) -> i32 {
    const QUARTER: [i32; 65] = [
        4096, 4095, 4091, 4085, 4076, 4065, 4052, 4036, 4017, 3996, 3973, 3948, 3920, 3889, 3857,
        3822, 3784, 3745, 3703, 3659, 3612, 3564, 3513, 3461, 3406, 3349, 3290, 3229, 3166, 3102,
        3035, 2967, 2896, 2824, 2751, 2675, 2598, 2520, 2440, 2359, 2276, 2191, 2106, 2019, 1931,
        1842, 1751, 1660, 1567, 1474, 1380, 1285, 1189, 1092, 995, 897, 799, 700, 601, 501, 401,
        301, 201, 101, 0,
    ];
    match angle % 256 {
        angle @ 0..=64 => QUARTER[angle],
        angle @ 65..=128 => -QUARTER[128 - angle],
        angle @ 129..=192 => -QUARTER[angle - 128],
        angle => QUARTER[256 - angle],
    }
}

const fn sine(angle: usize) -> i32 {
    cosine(angle + 192)
}

// a number below a power of two with its bits in reverse
const fn reversed(power: usize, value: usize) -> usize {
    value.reverse_bits() >> (usize::BITS - power.ilog2())
}

// lines on their way through a transform, kept within a limit where they could pass it
struct Work<'a, const LENGTH: usize, const HELD: bool> {
    lines: &'a mut [Line; LENGTH],
    limit: i32,
}

impl<const LENGTH: usize, const HELD: bool> Work<'_, LENGTH, HELD> {
    #[inline(always)]
    fn transform(&mut self, kind: Kind) {
        match (kind, LENGTH) {
            (Kind::Cosine, _) => self.cosines(),
            (Kind::Sine | Kind::Flipped, 4) => self.sines_4(),
            (Kind::Sine | Kind::Flipped, 8 | 16) => self.sines(),
            _ => self.identity(),
        }
    }

    // turns two values by an angle
    #[inline(always)]
    fn turn(&mut self, a: usize, b: usize, angle: usize) {
        let (x, y) = (self.lines[a], self.lines[b]);
        let (cosine, sine) = (cosine(angle), sine(angle));
        let sum = |x: i32, by: i32, y: i32, with: i32| {
            round(x.wrapping_mul(by).wrapping_add(y.wrapping_mul(with)), 12)
        };
        self.lines[a] = x.with(y, |x, y| sum(x, cosine, y, -sine));
        self.lines[b] = x.with(y, |x, y| sum(x, sine, y, cosine));
    }

    #[inline(always)]
    fn turn_over(&mut self, a: usize, b: usize, angle: usize) {
        if angle == 32 {
            let (x, y) = (self.lines[a], self.lines[b]);
            self.lines[a] = x.plus(y).times(HALF_ROOT);
            self.lines[b] = x.minus(y).times(HALF_ROOT);
        } else {
            self.turn(a, b, angle);
            self.lines.swap(a, b);
        }
    }

    // the sum of two values in place of the first and their difference in place of the second
    #[inline(always)]
    fn cross(&mut self, a: usize, b: usize) {
        let (x, y) = (self.lines[a], self.lines[b]);
        self.lines[a] = self.hold(x.plus(y));
        self.lines[b] = self.hold(x.minus(y));
    }

    #[inline(always)]
    fn cross_by_turns(&mut self, a: usize, b: usize, turn: usize) {
        if turn & 1 == 0 {
            self.cross(a, b);
        } else {
            self.cross(b, a);
        }
    }

    #[inline(always)]
    fn hold(&self, lanes: Line) -> Line {
        if HELD {
            lanes.each(|value| value.clamp(-self.limit, self.limit - 1))
        } else {
            lanes
        }
    }

    // the steps of section 7.13.2.3, for lines in the order of their numbers' bits reversed
    #[inline(always)]
    fn cosines(&mut self) {
        if LENGTH == 64 {
            for i in 0..16 {
                self.turn(32 + i, 63 - i, 63 - 4 * reversed(16, i));
            }
        }
        if LENGTH >= 32 {
            for i in 0..8 {
                self.turn(16 + i, 31 - i, 6 + 8 * reversed(8, 7 - i));
            }
        }
        if LENGTH == 64 {
            for i in 0..16 {
                self.cross_by_turns(32 + 2 * i, 33 + 2 * i, i);
            }
        }
        if LENGTH >= 16 {
            for i in 0..4 {
                self.turn(8 + i, 15 - i, 12 + 16 * reversed(4, 3 - i));
            }
        }
        if LENGTH >= 32 {
            for i in 0..8 {
                self.cross_by_turns(16 + 2 * i, 17 + 2 * i, i);
            }
        }
        if LENGTH == 64 {
            for i in 0..8 {
                let angle = 60 - 16 * reversed(4, i / 2) + 64 * (i % 2);
                self.turn_over(62 - 2 * i + i % 2, 33 + 2 * i - i % 2, angle);
            }
        }
        if LENGTH >= 8 {
            for i in 0..2 {
                self.turn(4 + i, 7 - i, 56 - 32 * i);
            }
        }
        if LENGTH >= 16 {
            for i in 0..4 {
                self.cross_by_turns(8 + 2 * i, 9 + 2 * i, i);
            }
        }
        if LENGTH >= 32 {
            for i in 0..4 {
                let angle = 56 - 32 * (i / 2) + 64 * (i % 2);
                self.turn_over(30 - 2 * i + i % 2, 17 + 2 * i - i % 2, angle);
            }
        }
        if LENGTH == 64 {
            for i in 0..16 {
                let (group, j) = (i / 2, i % 2);
                self.cross_by_turns(32 + 4 * group + j, 35 + 4 * group - j, group);
            }
        }
        self.turn_over(0, 1, 32);
        self.turn(2, 3, 48);
        if LENGTH >= 8 {
            for i in 0..2 {
                self.cross_by_turns(4 + 2 * i, 5 + 2 * i, i);
            }
        }
        if LENGTH >= 16 {
            for i in 0..2 {
                self.turn_over(14 - i, 9 + i, 48 + 64 * i);
            }
        }
        if LENGTH >= 32 {
            for i in 0..8 {
                let (group, j) = (i / 2, i % 2);
                self.cross_by_turns(16 + 4 * group + j, 19 + 4 * group - j, group);
            }
        }
        if LENGTH == 64 {
            for i in 0..8 {
                let (group, j) = (i / 4, i % 4);
                let angle = 56 - 32 * group + 64 * (j / 2);
                self.turn_over(61 - 8 * group - j, 34 + 8 * group + j, angle);
            }
        }
        for i in 0..2 {
            self.cross(i, 3 - i);
        }
        if LENGTH >= 8 {
            self.turn_over(6, 5, 32);
        }
        if LENGTH >= 16 {
            for i in 0..4 {
                let (group, j) = (i / 2, i % 2);
                self.cross_by_turns(8 + 4 * group + j, 11 + 4 * group - j, group);
            }
        }
        if LENGTH >= 32 {
            for i in 0..4 {
                self.turn_over(29 - i, 18 + i, 48 + 64 * (i / 2));
            }
        }
        if LENGTH == 64 {
            for i in 0..16 {
                let (group, j) = (i / 4, i % 4);
                self.cross_by_turns(32 + 8 * group + j, 39 + 8 * group - j, group);
            }
        }
        if LENGTH >= 8 {
            for i in 0..4 {
                self.cross(i, 7 - i);
            }
        }
        if LENGTH >= 16 {
            for i in 0..2 {
                self.turn_over(13 - i, 10 + i, 32);
            }
        }
        if LENGTH >= 32 {
            for i in 0..8 {
                let (group, j) = (i / 4, i % 4);
                self.cross_by_turns(16 + 8 * group + j, 23 + 8 * group - j, group);
            }
        }
        if LENGTH == 64 {
            for i in 0..8 {
                self.turn_over(59 - i, 36 + i, 48 + 64 * (i / 4));
            }
        }
        if LENGTH >= 16 {
            for i in 0..8 {
                self.cross(i, 15 - i);
            }
        }
        if LENGTH >= 32 {
            for i in 0..4 {
                self.turn_over(27 - i, 20 + i, 32);
            }
        }
        if LENGTH == 64 {
            for i in 0..8 {
                self.cross(32 + i, 47 - i);
            }
            for i in 0..8 {
                self.cross(63 - i, 48 + i);
            }
        }
        if LENGTH >= 32 {
            for i in 0..16 {
                self.cross(i, 31 - i);
            }
        }
        if LENGTH == 64 {
            for i in 0..8 {
                self.turn_over(55 - i, 40 + i, 32);
            }
            for i in 0..32 {
                self.cross(i, 63 - i);
            }
        }
    }

    // section 7.13.2.6
    #[inline(always)]
    fn sines_4(&mut self) {
        const ONE: i32 = 1321;
        const TWO: i32 = 2482;
        const THREE: i32 = 3344;
        const FOUR: i32 = 3803;
        let [a, b, c, d] = [self.lines[0], self.lines[1], self.lines[2], self.lines[3]];
        for lane in 0..LANES {
            let (a, b, c, d) = (a.0[lane], b.0[lane], c.0[lane], d.0[lane]);
            let times = i32::wrapping_mul;
            let first = (times(ONE, a).wrapping_add(times(FOUR, c))).wrapping_add(times(TWO, d));
            let second = (times(TWO, a).wrapping_sub(times(ONE, c))).wrapping_sub(times(FOUR, d));
            let shared = times(THREE, b);
            let third = times(THREE, a.wrapping_sub(c).wrapping_add(d));
            let fourth = first.wrapping_add(second).wrapping_sub(shared);
            self.lines[0].0[lane] = round(first.wrapping_add(shared), 12);
            self.lines[1].0[lane] = round(second.wrapping_add(shared), 12);
            self.lines[2].0[lane] = round(third, 12);
            self.lines[3].0[lane] = round(fourth, 12);
        }
    }

    // sections 7.13.2.7 and 7.13.2.8, for lines that come as `sine_input` has them
    #[inline(always)]
    fn sines(&mut self) {
        if LENGTH == 8 {
            for i in 0..4 {
                self.turn_over(2 * i, 2 * i + 1, 60 - 16 * i);
            }
        } else {
            for i in 0..8 {
                self.turn_over(2 * i, 2 * i + 1, 62 - 8 * i);
            }
            for i in 0..8 {
                self.cross(i, 8 + i);
            }
            for i in 0..2 {
                self.turn_over(8 + 2 * i, 9 + 2 * i, 56 - 32 * i);
                self.turn_over(13 + 2 * i, 12 + 2 * i, 8 + 32 * i);
            }
        }
        for first in (0..LENGTH).step_by(8) {
            for i in 0..4 {
                self.cross(first + i, first + 4 + i);
            }
            self.turn_over(first + 4, first + 5, 48);
            self.turn_over(first + 7, first + 6, 16);
        }
        for first in (0..LENGTH).step_by(4) {
            for i in 0..2 {
                self.cross(first + i, first + 2 + i);
            }
            self.turn_over(first + 2, first + 3, 32);
        }
        let lines = *self.lines;
        for (i, line) in self.lines.iter_mut().enumerate() {
            // the number's bits in reverse, each of them turned by the one above it
            *line = lines[reversed(LENGTH, i ^ (i >> 1))];
            if i & 1 == 1 {
                *line = line.each(i32::wrapping_neg);
            }
        }
    }

    #[inline(always)]
    fn identity(&mut self) {
        for line in &mut *self.lines {
            *line = match LENGTH {
                // by the root of 2 and by twice that, whole parts apart as the product is large
                4 => line.plus(line.times(5793 - 4096)),
                8 => line.each(|value| value << 1),
                16 => line.each(|value| value << 1).plus(line.times(11586 - 8192)),
                _ => line.each(|value| value << 2),
            };
        }
    }
}

#[inline(always)]
fn transform<const LENGTH: usize>(kind: Kind, limit: Option<i32>, lines: &mut [Line]) {
    let Some(lines) = lines.first_chunk_mut::<LENGTH>() else {
        return;
    };
    let before = *lines;
    let order = |lines: &mut [Line; LENGTH], from: fn(usize) -> usize| {
        for (i, line) in lines.iter_mut().enumerate() {
            *line = before[from(i)];
        }
    };
    let sine = LENGTH <= 16 && matches!(kind, Kind::Sine | Kind::Flipped);
    if kind == Kind::Cosine {
        order(lines, |i| reversed(LENGTH, i));
    } else if sine && LENGTH > 4 {
        order(lines, |i| if i & 1 == 1 { i - 1 } else { LENGTH - 1 - i });
    }
    match limit {
        None => Work::<LENGTH, false> { lines, limit: 0 }.transform(kind),
        Some(limit) => Work::<LENGTH, true> { lines, limit }.transform(kind),
    }
}

wide! {
    // transforms lines of 4 and up to 64 values, which are kept within a limit if there is one
    fn run(kind: Kind, limit: Option<i32>, lines: &mut [Line]) {
        match lines.len() {
            4 => transform::<4>(kind, limit, lines),
            8 => transform::<8>(kind, limit, lines),
            16 => transform::<16>(kind, limit, lines),
            32 => transform::<32>(kind, limit, lines),
            _ => transform::<64>(kind, limit, lines),
        }
    }
}

// how far the values of a row are brought down after its transform, by the base 2 logarithms of
// the block's width and height in 4s
const ROW_SHIFT: [[u32; 5]; 5] = [
    [0, 0, 1, 0, 0],
    [0, 1, 1, 2, 0],
    [1, 1, 2, 1, 2],
    [0, 2, 1, 2, 1],
    [0, 0, 2, 1, 2],
];

// what adds a residual to the samples of a block, and where these are
pub(super) struct Target<'a> {
    pub(super) depth: u32,
    pub(super) samples: &'a mut [u16],
    pub(super) stride: usize,
}

wide! {
    // adds a block's residual to its samples, whose sides are given as base 2 logarithms in 4s,
    // and leaves no coefficients
    pub(super) fn add(
        coefficients: &mut Coefficients,
        steps: &mut Steps,
        extent: &Extent,
        size: (usize, usize),
        kinds: Type,
        target: Target,
    ) {
        // the same each time, but faster for the usual sizes as the compiler knows them
        match size {
            (0, 0) => add_block(coefficients, steps, extent, (4, 4), kinds, target),
            (0, 1) => add_block(coefficients, steps, extent, (4, 8), kinds, target),
            (1, 0) => add_block(coefficients, steps, extent, (8, 4), kinds, target),
            (1, 1) => add_block(coefficients, steps, extent, (8, 8), kinds, target),
            (1, 2) => add_block(coefficients, steps, extent, (8, 16), kinds, target),
            (2, 1) => add_block(coefficients, steps, extent, (16, 8), kinds, target),
            (2, 2) => add_block(coefficients, steps, extent, (16, 16), kinds, target),
            (wide, high) => {
                add_block(coefficients, steps, extent, (4 << wide, 4 << high), kinds, target);
            }
        }
    }
}

#[inline(always)]
fn add_block(
    coefficients: &mut Coefficients,
    Steps { lines, values }: &mut Steps,
    extent: &Extent,
    (width, height): (usize, usize),
    kinds: Type,
    target: Target,
) {
    let Target {
        depth,
        samples,
        stride,
    } = target;
    // no value inside a transform is larger than all of its inputs together, and a row's are at
    // most doubled before the columns
    let held = extent.total >= 16_000;
    let limit = held.then_some(1 << (depth + 7));
    let column_limit = 1 << (depth + 5).max(15);
    let shift = ROW_SHIFT[width.ilog2() as usize - 2][height.ilog2() as usize - 2];
    let uneven = width == 2 * height || height == 2 * width;
    let groups = width.div_ceil(LANES);
    let rows = samples.chunks_mut(stride).take(height);
    if (extent.rows, extent.columns) == (1, 1) && kinds == PLAIN && !held {
        // all samples change by the same
        let mut value = Lanes([std::mem::take(&mut coefficients[0]); LANES]);
        if uneven {
            value = value.times(HALF_ROOT);
        }
        let value = value
            .times(HALF_ROOT)
            .each(|value| round(value, shift))
            .times(HALF_ROOT);
        for row in rows {
            if width < LANES {
                add_line::<4>(row, &value, depth);
            } else {
                for part in row[..width].as_chunks_mut::<LANES>().0 {
                    add_line::<LANES>(part, &value, depth);
                }
            }
        }
        return;
    }
    for first in 0..extent.rows.div_ceil(LANES) {
        let lines = &mut lines[..width];
        let (used, rest) = lines.split_at_mut(extent.columns);
        for (line, column) in used
            .iter_mut()
            .zip(coefficients.as_chunks_mut::<COLUMN>().0)
        {
            line.0 = std::mem::take(&mut column.as_chunks_mut().0[first]);
            if uneven {
                *line = line.times(HALF_ROOT);
            }
        }
        rest.fill(Line::ZERO);
        run(kinds.across, limit, lines);
        if kinds.across == Kind::Flipped {
            lines.reverse();
        }
        for group in 0..groups {
            let mut part = [Line::ZERO; LANES];
            for (to, line) in part.iter_mut().zip(&lines[group * LANES..]) {
                *to = line.each(|value| {
                    let value = round(value, shift);
                    if held {
                        value.clamp(-column_limit, column_limit - 1)
                    } else {
                        value
                    }
                });
            }
            for (row, lanes) in Lanes::turned(part).into_iter().enumerate() {
                values[(first * LANES + row) * groups + group] = lanes;
            }
        }
    }
    let limit = held.then_some(column_limit);
    let filled = extent.rows.next_multiple_of(LANES).min(height);
    for group in 0..groups {
        let lines = &mut lines[..height];
        let (used, rest) = lines.split_at_mut(filled);
        for (line, row) in used.iter_mut().zip(values.chunks_exact(groups)) {
            *line = row[group];
        }
        rest.fill(Line::ZERO);
        run(kinds.down, limit, lines);
        if kinds.down == Kind::Flipped {
            lines.reverse();
        }
        for (row, line) in samples.chunks_mut(stride).zip(lines) {
            if width < LANES {
                add_line::<4>(row, line, depth);
            } else {
                add_line::<LANES>(&mut row[group * LANES..], line, depth);
            }
        }
    }
}

#[inline(always)]
fn add_line<const WIDTH: usize>(samples: &mut [u16], line: &Line, depth: u32) {
    for (sample, value) in samples[..WIDTH].iter_mut().zip(line.0) {
        let value = i32::from(*sample) + round(value, 4);
        *sample = value.clamp(0, (1 << depth) - 1) as u16;
    }
}

// the residual of a block of 4 by 4 coded without loss
pub(super) fn add_lossless(
    coefficients: &mut Coefficients,
    Target {
        depth,
        samples,
        stride,
    }: Target,
) {
    let line = |values: [i32; 4], shift: u32| {
        let [a, c, d, b] = values.map(|value| value >> shift);
        let a = a + c;
        let d = d - b;
        let e = (a - d) >> 1;
        let b = e - b;
        let c = e - c;
        [a - b, b, c, d + c]
    };
    let rows: [[i32; 4]; 4] = std::array::from_fn(|row| {
        let inputs =
            std::array::from_fn(|column| std::mem::take(&mut coefficients[column * COLUMN + row]));
        line(inputs, 2)
    });
    let most = (1 << depth) - 1;
    for column in 0..4 {
        let values = line(std::array::from_fn(|row| rows[row][column]), 0);
        for (row, value) in values.into_iter().enumerate() {
            let sample = &mut samples[row * stride + column];
            *sample = (i32::from(*sample) + value).clamp(0, most) as u16;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // what is left out where few coefficients or only small ones are there has to change nothing
    #[test]
    fn short_cuts_come_to_what_all_of_a_transform_does() {
        let mut state = 0x2545_f491_u32;
        let mut random = |below: usize| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as usize % below
        };
        let sizes = (0..5).flat_map(|wide| (0..5).map(move |high| (wide, high)));
        let sizes = sizes.filter(|&(wide, high): &(usize, usize)| wide.abs_diff(high) < 3);
        let mut steps = Steps::default();
        for (round, (wide, high)) in
            (0..12).flat_map(|round| sizes.clone().map(move |size| (round, size)))
        {
            let (width, height) = (4 << wide, 4 << high);
            let kind = |random: &mut dyn FnMut(usize) -> usize, length: usize| match random(4) {
                1 if length <= 16 => Kind::Sine,
                2 if length <= 16 => Kind::Flipped,
                3 if length <= 32 => Kind::Identity,
                _ => Kind::Cosine,
            };
            let kinds = match round % 3 {
                0 => PLAIN,
                _ => Type {
                    down: kind(&mut random, height),
                    across: kind(&mut random, width),
                },
            };
            let (columns, rows) = (width.min(32), height.min(32));
            let count = [1, 3, columns * rows][round % 3];
            let mut coefficients = [0; COLUMN * 32];
            let (mut reached, mut total) = ((0, 0), 0);
            for number in 0..count {
                let (column, row) = if number == 0 {
                    (0, 0)
                } else {
                    (random(columns), random(rows))
                };
                let most = 15_000 / count;
                let value = random(2 * most + 1) as i32 - most as i32;
                coefficients[column * COLUMN + row] = value;
                total += value.unsigned_abs();
                reached = (reached.0.max(row), reached.1.max(column));
            }
            let used = Extent {
                rows: reached.0 + 1,
                columns: reached.1 + 1,
                total,
            };
            let all = Extent {
                rows,
                columns,
                total: u32::MAX,
            };
            let before: Vec<u16> = (0..height * 80).map(|_| random(256) as u16).collect();
            let [short, whole] = [used, all].map(|extent| {
                let (mut samples, mut coefficients) = (before.clone(), coefficients);
                let target = Target {
                    depth: 8,
                    samples: &mut samples,
                    stride: 80,
                };
                add(
                    &mut coefficients,
                    &mut steps,
                    &extent,
                    (wide, high),
                    kinds,
                    target,
                );
                assert!(coefficients.iter().all(|&value| value == 0));
                samples
            });
            assert!(short == whole, "{width} by {height}, round {round}");
        }
    }
}
