// what runs over a picture once its blocks are decoded: first the filter across the edges of
// transforms, and then for one stripe after the other the one against ringing, the widening of a
// picture coded less wide than it is shown and the restoration

use super::blocks::{Cell, Restoration};
use super::frame::Plane;
use super::headers::{Cdef, Frame, Restoring, Sequence};
use super::lanes::Lanes;
use super::restoration::{restore, widen};
use super::tables::{CDEF_DIRECTIONS, CDEF_UV_DIRECTION};
use crate::threads::{share_out, sharers};

// the cells of a frame, row after row
pub(super) struct Cells {
    pub(super) cells: Vec<Cell>,
    pub(super) columns: usize,
    pub(super) rows: usize,
}

// how much samples may differ for an edge to be filtered, by how strongly it is
struct Strength {
    limit: u16,
    edge: u16,
    variance: u16,
    flat: u16,
}

impl Strength {
    fn new(level: u16, sharpness: u16, depth: u32) -> Self {
        let shift = u16::from(sharpness > 0) + u16::from(sharpness > 4);
        let most = if sharpness > 0 { 9 - sharpness } else { 63 };
        let limit = (level >> shift).clamp(1, most);
        let scale = depth - 8;
        Self {
            limit: limit << scale,
            edge: (2 * (level + 2) + limit) << scale,
            variance: (level >> 4) << scale,
            flat: 1 << scale,
        }
    }
}

// an edge between two cells: whether its filter is the one for the smallest transforms, for
// chroma or for larger ones, and its level, which is 0 where there is none
type Edge = (u8, u8);

const NONE: Edge = (0, 0);

wide! {
    pub(super) fn deblock(planes: &mut [Plane], cells: &Cells, sequence: &Sequence, frame: &Frame) {
        if frame.filter_levels[..2] == [0; 2] {
            return;
        }
        let depth = sequence.depth;
        let strengths: [Strength; 64] = std::array::from_fn(|level| {
            Strength::new(level as u16, frame.sharpness as u16, depth)
        });
        let mut edges: [Vec<Edge>; 2] = Default::default();
        for (number, plane) in planes.iter_mut().enumerate() {
            if number > 0 && frame.filter_levels[number + 1] == 0 {
                continue;
            }
            let shifts = sequence.shifts(number);
            let columns = frame.width.div_ceil(4 << shifts.0);
            let rows = frame.height.div_ceil(4 << shifts.1);
            for first in (0..rows).step_by(2) {
                for (row, edges) in edges.iter_mut().enumerate() {
                    edges.clear();
                    edges.resize(columns, NONE);
                    if first + row < rows {
                        find_edges::<false>(edges, cells, number, shifts, first + row);
                    }
                }
                for column in 0..columns {
                    let [upper, lower] = [&edges[0], &edges[1]].map(|edges| edges[column]);
                    // the same edge in both rows is filtered at once
                    let parts = if upper == lower {
                        [(upper, LINES), (NONE, 0)]
                    } else {
                        [(upper, LINES / 2), (lower, LINES / 2)]
                    };
                    for (row, ((size, level), count)) in parts.into_iter().enumerate() {
                        if level > 0 {
                            let strength = &strengths[usize::from(level)];
                            let place = (first + row, column);
                            smooth_edge::<false>(plane, place, size, strength, depth, count);
                        }
                    }
                }
            }
            for row in 1..rows {
                let edges = &mut edges[0];
                edges.clear();
                edges.resize(columns, NONE);
                find_edges::<true>(edges, cells, number, shifts, row);
                let mut column = 0;
                while let Some(&(size, level)) = edges.get(column) {
                    let same = edges.get(column + 1) == Some(&(size, level));
                    let count = if same { LINES } else { LINES / 2 };
                    if level > 0 {
                        let strength = &strengths[usize::from(level)];
                        smooth_edge::<true>(plane, (row, column), size, strength, depth, count);
                    }
                    column += count / 4;
                }
            }
        }
    }
}

