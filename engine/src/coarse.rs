// pictures with one pixel for many. a wide blur leaves nothing by which to tell one from the
// whole picture, and takes a fraction of the time on it, as chromium has it on graphics cards

use crate::scaled::{Beyond, Step};
use crate::threads::{share_rows, sharers};

// how many pixels go into one along each side for a blur with this deviation: a power of two,
// which is one where the blur is too narrow for fewer
pub(crate) fn pixels_in_one(sigma: f32) -> usize {
    // with less than this left of it the steps from one pixel to the next show
    const LEAST: f32 = 3.0;
    const MOST: u32 = 8;
    let times = sigma / LEAST;
    if !(times.is_finite() && times > 2.0) {
        return 1;
    }
    1 << (times.log2() as u32).min(MOST)
}

// the part of a picture that one with fewer pixels is made of
#[derive(Clone, Copy)]
pub(crate) struct Part<'a> {
    pub(crate) pixels: &'a [u8],
    pub(crate) stride: usize,
    pub(crate) size: (usize, usize),
    // how far before the part's corner its first pixel starts
    pub(crate) before: (usize, usize),
}

// the means of so many pixels along each side, where one that is partly beyond the picture is
// the mean of what it has, or fades
pub(crate) fn shrink(part: Part<'_>, many: usize, fades: bool) -> (Vec<u8>, (usize, usize)) {
    let Part {
        pixels,
        stride,
        size: (width, height),
        before,
    } = part;
    let size = (
        (width + before.0).div_ceil(many),
        (height + before.1).div_ceil(many),
    );
    // the pixels of the picture that one of the smaller covers
    let covered = |at: usize, before: usize, length: usize| {
        (at * many).saturating_sub(before)..((at + 1) * many - before).min(length)
    };
    let mut small = vec![0; size.0 * size.1 * 4];
    let threads = sharers(width * height, 512 * 1024);
    share_rows(&mut small, size.0 * 4, threads, |first, rows| {
        // no more than 256 rows of bytes, so none of the sums overflows
        let mut sums = vec![0_u16; width * 4];
        for (nth, row) in rows.chunks_exact_mut(size.0 * 4).enumerate() {
            sums.fill(0);
            let down = covered(first + nth, before.1, height);
            for line in down.clone() {
                let line = &pixels[line * stride..][..width * 4];
                for (sum, value) in sums.iter_mut().zip(line) {
                    *sum += u16::from(*value);
                }
            }
            let sums = sums.as_chunks::<4>().0;
            for (column, target) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let across = covered(column, before.0, width);
                let count = if fades {
                    many * many
                } else {
                    down.len() * across.len()
                } as u32;
                let mut all = [count / 2; 4];
                for sum in &sums[across] {
                    for (all, sum) in all.iter_mut().zip(sum) {
                        *all += u32::from(*sum);
                    }
                }
                *target = all.map(|all| (all / count) as u8);
            }
        }
    });
    (small, size)
}

// the shares a pixel gets of itself and of those one, two and more away: three passes of a box
// make a spline of parabolas, as wide as skia has it for the deviation, here without having to
// be of whole pixels
fn shares(sigma: f32) -> Vec<f32> {
    let wide = sigma * 3.0 * (2.0 * std::f32::consts::PI).sqrt() / 4.0;
    // what making the picture small and large again blurs is taken off
    let wide = (wide * wide - 1.0).max(1.0).sqrt();
    let mut shares = Vec::new();
    for away in 0.. {
        let at = away as f32 / wide;
        if at >= 1.5 {
            break;
        }
        shares.push(if at < 0.5 {
            0.75 - at * at
        } else {
            (1.5 - at) * (1.5 - at) / 2.0
        });
    }
    let all = shares[0] + 2.0 * shares[1..].iter().sum::<f32>();
    shares.iter().map(|share| share / all).collect()
}

// blurs such a picture, which is read past its edges as clear or as if mirrored there
pub(crate) fn blur(pixels: &mut [u8], size: (usize, usize), sigma: f32, mirrored: bool) {
    share_out::<4>(pixels, size, &shares(sigma), mirrored);
}

// gives each pixel, of so many bytes, its share of itself and of those one, two and more away from
// it, across and then down
pub(crate) fn share_out<const BYTES: usize>(
    pixels: &mut [u8],
    (width, height): (usize, usize),
    shares: &[f32],
    mirrored: bool,
) {
    let reach = shares.len() - 1;
    let row_length = width * BYTES;
    let threads = sharers(width * height, 12 * 1024);
    // where something beyond the edges is read, if anything is there
    let read = |at: isize, length: usize| match usize::try_from(at) {
        Ok(at) if at < length => Some(at),
        _ if mirrored => Some(crate::filter::mirror(at, length)),
        _ => None,
    };
    let mut across = vec![0.0_f32; row_length * height];
    let source = &*pixels;
    share_rows(&mut across, row_length, threads, |first, rows| {
        let mut line = vec![0.0_f32; (width + reach * 2) * BYTES];
        for (nth, row) in rows.chunks_exact_mut(row_length).enumerate() {
            let from = source[(first + nth) * row_length..][..row_length]
                .as_chunks::<BYTES>()
                .0;
            for (at, target) in line.as_chunks_mut::<BYTES>().0.iter_mut().enumerate() {
                let at = read(at as isize - reach as isize, width);
                *target = at.map_or([0.0; BYTES], |at| from[at].map(f32::from));
            }
            let middle = reach * BYTES;
            add_up(
                row,
                shares,
                |away| &line[middle - away * BYTES..][..row_length],
                |away| &line[middle + away * BYTES..][..row_length],
            );
        }
    });
    let none = vec![0.0_f32; row_length];
    share_rows(pixels, row_length, threads, |first, rows| {
        let mut sums = vec![0.0_f32; row_length];
        for (nth, row) in rows.chunks_exact_mut(row_length).enumerate() {
            let from = |at: isize| {
                read(at, height).map_or(&none[..], |at| &across[at * row_length..][..row_length])
            };
            let at = (first + nth) as isize;
            add_up(
                &mut sums,
                shares,
                |away| from(at - away as isize),
                |away| from(at + away as isize),
            );
            for (target, sum) in row.iter_mut().zip(&sums) {
                *target = (sum + 0.5) as u8;
            }
        }
    });
}

// a line by its share, and those on both sides of it by theirs
fn add_up<'a>(
    sums: &mut [f32],
    shares: &[f32],
    before: impl Fn(usize) -> &'a [f32],
    after: impl Fn(usize) -> &'a [f32],
) {
    for (sum, value) in sums.iter_mut().zip(before(0)) {
        *sum = value * shares[0];
    }
    for (away, share) in shares.iter().enumerate().skip(1) {
        let sides = before(away).iter().zip(after(away));
        for (sum, (before, after)) in sums.iter_mut().zip(sides) {
            *sum += (before + after) * share;
        }
    }
}

// what places of the whole picture lie between, going evenly from the middle of one of so many
// pixels to that of the next
pub(crate) fn steps(places: std::ops::Range<usize>, many: usize, length: usize) -> Vec<Step> {
    let place = |place: usize| (place as f32 + 0.5) / many as f32 - 0.5;
    places
        .map(|at| Step::at(place(at), length as u32, Beyond::Last))
        .collect()
}
