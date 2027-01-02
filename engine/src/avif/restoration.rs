// the last filters of a picture: the widening of one coded less wide than it is shown, and the
// restoration of its units by weights or by how even the samples around each are

use super::blocks::Restoration;
use super::filters::{EARLY, Finish, STRIPE, Window};
use super::tables::{SELF_GUIDED, UPSCALE_FILTER};

// a row of the shown width out of one of the coded width, of which so many samples are decoded
pub(super) fn widen(row: &mut [u16], (from, decoded): (usize, usize), to: usize, depth: u32) {
    let step = ((from << 14) + to / 2) / to;
    let missed = (to * step) as i32 - (from << 14) as i32;
    let first = (to as i32 / 2 - (((to - from) << 13) as i32)) / to as i32 + 128 - missed / 2;
    let first = first & 0x3fff;
    let most = (1 << depth) - 1;
    let before = row[..decoded].to_vec();
    for (x, sample) in row[..to].iter_mut().enumerate() {
        let place = first + (x * step) as i32 - (1 << 14);
        let filter = &UPSCALE_FILTER[(place & 0x3fff) as usize >> 8];
        let sum: i32 = (filter.iter().enumerate())
            .map(|(tap, weight)| {
                let from = ((place >> 14) + tap as i32 - 3).clamp(0, decoded as i32 - 1);
                weight * i32::from(before[from as usize])
            })
            .sum();
        *sample = ((sum + 64) >> 7).clamp(0, most) as u16;
    }
}

// restores the rows of a stripe. those around it are taken as they were before the filter
// against ringing, and only two of them
#[inline(always)]
pub(super) fn restore(
    finish: &Finish,
    window: &mut Window,
    rows: &mut [u16],
    stride: usize,
    above: Option<&[u16]>,
    below: Option<&[u16]>,
    (plane, stripe): (usize, usize),
) {
    let Finish {
        sequence,
        frame,
        cells,
        units,
        ..
    } = *finish;
    let (across, down) = sequence.shifts(plane);
    let (wide, whole) = (
        frame.shown_width.div_ceil(1 << across),
        frame.height.div_ceil(1 << down),
    );
    let unit = frame.restoration_units[plane];
    let (columns, unit_rows) = frame.units(plane, (across, down));
    let row = (((stripe * STRIPE) >> down) / unit).min(unit_rows - 1);
    let units = &units[plane][row * columns..][..columns];
    if units
        .iter()
        .all(|unit| matches!(unit, Restoration::Nothing))
    {
        return;
    }
    let top = (stripe * STRIPE).saturating_sub(EARLY) >> down;
    let high = (rows.len() / stride).min(whole - top);
    window.stride = wide + 2 * Window::SIDE;
    window.samples.clear();
    window
        .samples
        .resize((high + 2 * Window::ENDS) * window.stride, 0);
    let coded = (
        frame.width.div_ceil(1 << across),
        (cells.columns * 4) >> across,
    );
    for (place, line) in window.samples.chunks_exact_mut(window.stride).enumerate() {
        let row = place as isize - Window::ENDS as isize;
        let (source, row) = match (above, below) {
            (Some(above), _) if row < 0 => (above, (row + 2).max(0) as usize),
            (_, Some(below)) if row >= high as isize => (
                below,
                (row as usize - high).min(whole - top - high - 1).min(1),
            ),
            _ => (&*rows, row.clamp(0, high as isize - 1) as usize),
        };
        let kept = !std::ptr::eq(source, &*rows);
        let (before, line) = line.split_at_mut(Window::SIDE);
        if kept && coded.0 != wide {
            line[..coded.1].copy_from_slice(&source[row * stride..][..coded.1]);
            widen(line, coded, wide, sequence.depth);
        } else {
            line[..wide].copy_from_slice(&source[row * stride..][..wide]);
        }
        before.fill(line[0]);
        let last = line[wide - 1];
        line[wide..].fill(last);
    }
    let mut scratch = Scratch::default();
    for (column, restoration) in units.iter().enumerate() {
        let left = column * unit;
        let wide = if column + 1 == columns {
            wide - left
        } else {
            unit
        };
        let out = &mut rows[left..];
        let size = (wide, high);
        match *restoration {
            Restoration::Nothing => {}
            Restoration::Wiener(weights) => {
                weigh(
                    window,
                    left,
                    size,
                    weights,
                    sequence.depth,
                    &mut scratch.weighed,
                    out,
                    stride,
                );
            }
            Restoration::Guided { set, shares } => {
                guide(
                    window,
                    left,
                    size,
                    set,
                    shares,
                    sequence.depth,
                    &mut scratch,
                    out,
                    stride,
                );
            }
        }
    }
}