// the edges before the cells of a row, or above them
#[inline(always)]
fn find_edges<const ABOVE: bool>(
    edges: &mut [Edge],
    cells: &Cells,
    plane: usize,
    (across, down): (usize, usize),
    row: usize,
) {
    let line = |row: usize| &cells.cells[(row << down | down) * cells.columns..][..cells.columns];
    let own = line(row);
    let before = if ABOVE { line(row - 1) } else { own };
    let kind = if plane == 0 {
        usize::from(ABOVE)
    } else {
        plane + 1
    };
    let size = |cell: &Cell| {
        let size = if plane == 0 { cell.luma } else { cell.chroma };
        if ABOVE { size.1 } else { size.0 }
    };
    for (column, edge) in edges.iter_mut().enumerate() {
        let place = if ABOVE { row } else { column };
        let cell = &own[column << across | across];
        let longest = size(cell);
        if place & ((1 << longest) - 1) != 0 || place == 0 {
            continue;
        }
        let other = if ABOVE { column } else { column - 1 };
        let other = &before[other << across | across];
        let level = match cell.levels[kind] {
            0 => other.levels[kind],
            level => level,
        };
        let shortest = longest.min(size(other));
        *edge = (
            if plane > 0 {
                shortest.min(1) * 3
            } else {
                shortest.min(2)
            },
            level,
        );
    }
}

// how many lines across an edge are filtered together
const LINES: usize = 8;

type Lines = Lanes<u16>;

#[inline(always)]
fn smooth_edge<const LEVEL: bool>(
    plane: &mut Plane,
    (row, column): (usize, usize),
    size: u8,
    strength: &Strength,
    depth: u32,
    count: usize,
) {
    let at = row * 4 * plane.stride + column * 4;
    match size {
        0 => smooth::<2, LEVEL>(plane, at, strength, depth, count),
        1 => smooth::<4, LEVEL>(plane, at, strength, depth, count),
        2 => smooth::<8, LEVEL>(plane, at, strength, depth, count),
        _ => smooth::<3, LEVEL>(plane, at, strength, depth, count),
    }
}

// filters so many lines across an edge, which starts at a sample. those of an upright edge are
// turned to lie like those of a level one
#[inline(always)]
fn smooth<const REACH: usize, const LEVEL: bool>(
    plane: &mut Plane,
    at: usize,
    strength: &Strength,
    depth: u32,
    count: usize,
) {
    // the samples before the edge by how far from it they are, and those after it
    let (mut before, mut after) = ([Lines::ZERO; 8], [Lines::ZERO; 8]);
    let stride = plane.stride;
    let samples = &mut plane.samples;
    if LEVEL {
        for place in 0..REACH {
            before[place]
                .0
                .copy_from_slice(&samples[at - (place + 1) * stride..][..LINES]);
            after[place]
                .0
                .copy_from_slice(&samples[at + place * stride..][..LINES]);
        }
    } else if REACH == 8 {
        for line in 0..count {
            let samples = &samples[at + line * stride - 8..][..16];
            before[line].0.copy_from_slice(&samples[..8]);
            after[line].0.copy_from_slice(&samples[8..]);
        }
        before = Lanes::turned(before);
        before.reverse();
        after = Lanes::turned(after);
    } else {
        let mut lines = before;
        for (line, samples) in lines[..count]
            .iter_mut()
            .zip(samples[at - 4..].chunks(stride))
        {
            line.0.copy_from_slice(&samples[..8]);
        }
        let lines = Lanes::turned(lines);
        for place in 0..4 {
            (before[place], after[place]) = (lines[3 - place], lines[4 + place]);
        }
    }
    if !smooth_lines::<REACH>(&mut before, &mut after, strength, depth, count) {
        return;
    }
    if LEVEL {
        for place in 0..REACH {
            samples[at - (place + 1) * stride..][..LINES].copy_from_slice(&before[place].0);
            samples[at + place * stride..][..LINES].copy_from_slice(&after[place].0);
        }
    } else if REACH == 8 {
        before.reverse();
        let (before, after) = (Lanes::turned(before), Lanes::turned(after));
        for line in 0..count {
            let samples = &mut samples[at + line * stride - 8..][..16];
            samples[..8].copy_from_slice(&before[line].0);
            samples[8..].copy_from_slice(&after[line].0);
        }
    } else {
        let mut lines = before;
        for place in 0..4 {
            (lines[3 - place], lines[4 + place]) = (before[place], after[place]);
        }
        let lines = Lanes::turned(lines);
        for (line, samples) in lines[..count]
            .iter()
            .zip(samples[at - 4..].chunks_mut(stride))
        {
            samples[..8].copy_from_slice(&line.0);
        }
    }
}

