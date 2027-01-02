// prediction of a transform's block from the samples around it: from the edges above and to the
// left, from luma for chroma, and from an area decoded before

use super::frame::Plane;
use super::tables::{ANGLE_STEPS, FILTER_INTRA_TAPS, SMOOTH_WEIGHTS};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Dc,
    // in degrees, 90 from above and 180 from the left
    Angle(i32),
    Smooth,
    SmoothVertical,
    SmoothHorizontal,
    Paeth,
    Filter(usize),
}

// where a block is and which samples around it there are
pub(super) struct Place {
    pub(super) x: usize,
    pub(super) y: usize,
    pub(super) width: usize,
    pub(super) height: usize,
    pub(super) above: bool,
    pub(super) left: bool,
    pub(super) above_right: bool,
    pub(super) below_left: bool,
    // the size of the decoded part of the plane
    pub(super) ends: (usize, usize),
}

// how directional prediction treats the edges, and whether a block beside was predicted smoothly
#[derive(Clone, Copy)]
pub(super) struct Smoothing {
    pub(super) filters: bool,
    pub(super) smooth: bool,
}

// samples before the first of an edge, for its corner and what upsampling puts there
const BEFORE: usize = 16;
// the longest edge is 128, and an angle can reach past its end for as far as 64 more
type Edge = [u16; BEFORE + 128 + 64];

// the samples above and to the left of a block, of which there are only those its mode asks for
pub(super) struct Edges {
    above: Edge,
    left: Edge,
}

impl Default for Edges {
    fn default() -> Self {
        Self {
            above: [0; _],
            left: [0; _],
        }
    }
}

wide! {
    pub(super) fn intra(
        plane: &mut Plane,
        place: &Place,
        mode: Mode,
        smoothing: Smoothing,
        depth: u32,
        edges: &mut Edges,
    ) {
        gather(plane, place, mode, depth, edges);
        match (mode, place.width) {
            (Mode::Angle(angle), _) if angle % 90 != 0 => {
                directional(plane, place, angle, smoothing, depth, edges);
            }
            (Mode::Filter(filter), _) => recursive(plane, place, filter, depth, edges),
            (_, 4) => fill::<4>(plane, place, mode, depth, edges),
            (_, 8) => fill::<8>(plane, place, mode, depth, edges),
            (_, 16) => fill::<16>(plane, place, mode, depth, edges),
            (_, 32) => fill::<32>(plane, place, mode, depth, edges),
            _ => fill::<64>(plane, place, mode, depth, edges),
        }
    }
}

#[inline(always)]
fn gather(plane: &Plane, place: &Place, mode: Mode, depth: u32, edges: &mut Edges) {
    let &Place {
        x,
        y,
        width,
        height,
        ..
    } = place;
    let Edges { above, left } = edges;
    let (stride, samples) = (plane.stride, &plane.samples[..]);
    let at = y * stride + x;
    let middle = 1_u16 << (depth - 1);
    let long = width + height;
    let (across, down) = match mode {
        Mode::Angle(..90) => (long, 0),
        Mode::Angle(90) => (width, 0),
        Mode::Angle(180) => (0, height),
        Mode::Angle(181..) => (0, long),
        _ => (width, height),
    };
    let corner = match (place.above, place.left) {
        (true, true) => samples[at - stride - 1],
        (true, false) => samples[at - stride],
        (false, true) => samples[at - 1],
        (false, false) => middle,
    };
    above[BEFORE - 1] = corner;
    left[BEFORE - 1] = corner;
    if across > 0 {
        let above = &mut above[BEFORE..][..across];
        if place.above {
            let reach = if place.above_right { 2 * width } else { width };
            let count = reach.min(place.ends.0 - x).min(across);
            above[..count].copy_from_slice(&samples[at - stride..][..count]);
            let last = above[count - 1];
            above[count..].fill(last);
        } else {
            above.fill(if place.left {
                samples[at - 1]
            } else {
                middle - 1
            });
        }
    }
    if down > 0 {
        let left = &mut left[BEFORE..][..down];
        if place.left {
            let reach = if place.below_left { 2 * height } else { height };
            let count = reach.min(place.ends.1 - y).min(down);
            for (left, row) in left[..count]
                .iter_mut()
                .zip(samples[at - 1..].chunks(stride))
            {
                *left = row[0];
            }
            let last = left[count - 1];
            left[count..].fill(last);
        } else {
            left.fill(if place.above {
                samples[at - stride]
            } else {
                middle + 1
            });
        }
    }
}

