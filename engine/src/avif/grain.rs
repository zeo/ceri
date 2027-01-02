// film grain, which an encoder takes out of a picture and describes, so that a decoder can put
// its like back: noise drawn by a seed, filtered and cut into blocks, as strong as the samples
// under it ask for

use super::frame::Plane;
use super::headers::{Grain, Sequence};
use super::tables::GAUSSIAN;

// rows and columns of the noise blocks are cut from
const ROWS: usize = 73;
const COLUMNS: usize = 82;
// the side of a block of luma, and that with what the next one overlaps
const SIDE: usize = 32;
const WHOLE: usize = SIDE + 2;

type Noise = [[i32; COLUMNS]; ROWS];

struct Random(u32);

impl Random {
    fn next(&mut self, bits: u32) -> usize {
        let Self(state) = self;
        let bit = (*state ^ *state >> 1 ^ *state >> 3 ^ *state >> 12) & 1;
        *state = *state >> 1 | bit << 15;
        (*state >> (16 - bits)) as usize & ((1 << bits) - 1)
    }
}

fn round(value: i32, places: u32) -> i32 {
    (value + (1 << places >> 1)) >> places
}

pub(super) fn add(
    planes: &mut [Plane],
    grain: &Grain,
    (width, height): (usize, usize),
    sequence: &Sequence,
) {
    let scale = sequence.depth - 8;
    let held = |value: i32| value.clamp(-128 << scale, (128 << scale) - 1);
    let used: [bool; 3] = std::array::from_fn(|plane| {
        !grain.points[plane].is_empty() || plane > 0 && grain.chroma_from_luma
    });
    let noise = noise(grain, sequence, &used, held);
    let strengths: [[i32; 257]; 3] = std::array::from_fn(|plane| {
        let plane = if grain.chroma_from_luma { 0 } else { plane };
        strengths(&grain.points[plane])
    });
    let strength = |plane: usize, value: i32| {
        let place = (value >> scale) as usize;
        let (from, to) = (strengths[plane][place], strengths[plane][place + 1]);
        from + round((to - from) * (value & ((1 << scale) - 1)), scale)
    };
    let most = (256 << scale) - 1;
    let (least, limits) = if grain.restricted {
        let chroma = if sequence.matrix == 0 { 235 } else { 240 };
        (16 << scale, [235 << scale, chroma << scale])
    } else {
        (0, [most; 2])
    };
    let mut before = None;
    for (number, top) in (0..height).step_by(SIDE).enumerate() {
        let stripe: Vec<Vec<i32>> = (0..planes.len())
            .map(|plane| {
                let shifts = sequence.shifts(plane);
                stripe(&noise[plane], grain, number as u32, width, shifts, held)
            })
            .collect();
        // chroma goes by the luma that has no grain yet
        for plane in (0..planes.len()).rev().filter(|&plane| used[plane]) {
            let (across, down) = sequence.shifts(plane);
            let wide = width.div_ceil(1 << across);
            let high = (height - top).min(SIDE).div_ceil(1 << down);
            let (luma, chroma) = planes.split_at_mut(1);
            for row in 0..high {
                let line = row * (width + WHOLE);
                let noise = &stripe[plane][line..][..wide];
                let y = (top >> down) + row;
                let last = (before.as_ref())
                    .filter(|_| grain.overlap && row < 2 >> down)
                    .map(|before: &Vec<Vec<i32>>| {
                        &before[plane][((SIDE >> down) + row) * (width + WHOLE)..][..wide]
                    });
                let noise = |x: usize| match last {
                    Some(last) => overlapped(last[x], noise[x], row, down, held),
                    None => noise[x],
                };
                let changed = |sample: u16, by: i32, x: usize, limit: i32| {
                    let change = round(strength(plane, by) * noise(x), grain.strength_shift);
                    (i32::from(sample) + change).clamp(least, limit) as u16
                };
                if plane == 0 {
                    let samples = &mut luma[0].samples[y * luma[0].stride..][..wide];
                    for (x, sample) in samples.iter_mut().enumerate() {
                        *sample = changed(*sample, i32::from(*sample), x, limits[0]);
                    }
                    continue;
                }
                let luma = &luma[0].samples[(y << down) * luma[0].stride..][..width];
                let chroma = &mut chroma[plane - 1];
                let samples = &mut chroma.samples[y * chroma.stride..][..wide];
                for (x, sample) in samples.iter_mut().enumerate() {
                    let near = i32::from(luma[x << across]);
                    let far = i32::from(luma[((x << across) + across).min(width - 1)]);
                    let mean = (near + far + 1) >> 1;
                    let by = if grain.chroma_from_luma {
                        mean
                    } else {
                        let [own, other, offset] = grain.mixes[plane - 1];
                        let mixed = (mean * other + i32::from(*sample) * own) >> 6;
                        (mixed + (offset << scale)).clamp(0, most)
                    };
                    *sample = changed(*sample, by, x, limits[1]);
                }
            }
        }
        before = Some(stripe);
    }
}