// whether any line is filtered
#[inline(always)]
fn smooth_lines<const REACH: usize>(
    before: &mut [Lines; 8],
    after: &mut [Lines; 8],
    strength: &Strength,
    depth: u32,
    count: usize,
) -> bool {
    let all = |value: u16| Lanes([value; LINES]);
    let (p, q) = (*before, *after);
    // where samples before or after the edge are further apart there than they may be
    let far = |from: usize, to: usize, most: u16| {
        let most = all(most);
        p[from]
            .apart(p[to])
            .over(most)
            .or(q[from].apart(q[to]).over(most))
    };
    let (gap, next) = (p[0].apart(q[0]), p[1].apart(q[1]));
    let gap = gap.plus(gap).plus(next.each(|next| next >> 1));
    let tested = REACH.min(4);
    // whether each line is filtered
    let mut off = gap.over(all(strength.edge));
    for place in 1..tested {
        off = off.or(far(place, place - 1, strength.limit));
    }
    off.0[count..].fill(1);
    let on = off.same(Lines::ZERO);
    if on == Lines::ZERO {
        return false;
    }
    // whether it is flat next to the edge
    let mut flat = Lines::ZERO;
    if REACH > 2 {
        for place in 1..tested {
            flat = flat.or(far(place, 0, strength.flat));
        }
        flat = flat.same(Lines::ZERO).and(on);
    }
    let choose =
        |to: &mut Lines, mask: Lines, others: Lines| *to = mask.lacks(*to).or(mask.and(others));
    if flat != on {
        let half = 128 << (depth - 8);
        let held = |value: Lines| value.lower(all(half - 1)).higher(all(half.wrapping_neg()));
        let even = far(1, 0, strength.variance).same(Lines::ZERO);
        let step = q[0].minus(p[0]);
        let step = step.plus(step).plus(step);
        let base = held(even.lacks(held(p[1].minus(q[1]))).plus(step));
        let part = |more: u16| held(base.plus(all(more))).each(|value| (value as i16 >> 3) as u16);
        let (back, ahead) = (part(4), part(3));
        let outer = even.and(back.plus(all(1)).each(|value| (value as i16 >> 1) as u16));
        let whole = |value: Lines| value.lower(all(2 * half - 1)).higher(Lines::ZERO);
        let narrow = flat.lacks(on);
        choose(&mut before[0], narrow, whole(p[0].plus(ahead)));
        choose(&mut after[0], narrow, whole(q[0].minus(back)));
        choose(&mut before[1], narrow, whole(p[1].plus(outer)));
        choose(&mut after[1], narrow, whole(q[1].minus(outer)));
    }
    if flat == Lines::ZERO {
        return true;
    }
    // and whether it is further away
    let mut wide = Lines::ZERO;
    if REACH == 8 {
        for place in 4..7 {
            wide = wide.or(far(place, 0, strength.flat));
        }
        wide = wide.same(Lines::ZERO).and(flat);
    }
    let mut level = |mask: Lines, count: usize, shift: u32, doubled: usize| {
        // so many samples on both sides become the mean of those around them, the nearest of
        // which count twice. places start at the last sample before the edge that counts
        let at = |place: usize| {
            let place = place.min(2 * count + 1);
            if place <= count {
                p[count - place]
            } else {
                q[place - count - 1]
            }
        };
        let mut sum = all(1 << (shift - 1)).plus(at(count + 1));
        for place in 0..count {
            sum = sum.plus(at(0)).plus(at(place + 1));
        }
        for place in 1..=2 * count {
            let mut total = sum;
            for near in place - doubled..=place + doubled {
                total = total.plus(at(near));
            }
            let mean = total.each(|total| total >> shift);
            if place <= count {
                choose(&mut before[count - place], mask, mean);
            } else {
                choose(&mut after[place - count - 1], mask, mean);
            }
            sum = sum
                .plus(at(place + count + 1))
                .minus(at(place.saturating_sub(count)));
        }
    };
    if REACH == 3 {
        level(flat, 2, 3, 1);
    } else if REACH > 3 && wide != flat {
        level(flat, 3, 3, 0);
    }
    if wide != Lines::ZERO {
        level(wide, 6, 4, 1);
    }
    true
}