// all modes whose samples do not depend on each other and come straight from above or the left
#[inline(always)]
fn fill<const WIDTH: usize>(
    plane: &mut Plane,
    place: &Place,
    mode: Mode,
    depth: u32,
    edges: &Edges,
) {
    let height = place.height;
    let (Some(above), left) = (
        edges.above[BEFORE..].first_chunk::<WIDTH>(),
        &edges.left[BEFORE..][..height],
    ) else {
        return;
    };
    let rows = plane.samples[place.y * plane.stride + place.x..].chunks_mut(plane.stride);
    let rows = rows
        .take(height)
        .filter_map(|row| row.first_chunk_mut::<WIDTH>());
    match mode {
        Mode::Angle(90) => rows.for_each(|row| *row = *above),
        Mode::Angle(_) => {
            for (row, &side) in rows.zip(left) {
                *row = [side; WIDTH];
            }
        }
        Mode::Smooth => {
            let (Some(across), down) = (weights(WIDTH).first_chunk::<WIDTH>(), weights(height))
            else {
                return;
            };
            let (right, bottom) = (u32::from(above[WIDTH - 1]), u32::from(left[height - 1]));
            for ((row, &side), &down) in rows.zip(left).zip(down) {
                let side = u32::from(side);
                let from_bottom = (256 - down) * bottom + 256;
                for x in 0..WIDTH {
                    let sum = down * u32::from(above[x])
                        + from_bottom
                        + across[x] * side
                        + (256 - across[x]) * right;
                    row[x] = (sum >> 9) as u16;
                }
            }
        }
        Mode::SmoothVertical => {
            let bottom = u32::from(left[height - 1]);
            for (row, &down) in rows.zip(weights(height)) {
                let from_bottom = (256 - down) * bottom + 128;
                for x in 0..WIDTH {
                    row[x] = ((down * u32::from(above[x]) + from_bottom) >> 8) as u16;
                }
            }
        }
        Mode::SmoothHorizontal => {
            let Some(across) = weights(WIDTH).first_chunk::<WIDTH>() else {
                return;
            };
            let right = u32::from(above[WIDTH - 1]);
            for (row, &side) in rows.zip(left) {
                for x in 0..WIDTH {
                    let sum = across[x] * u32::from(side) + (256 - across[x]) * right + 128;
                    row[x] = (sum >> 8) as u16;
                }
            }
        }
        Mode::Paeth => {
            let corner = edges.above[BEFORE - 1];
            for (row, &side) in rows.zip(left) {
                let from_top = side.abs_diff(corner);
                for x in 0..WIDTH {
                    // how far the sum of both less the corner is from each of them
                    let from_side = above[x].abs_diff(corner);
                    let from_corner = (above[x] + side).abs_diff(2 * corner);
                    row[x] = if from_side <= from_top && from_side <= from_corner {
                        side
                    } else if from_top <= from_corner {
                        above[x]
                    } else {
                        corner
                    };
                }
            }
        }
        Mode::Dc | Mode::Filter(_) => {
            let sum = |edge: &[u16]| edge.iter().map(|&sample| u32::from(sample)).sum::<u32>();
            let (width, height) = (WIDTH as u32, height as u32);
            let mean = match (place.above, place.left) {
                (true, true) => {
                    (sum(above) + sum(left) + ((width + height) >> 1)) / (width + height)
                }
                (true, false) => (sum(above) + (width >> 1)) / width,
                (false, true) => (sum(left) + (height >> 1)) / height,
                (false, false) => 1 << (depth - 1),
            };
            rows.for_each(|row| *row = [mean as u16; WIDTH]);
        }
    }
}