fn noise(
    grain: &Grain,
    sequence: &Sequence,
    used: &[bool; 3],
    held: impl Fn(i32) -> i32,
) -> [Box<Noise>; 3] {
    let shift = 12 - sequence.depth + grain.scale_shift;
    let lag = grain.lag as usize;
    let mut all: [Box<Noise>; 3] = std::array::from_fn(|_| Box::new([[0; _]; _]));
    for plane in 0..sequence.planes() {
        if !used[plane] {
            continue;
        }
        let (across, down) = sequence.shifts(plane);
        let wide = if across == 1 { 44 } else { COLUMNS };
        let high = if down == 1 { 38 } else { ROWS };
        let mut noise: Box<Noise> = Box::new([[0; _]; _]);
        let mut random = Random(grain.seed ^ [0, 0xb524, 0x49d8][plane]);
        for row in &mut noise[..high] {
            for value in &mut row[..wide] {
                *value = round(GAUSSIAN[random.next(11)], shift);
            }
        }
        let filter = &grain.filters[plane];
        for y in 3..high {
            for x in 3..wide - 3 {
                let places = (0..=2 * lag * (lag + 1))
                    .map(|number| (number / (2 * lag + 1), number % (2 * lag + 1)));
                let mut sum = 0;
                for ((row, column), weight) in places.zip(filter) {
                    if (row, column) != (lag, lag) {
                        sum += noise[y + row - lag][x + column - lag] * weight;
                    } else if plane > 0 && used[0] {
                        // the last weight is for luma's grain at the same place
                        let (x, y) = (((x - 3) << across) + 3, ((y - 3) << down) + 3);
                        let rows = all[0][y..=y + down].iter();
                        let total = rows.flat_map(|row| &row[x..=x + across]).sum();
                        sum += round(total, (across + down) as u32) * weight;
                    }
                }
                noise[y][x] = held(noise[y][x] + round(sum, grain.filter_shift));
            }
        }
        all[plane] = noise;
    }
    all
}

// how strong grain is for each value, on lines from point to point; the last is there twice
fn strengths(points: &[(i32, i32)]) -> [i32; 257] {
    let mut strengths = [0; 257];
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return strengths;
    };
    strengths[..first.0 as usize].fill(first.1);
    for pair in points.windows(2) {
        let [from, to] = [pair[0], pair[1]];
        let wide = to.0 - from.0;
        let slope = (to.1 - from.1) * ((65536 + (wide >> 1)) / wide);
        for x in 0..wide {
            strengths[(from.0 + x) as usize] = from.1 + ((x * slope + 32768) >> 16);
        }
    }
    strengths[last.0 as usize..].fill(last.1);
    strengths
}

// the noise of a plane for 32 rows of luma and the two after them, in lines as long as the
// picture is wide and a block more
fn stripe(
    noise: &Noise,
    grain: &Grain,
    number: u32,
    width: usize,
    (across, down): (usize, usize),
    held: impl Fn(i32) -> i32 + Copy,
) -> Vec<i32> {
    let mut lines = vec![0; (width + WHOLE) * (WHOLE >> down)];
    let mut random =
        Random(grain.seed ^ ((number * 37 + 178) & 255) << 8 ^ ((number * 173 + 105) & 255));
    for left in (0..width).step_by(SIDE) {
        let place = random.next(8);
        let from = |place: usize, shift: usize| {
            if shift == 1 { 6 + place } else { 9 + place * 2 }
        };
        let (x, y) = (from(place >> 4, across), from(place & 15, down));
        let rows = lines.chunks_mut(width + WHOLE).zip(&noise[y..]);
        for (line, noise) in rows {
            let line = &mut line[left >> across..][..WHOLE >> across];
            for (column, (value, &noise)) in line.iter_mut().zip(&noise[x..]).enumerate() {
                *value = if grain.overlap && left > 0 && column < 2 >> across {
                    overlapped(*value, noise, column, across, held)
                } else {
                    noise
                };
            }
        }
    }
    lines
}

// where blocks overlap by two samples, or by one of a subsampled plane, each fades into the next
fn overlapped(
    last: i32,
    next: i32,
    place: usize,
    subsampled: usize,
    held: impl Fn(i32) -> i32,
) -> i32 {
    let (from, to) = match (subsampled, place) {
        (1, _) => (23, 22),
        (_, 0) => (27, 17),
        _ => (17, 27),
    };
    held(round(last * from + next * to, 5))
}