// what the filters note down between their steps
#[derive(Default)]
struct Scratch {
    weighed: Vec<i16>,
    // the sums of squares and of samples in each column, and what follows from those of a square
    columns: [Vec<u32>; 2],
    sides: [Vec<u32>; 2],
    passes: [Vec<i32>; 2],
}

// the filter with weights of its own, across and then down
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn weigh(
    window: &Window,
    left: usize,
    (wide, high): (usize, usize),
    weights: [[i32; 3]; 2],
    depth: u32,
    weighed: &mut Vec<i16>,
    out: &mut [u16],
    stride: usize,
) {
    let [vertical, horizontal] = weights.map(|[a, b, c]| [a, b, c, 128 - 2 * (a + b + c)]);
    let (first, second) = if depth == 12 { (5, 9) } else { (3, 11) };
    let least = -(1 << (depth + 6 - first));
    let most = least + (1 << (depth + 8 - first)) - 1;
    weighed.clear();
    weighed.resize((high + 6) * wide, 0);
    let start = window.at(0, left) - 3 * window.stride - 3;
    for (row, to) in weighed.chunks_exact_mut(wide).enumerate() {
        let from = &window.samples[start + row * window.stride..][..wide + 6];
        let [a, b, c, middle] = horizontal;
        for (x, to) in to.iter_mut().enumerate() {
            let at = |place: usize| i32::from(from[x + place]);
            let sum =
                a * (at(0) + at(6)) + b * (at(1) + at(5)) + c * (at(2) + at(4)) + middle * at(3);
            *to = ((sum + (1 << (first - 1))) >> first).clamp(least, most) as i16;
        }
    }
    let largest = (1 << depth) - 1;
    for (row, out) in out.chunks_mut(stride).take(high).enumerate() {
        let lines: [&[i16]; 7] =
            std::array::from_fn(|line| &weighed[(row + line) * wide..][..wide]);
        let [a, b, c, middle] = vertical;
        for (x, out) in out[..wide].iter_mut().enumerate() {
            let at = |line: usize| i32::from(lines[line][x]);
            let sum =
                a * (at(0) + at(6)) + b * (at(1) + at(5)) + c * (at(2) + at(4)) + middle * at(3);
            *out = ((sum + (1 << (second - 1))) >> second).clamp(0, largest) as u16;
        }
    }
}

// the self guided filter: two passes that keep a sample the more the less even those around it
// are, in squares of 5 and of 3, and a mix of them and of the sample
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn guide(
    window: &Window,
    left: usize,
    (wide, high): (usize, usize),
    set: usize,
    shares: [i32; 2],
    depth: u32,
    scratch: &mut Scratch,
    out: &mut [u16],
    stride: usize,
) {
    let [far, far_strength, near, near_strength] = SELF_GUIDED[set];
    for (pass, radius) in [far, near].into_iter().enumerate() {
        scratch.passes[pass].clear();
        scratch.passes[pass].resize(wide * high, 0);
        if radius == 0 {
            for (row, pass) in scratch.passes[pass].chunks_exact_mut(wide).enumerate() {
                let own = &window.samples[window.at(row, left)..][..wide];
                for (value, &own) in pass.iter_mut().zip(own) {
                    *value = i32::from(own) << 4;
                }
            }
        }
    }
    if far > 0 {
        even::<2>(window, left, (wide, high), far_strength, depth, scratch);
    }
    if near > 0 {
        even::<1>(window, left, (wide, high), near_strength, depth, scratch);
    }
    let [far_share, own_share] = shares;
    let near_share = 128 - far_share - own_share;
    let most = (1 << depth) - 1;
    for (row, out) in out.chunks_mut(stride).take(high).enumerate() {
        let own = &window.samples[window.at(row, left)..][..wide];
        let [far, near] = [0, 1].map(|pass| &scratch.passes[pass][row * wide..][..wide]);
        for (x, out) in out[..wide].iter_mut().enumerate() {
            let sum =
                own_share * (i32::from(own[x]) << 4) + far_share * far[x] + near_share * near[x];
            *out = ((sum + (1 << 10)) >> 11).clamp(0, most) as u16;
        }
    }
}