fn weights(length: usize) -> &'static [u32] {
    &SMOOTH_WEIGHTS[length - 4..][..length]
}

// four by two samples at a time from the seven above and to the left of them, which may be ones
// predicted just before
#[inline(always)]
fn recursive(plane: &mut Plane, place: &Place, filter: usize, depth: u32, edges: &Edges) {
    let &Place { width, height, .. } = place;
    let Edges { above, left } = edges;
    let (stride, samples) = (plane.stride, &mut plane.samples);
    let at = place.y * stride + place.x;
    let most = (1 << depth) - 1;
    for y in (0..height).step_by(2) {
        for x in (0..width).step_by(4) {
            let place = at + y * stride + x;
            let mut near = [0; 7];
            for (index, near) in near[..5].iter_mut().enumerate() {
                *near = i32::from(if y == 0 {
                    above[BEFORE + x + index - 1]
                } else if x == 0 && index == 0 {
                    left[BEFORE + y - 1]
                } else {
                    samples[place - stride + index - 1]
                });
            }
            for (index, near) in near[5..].iter_mut().enumerate() {
                *near = i32::from(if x == 0 {
                    left[BEFORE + y + index]
                } else {
                    samples[place + index * stride - 1]
                });
            }
            for (number, taps) in FILTER_INTRA_TAPS[filter].iter().enumerate() {
                let sum: i32 = taps.iter().zip(&near).map(|(tap, near)| tap * near).sum();
                // halves round away from zero
                let value = (sum + 8 - i32::from(sum < 0)) >> 4;
                samples[place + number / 4 * stride + number % 4] = value.clamp(0, most) as u16;
            }
        }
    }
}

#[inline(always)]
fn directional(
    plane: &mut Plane,
    place: &Place,
    angle: i32,
    smoothing: Smoothing,
    depth: u32,
    edges: &mut Edges,
) {
    let &Place {
        x,
        y,
        width,
        height,
        ..
    } = place;
    let Edges { above, left } = edges;
    let rows = plane.samples[y * plane.stride + x..]
        .chunks_mut(plane.stride)
        .take(height);
    let rows = rows.map(|row| &mut row[..width]);
    let (mut finer_above, mut finer_left) = (false, false);
    if smoothing.filters {
        let long = width + height;
        if angle > 90 && angle < 180 && long >= 24 {
            let sum = u32::from(left[BEFORE]) * 5
                + u32::from(above[BEFORE - 1]) * 6
                + u32::from(above[BEFORE]) * 5;
            let corner = ((sum + 8) >> 4) as u16;
            above[BEFORE - 1] = corner;
            left[BEFORE - 1] = corner;
        }
        if place.above && angle < 180 {
            let count = width.min(place.ends.0 - x) + if angle < 90 { height } else { 0 } + 1;
            smooth_edge(above, count, strength(long, angle - 90, smoothing.smooth));
        }
        if place.left && angle > 90 {
            let count = height.min(place.ends.1 - y) + if angle > 180 { width } else { 0 } + 1;
            smooth_edge(left, count, strength(long, angle - 180, smoothing.smooth));
        }
        let finer = |from: i32| {
            let from = from.abs();
            from > 0 && from < 40 && long <= if smoothing.smooth { 8 } else { 16 }
        };
        finer_above = angle < 180 && finer(angle - 90);
        if finer_above {
            let count = width + if angle < 90 { height } else { 0 };
            upsample(above, count, depth);
        }
        finer_left = angle > 90 && finer(angle - 180);
        if finer_left {
            let count = height + if angle > 180 { width } else { 0 };
            upsample(left, count, depth);
        }
    }
    let between = |edge: &[u16], part: u32| {
        let (near, far) = (u32::from(edge[0]), u32::from(edge[1]));
        ((near * (32 - part) + far * part + 16) >> 5) as u16
    };
    if angle < 90 {
        let step = ANGLE_STEPS[angle as usize] as usize;
        let finer = usize::from(finer_above);
        let last = (width + height - 1) << finer;
        // past the last sample there is only the last
        let end = above[BEFORE + last];
        above[BEFORE + last + 1..][..width << finer].fill(end);
        for (row, samples) in rows.enumerate() {
            let reach = (row + 1) * step;
            let first = (reach >> (6 - finer)).min(last);
            let part = ((reach << finer) >> 1 & 31) as u32;
            let edge = &above[BEFORE + first..];
            for (column, sample) in samples.iter_mut().enumerate() {
                *sample = between(&edge[column << finer..], part);
            }
        }
    } else if angle > 180 {
        let step = ANGLE_STEPS[270 - angle as usize] as usize;
        let finer = usize::from(finer_left);
        for (row, samples) in rows.enumerate() {
            for (column, sample) in samples.iter_mut().enumerate() {
                let reach = (column + 1) * step;
                let first = (reach >> (6 - finer)) + (row << finer);
                let part = ((reach << finer) >> 1 & 31) as u32;
                *sample = between(&left[BEFORE + first..], part);
            }
        }
    } else {
        let (across, down) = (
            ANGLE_STEPS[180 - angle as usize],
            ANGLE_STEPS[angle as usize - 90],
        );
        for (row, samples) in rows.enumerate() {
            for (column, sample) in samples.iter_mut().enumerate() {
                let (row, column) = (row as i32, column as i32);
                let finer = i32::from(finer_above);
                let reach = (column << 6) - (row + 1) * across;
                let first = reach >> (6 - finer);
                let (edge, first, part) = if first >= -(1 << finer) {
                    (&*above, first, (reach << finer) >> 1 & 31)
                } else {
                    let finer = i32::from(finer_left);
                    let reach = (row << 6) - (column + 1) * down;
                    (&*left, reach >> (6 - finer), (reach << finer) >> 1 & 31)
                };
                *sample = between(&edge[(BEFORE as i32 + first) as usize..], part as u32);
            }
        }
    }
}