// a stripe ends this many rows of luma above every 64th, where deblocking changes nothing that
// the next superblock could still change
pub(super) const STRIPE: usize = 64;
pub(super) const EARLY: usize = 8;

// what all stripes of a picture need to know
pub(super) struct Finish<'a> {
    pub(super) sequence: &'a Sequence,
    pub(super) frame: &'a Frame,
    pub(super) cells: &'a Cells,
    // the strengths against ringing of each 64 by 64 samples by their number, if they have any
    pub(super) strengths: &'a [Option<u8>],
    pub(super) units: &'a [Vec<Restoration>; 3],
}

// the rows of each plane in a stripe
struct Stripe<'a> {
    number: usize,
    planes: Vec<&'a mut [u16]>,
}

impl Finish<'_> {
    pub(super) fn finish(&self, planes: &mut [Plane]) {
        const WORTH_ONE: usize = 1 << 17;
        let Self {
            sequence,
            frame,
            cells,
            ..
        } = self;
        let widens = frame.width != frame.shown_width;
        if frame.cdef.is_none() && !widens && frame.restoring == [Restoring::Nothing; 3] {
            return;
        }
        let count = (cells.rows * 4 + EARLY).div_ceil(STRIPE);
        let strides: Vec<usize> = planes.iter().map(|plane| plane.stride).collect();
        // the two rows before every end of a stripe and the two after it, as they were before any
        // stripe is finished
        let mut kept = Vec::with_capacity(planes.len());
        let mut stripes: Vec<Stripe> = (0..count)
            .map(|number| Stripe {
                number,
                planes: Vec::with_capacity(planes.len()),
            })
            .collect();
        for (number, plane) in planes.iter_mut().enumerate() {
            let (_, down) = sequence.shifts(number);
            let stride = plane.stride;
            let samples = &mut plane.samples[..((cells.rows * 4) >> down) * stride];
            let ends = (1..count).map(|end| (end * STRIPE - EARLY) >> down);
            kept.push(
                ends.flat_map(|row| &samples[(row - 2) * stride..(row + 2) * stride])
                    .copied()
                    .collect::<Vec<u16>>(),
            );
            let first = ((STRIPE - EARLY) >> down) * stride;
            let (first, rest) = samples.split_at_mut(first.min(samples.len()));
            let rest = rest.chunks_mut((STRIPE >> down) * stride);
            for (stripe, rows) in stripes.iter_mut().zip(std::iter::once(first).chain(rest)) {
                stripe.planes.push(rows);
            }
        }
        let threads = sharers(frame.shown_width * frame.height, WORTH_ONE);
        share_out(stripes, threads, |stripe| {
            finish_stripe(self, stripe, &kept, &strides)
        });
    }
}

// samples around the ones to be filtered, which filters read while they write the plane
pub(super) struct Window {
    pub(super) samples: Vec<u16>,
    pub(super) stride: usize,
}

impl Window {
    // as many as a filter looks past the sides and the ends
    pub(super) const SIDE: usize = 8;
    pub(super) const ENDS: usize = 3;

    pub(super) fn at(&self, row: usize, column: usize) -> usize {
        (row + Self::ENDS) * self.stride + Self::SIDE + column
    }
}