#[inline(always)]
fn even<const RADIUS: usize>(
    window: &Window,
    left: usize,
    (wide, high): (usize, usize),
    strength: u32,
    depth: u32,
    scratch: &mut Scratch,
) {
    let scale = depth - 8;
    let side = 2 * RADIUS + 1;
    let count = (side * side) as u32;
    let divisor = count * count * strength;
    let factor = ((1 << 20) + divisor / 2) / divisor;
    let share = ((1 << 12) + count / 2) / count;
    // the wider pass takes every second row of squares
    let step = RADIUS;
    let around = wide + 2;
    let Scratch {
        columns: [squares, values],
        sides: [weights, bases],
        passes,
        ..
    } = scratch;
    for sums in [&mut *squares, &mut *values] {
        sums.clear();
        sums.resize(around + 2 * RADIUS, 0);
    }
    for sides in [&mut *weights, &mut *bases] {
        sides.clear();
        sides.resize(around * (high + 2), 0);
    }
    // rows are counted from the one before the first
    let first = window.at(0, left) - (1 + RADIUS) * window.stride - (1 + RADIUS);
    let row = |row: usize| &window.samples[first + row * window.stride..][..around + 2 * RADIUS];
    let add = |squares: &mut [u32], values: &mut [u32], row: &[u16]| {
        for ((square, value), &sample) in squares.iter_mut().zip(values).zip(row) {
            *square += u32::from(sample) * u32::from(sample);
            *value += u32::from(sample);
        }
    };
    for line in 0..side - step {
        add(squares, values, row(line));
    }
    for line in (0..high + 2).step_by(step) {
        for next in 0..step {
            add(squares, values, row(line + side - step + next));
        }
        let weights = &mut weights[line * around..][..around];
        let bases = &mut bases[line * around..][..around];
        for (x, (weight, base)) in weights.iter_mut().zip(bases).enumerate() {
            let sum = |sums: &[u32]| (0..side).map(|place| sums[x + place]).sum::<u32>();
            let (square, value) = (sum(squares), sum(values));
            let rounded = |value: u32, places: u32| (value + (1 << places >> 1)) >> places;
            let (square, mean) = (rounded(square, 2 * scale), rounded(value, scale));
            let uneven = (square * count).saturating_sub(mean * mean);
            // all from 255 on is the same, and the product would not fit
            let uneven = (uneven.min((256 << 20) / factor) * factor + (1 << 19)) >> 20;
            // both are small enough for the quotient to be exact
            let quotient = ((uneven << 8) + uneven / 2) as i32 as f32 / (uneven + 1) as i32 as f32;
            *weight = match uneven {
                255.. => 256,
                0 => 1,
                _ => quotient as i32 as u32,
            };
            *base = ((256 - *weight) * value * share + (1 << 11)) >> 12;
        }
        for last in 0..step {
            for ((square, value), &sample) in
                squares.iter_mut().zip(&mut *values).zip(row(line + last))
            {
                *square -= u32::from(sample) * u32::from(sample);
                *value -= u32::from(sample);
            }
        }
    }
    let pass = &mut passes[2 - RADIUS];
    for (line, pass) in pass.chunks_exact_mut(wide).enumerate() {
        let own = &window.samples[window.at(line, left)..][..wide];
        let near = |sides: &[u32], x: usize, row: usize, middle: u32, beside: u32| {
            let sides = &sides[row * around..][..around];
            sides[x + 1] * middle + (sides[x] + sides[x + 2]) * beside
        };
        for (x, (value, &own)) in pass.iter_mut().zip(own).enumerate() {
            let sum = |sides: &[u32]| match (RADIUS, line % 2) {
                (1, _) => {
                    near(sides, x, line, 4, 3)
                        + near(sides, x, line + 1, 4, 4)
                        + near(sides, x, line + 2, 4, 3)
                }
                (_, 0) => near(sides, x, line, 6, 5) + near(sides, x, line + 2, 6, 5),
                _ => near(sides, x, line + 1, 6, 5),
            };
            let places = if RADIUS == 2 && line % 2 == 1 { 8 } else { 9 };
            let sum = sum(weights) * u32::from(own) + sum(bases);
            *value = ((sum + (1 << (places - 1))) >> places) as i32;
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn quotients_of_small_numbers_are_exact() {
        for uneven in 1..255 {
            let (above, below) = ((uneven << 8) + uneven / 2, uneven + 1);
            assert_eq!((above as f32 / below as f32) as i32, above / below);
        }
    }
}