// how strongly an edge is smoothed for a block with sides this long together, by how far its
// angle is from the edge's own
fn strength(long: usize, from: i32, smooth: bool) -> usize {
    let from = from.abs();
    const NEVER: i32 = i32::MAX;
    let steps = match (smooth, long) {
        (false, ..=8) => [56, NEVER, NEVER],
        (false, 9..=16) => [40, NEVER, NEVER],
        (false, 17..=24) => [8, 16, 32],
        (false, 25..=32) => [0, 4, 32],
        (true, ..=8) => [40, 64, NEVER],
        (true, 9..=16) => [20, 48, NEVER],
        (true, 17..=24) => [4, 4, 4],
        _ => [0, 0, 0],
    };
    steps.iter().filter(|&&step| from >= step).count()
}

// the count takes in the corner, which stays
fn smooth_edge(edge: &mut Edge, count: usize, strength: usize) {
    let taps: [u32; 5] = match strength {
        0 => return,
        1 => [0, 4, 8, 4, 0],
        2 => [0, 5, 6, 5, 0],
        _ => [2, 4, 4, 4, 2],
    };
    let before = *edge;
    for index in 1..count {
        let sum: u32 = (taps.iter().enumerate())
            .map(|(tap, weight)| {
                let from = (index + tap).saturating_sub(2).min(count - 1);
                weight * u32::from(before[BEFORE - 1 + from])
            })
            .sum();
        edge[BEFORE - 1 + index] = ((sum + 8) >> 4) as u16;
    }
}

// puts a sample between each two
fn upsample(edge: &mut Edge, count: usize, depth: u32) {
    let before = *edge;
    let at = |index: i32| {
        let index = index.clamp(-1, count as i32 - 1);
        i32::from(before[(BEFORE as i32 + index) as usize])
    };
    edge[BEFORE - 2] = before[BEFORE - 1];
    for index in 0..count as i32 {
        let sum = 9 * (at(index - 1) + at(index)) - at(index - 2) - at(index + 1);
        let between = ((sum + 8) >> 4).clamp(0, (1 << depth) - 1);
        let place = (BEFORE as i32 + 2 * index) as usize;
        edge[place - 1] = between as u16;
        edge[place] = at(index) as u16;
    }
}