wide! {
    fn finish_stripe(finish: &Finish, stripe: Stripe, kept: &[Vec<u16>], strides: &[usize]) {
        let Finish { sequence, frame, cells, .. } = *finish;
        let Stripe { number: stripe, planes } = stripe;
        let mut window = Window { samples: Vec::new(), stride: 0 };
        // for each 8 by 8 samples of luma in which direction they vary least and how much more
        // they do across it
        let mut directions = Vec::new();
        for (plane, rows) in planes.into_iter().enumerate() {
            let (across, _) = sequence.shifts(plane);
            let stride = strides[plane];
            let end = |end: usize, first: usize| {
                &kept[plane][((end - 1) * 4 + first) * stride..][..2 * stride]
            };
            let above = (stripe > 0).then(|| end(stripe, 0));
            let last = (stripe + 1) * STRIPE - EARLY >= cells.rows * 4;
            let below = (!last).then(|| end(stripe + 1, 2));
            let decoded = (cells.columns * 4) >> across;
            if let Some(cdef) = &frame.cdef {
                window.stride = decoded + 2 * Window::SIDE;
                window.samples.clear();
                let high = rows.len() / stride + 2 * Window::ENDS;
                window.samples.resize(high * window.stride, OUTSIDE);
                let sources = (above.into_iter().flat_map(|above| above.chunks_exact(stride)))
                    .chain(rows.chunks_exact(stride))
                    .chain(below.into_iter().flat_map(|below| below.chunks_exact(stride)));
                let first = Window::ENDS - if above.is_some() { 2 } else { 0 };
                let lines = window.samples.chunks_exact_mut(window.stride).skip(first);
                for (line, source) in lines.zip(sources) {
                    line[Window::SIDE..][..decoded].copy_from_slice(&source[..decoded]);
                }
                let place = (plane, stripe);
                soften_stripe(finish, cdef, &window, &mut directions, rows, stride, place);
            }
            let coded = frame.width.div_ceil(1 << across);
            let shown = frame.shown_width.div_ceil(1 << across);
            if coded != shown {
                for row in rows.chunks_exact_mut(stride) {
                    widen(row, (coded, decoded), shown, sequence.depth);
                }
            }
            if frame.restoring[plane] != Restoring::Nothing {
                restore(finish, &mut window, rows, stride, above, below, (plane, stripe));
            }
        }
    }
}

// stands for a sample outside of the picture. it is the least of all as a signed number and
// larger than any sample as an unsigned one, and so far from all of them that it never counts
const OUTSIDE: u16 = 0x8000;

#[inline(always)]
fn soften_stripe(
    finish: &Finish,
    cdef: &Cdef,
    window: &Window,
    directions: &mut Vec<(u8, i32)>,
    out: &mut [u16],
    stride: usize,
    (plane, stripe): (usize, usize),
) {
    let Finish {
        sequence,
        cells,
        strengths,
        ..
    } = *finish;
    let scale = sequence.depth - 8;
    let (across, down) = sequence.shifts(plane);
    let (wide, high) = (8 >> across, 8 >> down);
    // in blocks of 8 by 8 samples of luma
    let first = (stripe * STRIPE).saturating_sub(EARLY) / 8;
    let columns = cells.columns / 2;
    if plane == 0 {
        directions.clear();
        directions.resize(STRIPE / 8 * columns, (0, 0));
    }
    let damping = (cdef.damping + scale as i32) as u32 - u32::from(plane > 0);
    for row in 0..out.len() / stride / high {
        let luma_row = first + row;
        let pair = &cells.cells[luma_row * 2 * cells.columns..][..2 * cells.columns];
        let (upper, lower) = pair.split_at(cells.columns);
        let groups = cells.columns.div_ceil(16);
        let strengths = &strengths[luma_row / 8 * groups..][..groups];
        for (group, strengths) in strengths.iter().enumerate() {
            let Some(number) = strengths else {
                continue;
            };
            let strengths = cdef.strengths[usize::from(*number)];
            let [primary, secondary] =
                strengths[plane.min(1)].map(|strength| (strength as u16) << scale);
            let directed = strengths[0][0] > 0 || strengths[1][0] > 0;
            if primary == 0 && secondary == 0 && !(plane == 0 && directed) {
                continue;
            }
            for column in group * 8..(group * 8 + 8).min(columns) {
                let skips = |cells: &[Cell]| cells[column * 2].skip && cells[column * 2 + 1].skip;
                if skips(upper) && skips(lower) {
                    continue;
                }
                let at = window.at(row * high, column * wide);
                let place = row * columns + column;
                if plane == 0 && directed {
                    directions[place] = direction(&window.samples[at..], window.stride, scale);
                }
                let (direction, variance) = directions[place];
                let way = match (primary, plane) {
                    (0, _) => 0,
                    (_, 0) => usize::from(direction),
                    _ => usize::from(CDEF_UV_DIRECTION[across][down][usize::from(direction)]),
                };
                let mut primary = primary;
                if plane == 0 {
                    primary = match variance >> 6 {
                        _ if variance == 0 => 0,
                        0 => (primary * 4 + 8) >> 4,
                        high => (primary * (4 + high.ilog2().min(12) as u16) + 8) >> 4,
                    };
                }
                let out = &mut out[row * high * stride + column * wide..];
                let pull = |strength: u16, weights: [i16; 2]| Pull {
                    strength,
                    shift: damping.saturating_sub(u32::from(strength.max(1)).ilog2()),
                    weights,
                };
                let odd = primary >> scale & 1 == 1;
                let primary = pull(primary, if odd { [3, 3] } else { [4, 2] });
                let secondary = pull(secondary, [2, 1]);
                let place = (at, out, stride, high, way);
                match (wide, primary.strength > 0, secondary.strength > 0) {
                    (_, false, false) => {}
                    (8, true, true) => soften::<8, true, true>(window, place, &primary, &secondary),
                    (8, true, false) => {
                        soften::<8, true, false>(window, place, &primary, &secondary)
                    }
                    (8, ..) => soften::<8, false, true>(window, place, &primary, &secondary),
                    (_, true, true) => soften::<4, true, true>(window, place, &primary, &secondary),
                    (_, true, false) => {
                        soften::<4, true, false>(window, place, &primary, &secondary)
                    }
                    _ => soften::<4, false, true>(window, place, &primary, &secondary),
                }
            }
        }
    }
}

// how strongly a sample is drawn to others at most, how soon less so the more they differ, and
// how much the nearer and the further one count
struct Pull {
    strength: u16,
    shift: u32,
    weights: [i16; 2],
}

#[inline(always)]
fn gather<const WIDE: usize>(samples: &[u16], at: usize, stride: usize) -> [u16; 16] {
    let mut lanes = [0; 16];
    for (row, lanes) in lanes.as_chunks_mut::<WIDE>().0.iter_mut().enumerate() {
        lanes.copy_from_slice(&samples[at + row * stride..][..WIDE]);
    }
    lanes
}

// filters a block by the samples along a direction and by those half way from it to both sides
#[inline(always)]
fn soften<const WIDE: usize, const PRIMARY: bool, const SECONDARY: bool>(
    window: &Window,
    (at, out, stride, high, way): (usize, &mut [u16], usize, usize, usize),
    primary: &Pull,
    secondary: &Pull,
) {
    for row in (0..high).step_by(16 / WIDE) {
        let at = at + row * window.stride;
        let own = gather::<WIDE>(&window.samples, at, window.stride);
        let mut sum = [0_i16; 16];
        let (mut least, mut most) = (own, own);
        let pulls = [
            (PRIMARY, 0, primary),
            (SECONDARY, 2, secondary),
            (SECONDARY, 6, secondary),
        ];
        for (_, turn, pull) in pulls.into_iter().filter(|(used, ..)| *used) {
            for (steps, &weight) in CDEF_DIRECTIONS[(way + turn) % 8].iter().zip(&pull.weights) {
                let step = steps[0] * window.stride as isize + steps[1];
                for from in [at.wrapping_add_signed(step), at.wrapping_add_signed(-step)] {
                    let other = gather::<WIDE>(&window.samples, from, window.stride);
                    for lane in 0..16 {
                        let (own, other) = (own[lane], other[lane]);
                        let size = own.abs_diff(other);
                        let held =
                            pull.strength.saturating_sub(size >> pull.shift).min(size) as i16;
                        sum[lane] += weight * if other < own { -held } else { held };
                        if PRIMARY && SECONDARY {
                            least[lane] = least[lane].min(other);
                            most[lane] = (most[lane] as i16).max(other as i16) as u16;
                        }
                    }
                }
            }
        }
        let mut lanes = [0; 16];
        for (lane, value) in lanes.iter_mut().enumerate() {
            let sum = (8 + sum[lane] - i16::from(sum[lane] < 0)) >> 4;
            let filtered = own[lane] as i16 + sum;
            // one of both filters alone never gets further than the samples it goes by
            *value = if PRIMARY && SECONDARY {
                filtered.max(least[lane] as i16).min(most[lane] as i16) as u16
            } else {
                filtered as u16
            };
        }
        for (lanes, out) in lanes
            .as_chunks::<WIDE>()
            .0
            .iter()
            .zip(out[row * stride..].chunks_mut(stride))
        {
            out[..WIDE].copy_from_slice(lanes);
        }
    }
}