wide! {
    // adds the shape of the luma over a chroma block, which ends where luma does, to its mean
    pub(super) fn from_luma(
        luma: &Plane,
        plane: &mut Plane,
        place: &Place,
        subsampling: (usize, usize),
        ends: (usize, usize),
        alpha: i32,
        depth: u32,
    ) {
        match place.width {
            4 => shape::<4>(luma, plane, place, subsampling, ends, alpha, depth),
            8 => shape::<8>(luma, plane, place, subsampling, ends, alpha, depth),
            16 => shape::<16>(luma, plane, place, subsampling, ends, alpha, depth),
            _ => shape::<32>(luma, plane, place, subsampling, ends, alpha, depth),
        }
    }
}

#[inline(always)]
fn shape<const WIDTH: usize>(
    luma: &Plane,
    plane: &mut Plane,
    place: &Place,
    (across, down): (usize, usize),
    ends: (usize, usize),
    alpha: i32,
    depth: u32,
) {
    let mut shape = [[0_i32; WIDTH]; 32];
    let shape = &mut shape[..place.height];
    let (x, y) = (place.x << across, place.y << down);
    let wide = ((ends.0 - x) >> across).min(WIDTH);
    let high = ((ends.1 - y) >> down).min(place.height);
    for (row, shape) in shape[..high].iter_mut().enumerate() {
        let over = &luma.samples[(y + (row << down)) * luma.stride + x..][..wide << across];
        if across == 0 {
            for (value, &sample) in shape.iter_mut().zip(over) {
                *value = i32::from(sample) << 3;
            }
        } else {
            let under =
                &luma.samples[(y + (row << down) + down) * luma.stride + x..][..wide << across];
            let pairs = over.as_chunks::<2>().0.iter().zip(under.as_chunks::<2>().0);
            for (value, (over, under)) in shape.iter_mut().zip(pairs) {
                let sum = |pair: &[u16; 2]| i32::from(pair[0]) + i32::from(pair[1]);
                *value = (sum(over) + sum(under)) << 1;
            }
        }
        let last = shape[wide - 1];
        shape[wide..].fill(last);
    }
    for row in high..shape.len() {
        shape[row] = shape[high - 1];
    }
    let sum: i32 = shape.as_flattened().iter().sum();
    let count = (WIDTH * place.height) as i32;
    let mean = (sum + count / 2) >> count.ilog2();
    let most = (1 << depth) - 1;
    let rows = plane.samples[place.y * plane.stride + place.x..].chunks_mut(plane.stride);
    for (row, shape) in rows.zip(shape) {
        for (sample, value) in row[..WIDTH].iter_mut().zip(shape) {
            let scaled = alpha * (*value - mean);
            // halves round away from zero
            let scaled = (scaled + 32 + (scaled >> 31)) >> 6;
            *sample = (i32::from(*sample) + scaled).clamp(0, most) as u16;
        }
    }
}

// copies an area decoded before, whose place is given in sixteenths of a sample; chroma's can be
// between two samples
pub(super) fn copy(
    plane: &mut Plane,
    (x, y): (usize, usize),
    (width, height): (usize, usize),
    (from_x, from_y): (usize, usize),
) {
    let (far_x, far_y) = (from_x.div_ceil(16), from_y.div_ceil(16) * plane.stride);
    let (near_x, near_y) = (from_x / 16, from_y / 16 * plane.stride);
    for row in 0..height {
        let down = row * plane.stride;
        for column in 0..width {
            let sum: u32 = [
                near_y + near_x,
                near_y + far_x,
                far_y + near_x,
                far_y + far_x,
            ]
            .iter()
            .map(|from| u32::from(plane.samples[from + down + column]))
            .sum();
            plane.samples[y * plane.stride + down + x + column] = ((sum + 2) >> 2) as u16;
        }
    }
}