// along which of eight directions a block of 8 by 8 samples varies least, and how much more it
// does across it
#[inline(always)]
fn direction(samples: &[u16], stride: usize, scale: u32) -> (u8, i32) {
    let mut rows = [Lanes([0_i16; 8]); 8];
    for (row, samples) in rows.iter_mut().zip(samples.chunks(stride)) {
        for (value, &sample) in row.0.iter_mut().zip(&samples[..8]) {
            *value = (sample >> scale) as i16 - 128;
        }
    }
    let columns = Lanes::turned(rows);
    let (row_pairs, column_pairs) = (paired(&rows), paired(&columns));
    // 840 over how many samples each line has
    const DIAGONAL: [i32; 16] = [
        840, 420, 280, 210, 168, 140, 120, 105, 120, 140, 168, 210, 280, 420, 840, 0,
    ];
    const STEEP: [i32; 16] = [
        420, 210, 140, 105, 105, 105, 105, 105, 140, 210, 420, 0, 0, 0, 0, 0,
    ];
    const STRAIGHT: [i32; 16] = [105; 16];
    let costs = [
        cost(&rows, &DIAGONAL, |row| row),
        cost(&column_pairs, &STEEP, |pair| pair),
        cost(&columns, &STRAIGHT, |_| 0),
        cost(&column_pairs, &STEEP, |pair| 3 - pair),
        cost(&columns, &DIAGONAL, |column| 7 - column),
        cost(&row_pairs, &STEEP, |pair| 3 - pair),
        cost(&rows, &STRAIGHT, |_| 0),
        cost(&row_pairs, &STEEP, |pair| pair),
    ];
    let mut best = 0;
    for (direction, &cost) in costs.iter().enumerate() {
        if cost > costs[best] {
            best = direction;
        }
    }
    (best as u8, (costs[best] - costs[(best + 4) % 8]) >> 10)
}

#[inline(always)]
fn paired(rows: &[Lanes<i16>; 8]) -> [Lanes<i16>; 4] {
    let mut pairs = [rows[0], rows[2], rows[4], rows[6]];
    for (pair, rows) in pairs.iter_mut().zip(rows.as_chunks::<2>().0) {
        *pair = pair.with(rows[1], |first, second| first + second);
    }
    pairs
}

// how even the lines along a direction are: the squares of their sums by their weights, where
// each row begins at another line
#[inline(always)]
fn cost(rows: &[Lanes<i16>], weights: &[i32; 16], line: impl Fn(usize) -> usize) -> i32 {
    let mut sums = [0_i16; 16];
    for (number, row) in rows.iter().enumerate() {
        let mut moved = [0; 16];
        moved[line(number)..][..8].copy_from_slice(&row.0);
        for (sum, value) in sums.iter_mut().zip(moved) {
            *sum += value;
        }
    }
    (sums.iter().zip(weights))
        .map(|(&sum, weight)| i32::from(sum) * i32::from(sum) * weight)
        .sum()
}
