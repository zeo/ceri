// samples of luma and chroma become colours with the numbers of libyuv, through which browsers
// take them, so that even what it rounds away is the same

use super::frame::Picture;
use crate::css::Color;
use crate::threads::{share_rows, sharers};

// what samples stand for, by the numbers ITU-T H.273 gives each way
#[derive(Clone, Copy)]
pub(super) struct Meaning {
    pub(super) primaries: u16,
    pub(super) transfer: u16,
    pub(super) matrix: u16,
    pub(super) full_range: bool,
}

// the factor and offset of luma, then how much blue takes from the first plane of chroma,
// green from both and red from the second, all in 64ths
type Factors = (u16, [i16; 5]);

// of BT.601, BT.709 and BT.2020, each in the limited range and in the full one
const FACTORS: [[Factors; 2]; 3] = [
    [
        (18997, [-1160, 128, 25, 52, 102]),
        (16320, [32, 113, 22, 46, 90]),
    ],
    [
        (18997, [-1160, 128, 14, 34, 115]),
        (16320, [32, 119, 12, 30, 101]),
    ],
    [
        (19003, [-1160, 128, 12, 42, 107]),
        (16320, [32, 120, 11, 37, 94]),
    ],
];

enum Matrix {
    Common(Factors),
    // the shares red and blue have in luma
    Shares(f32, f32),
    Identity,
    Ycgco,
    // YCgCo in whole numbers, which takes two bits more than it gives
    Reversible,
}

fn matrix(picture: &Picture, meaning: Meaning) -> Option<Matrix> {
    let common =
        |standard: usize| Matrix::Common(FACTORS[standard][usize::from(meaning.full_range)]);
    let gray = picture.planes.len() == 1;
    Some(match (meaning.matrix, meaning.primaries) {
        (3 | 10 | 11 | 13 | 14 | 17, _) => return None,
        (8 | 16, _) if !meaning.full_range => return None,
        (16, _) if picture.sequence.depth != 10 => return None,
        (0 | 16, _) if gray => common(0),
        (0, _) if picture.sequence.shifts(1) != (0, 0) => return None,
        (0, _) => Matrix::Identity,
        (4, _) => Matrix::Shares(0.3, 0.11),
        (7, _) | (12, 7) => Matrix::Shares(0.212, 0.087),
        (8, _) => Matrix::Ycgco,
        (16, _) => Matrix::Reversible,
        (12, 4) => Matrix::Shares(0.299, 0.1146),
        (12, 8) => Matrix::Shares(0.2536, 0.06808),
        (12, 11) => Matrix::Shares(0.2095, 0.0689),
        (12, 12) => Matrix::Shares(0.229, 0.0793),
        (12, 22) => Matrix::Shares(0.2318, 0.096),
        (9, _) | (12, 9) => common(2),
        (12, 5 | 6) => common(0),
        (1 | 12, _) => common(1),
        _ => common(0),
    })
}

// none when no browser takes the picture either
pub(super) fn convert(
    picture: &Picture,
    (width, height): (usize, usize),
    meaning: Meaning,
) -> Option<Vec<Color>> {
    const WORTH_ONE: usize = 1 << 19;
    let matrix = matrix(picture, meaning)?;
    // there are no curves for these transfer functions
    if (9..=12).contains(&meaning.transfer) {
        return None;
    }
    let mut pixels = vec![Color::BLACK; width * height];
    let threads = sharers(pixels.len(), WORTH_ONE);
    share_rows(&mut pixels, width, threads, |first, rows| {
        fill(
            picture,
            &matrix,
            meaning.full_range,
            (width, height),
            first,
            rows,
        );
    });
    Some(pixels)
}

wide! {
    fn fill(
        picture: &Picture,
        matrix: &Matrix,
        full_range: bool,
        size: (usize, usize),
        first: usize,
        rows: &mut [Color],
    ) {
        let (width, height) = size;
        let (across, down) = picture.sequence.shifts(1);
        let from = picture.sequence.depth;
        // libyuv has functions for some layouts of more than 8 bits, and the low bits of all
        // others are lost before anything else; what it has no numbers for is computed without
        // such loss
        let depth = match (from, matrix) {
            (_, Matrix::Common(_)) if picture.planes.len() == 1 => 8,
            (12, Matrix::Common(_)) if down == 0 => 8,
            (_, Matrix::Common(_)) => from,
            _ => 12,
        };
        let nearest = across == 0 || (depth == 12 && matches!(matrix, Matrix::Common(_)));
        let (up, back) = (depth.saturating_sub(from), from.saturating_sub(depth));
        let level = |value: u16| value >> back << up;
        let mut luma = vec![0_u16; width];
        let mut chroma = [vec![1_u16 << (depth - 1); width], vec![1 << (depth - 1); width]];
        let mut between = vec![0_u16; width.div_ceil(1 << across)];
        for (row, pixels) in rows.chunks_exact_mut(width).enumerate() {
            let y = first + row;
            for (to, &from) in luma.iter_mut().zip(picture.planes[0].row(y)) {
                *to = level(from);
            }
            for (plane, out) in picture.planes[1..].iter().zip(&mut chroma) {
                let near = plane.row(y >> down);
                if nearest {
                    for (x, to) in out.iter_mut().enumerate() {
                        *to = level(near[x >> across]);
                    }
                    continue;
                }
                let far = match y % 2 {
                    _ if down == 0 || y == 0 => near,
                    1 if y + 1 == height => near,
                    1 => plane.row(y / 2 + 1),
                    _ => plane.row(y / 2 - 1),
                };
                for ((to, &near), &far) in between.iter_mut().zip(near).zip(far) {
                    *to = 3 * level(near) + level(far);
                }
                spread(&between, out);
            }
            match matrix {
                Matrix::Common(factors) => common(&luma, &chroma, depth, factors, pixels),
                matrix => rare(&luma, &chroma, from, matrix, full_range, pixels),
            }
        }
    }
}

// a row of chroma, four times as large as it is, over twice as many columns
#[inline(always)]
fn spread(from: &[u16], to: &mut [u16]) {
    let last = to.len() - 1;
    for (pair, near) in to[1..]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(from.windows(2))
    {
        pair[0] = (3 * near[0] + near[1] + 8) >> 4;
        pair[1] = (near[0] + 3 * near[1] + 8) >> 4;
    }
    to[0] = (from[0] + 2) >> 2;
    to[last] = (from[last / 2] + 2) >> 2;
}

#[inline(always)]
fn common(luma: &[u16], chroma: &[Vec<u16>; 2], depth: u32, factors: &Factors, out: &mut [Color]) {
    let (scale, [offset, blue_first, green_first, green_second, red_second]) = *factors;
    for (((pixel, &y), &first), &second) in
        (out.iter_mut().zip(luma)).zip(&chroma[0]).zip(&chroma[1])
    {
        // over all sixteen bits, the high ones again in the low ones
        let y = u32::from(y << (16 - depth) | y >> (2 * depth - 16));
        let y = ((y * u32::from(scale)) >> 16) as i16 + offset;
        let near = |value: u16| (value >> (depth - 8)).min(255) as i16 - 128;
        let (first, second) = (near(first), near(second));
        let part = |value: i16| (value >> 6).clamp(0, 255) as u8;
        *pixel = Color {
            red: part(y.saturating_add(second * red_second)),
            green: part(y - first * green_first - second * green_second),
            blue: part(y.saturating_add(first * blue_first)),
            alpha: 255,
        };
    }
}

#[inline(always)]
fn rare(
    luma: &[u16],
    chroma: &[Vec<u16>; 2],
    depth: u32,
    matrix: &Matrix,
    full_range: bool,
    out: &mut [Color],
) {
    // all samples here are as large as those of 12 bits
    let (black, range, chroma_range) = if full_range {
        let most = (((1 << depth) - 1) << (12 - depth)) as f32;
        (0.0, most, most)
    } else {
        (256.0, 3504.0, 3584.0)
    };
    for (((pixel, &y), &first), &second) in
        (out.iter_mut().zip(luma).zip(&chroma[0])).zip(&chroma[1])
    {
        let bright = |value: u16| (f32::from(value) - black) / range;
        let colored = |value: u16| (f32::from(value) - 2048.0) / chroma_range;
        let [red, green, blue] = match *matrix {
            Matrix::Shares(red, blue) => {
                let (y, cb, cr) = (bright(y), colored(first), colored(second));
                let green = red * (1.0 - red) * cr + blue * (1.0 - blue) * cb;
                [
                    y + 2.0 * (1.0 - red) * cr,
                    y - 2.0 * green / (1.0 - red - blue),
                    y + 2.0 * (1.0 - blue) * cb,
                ]
            }
            Matrix::Ycgco => {
                let (y, green, orange) = (bright(y), colored(first), colored(second));
                [y - green + orange, y + green, y - green - orange]
            }
            Matrix::Reversible => {
                let [y, green, orange] = [y, first, second].map(|value| i32::from(value >> 2));
                let (green, orange) = (green - 512, orange - 512);
                let y = y - (green >> 1);
                let blue = (y - (orange >> 1)).clamp(0, 255);
                [blue + orange, y + green, blue].map(|value| value as f32 / 255.0)
            }
            _ => [bright(second), bright(y), bright(first)],
        };
        let part = |value: f32| (value.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        *pixel = Color {
            red: part(red),
            green: part(green),
            blue: part(blue),
            alpha: 255,
        };
    }
}

// colours take the alpha of another picture of the same size and depth, and a colour already
// multiplied by it is divided again
pub(super) fn take_alpha(pixels: &mut [Color], width: usize, alpha: &Picture, premultiplied: bool) {
    let (plane, depth) = (&alpha.planes[0], alpha.sequence.depth);
    let most = (1 << depth) - 1;
    let (black, range) = if alpha.sequence.full_range {
        (0, most)
    } else {
        (16 << (depth - 8), 219 << (depth - 8))
    };
    for (y, pixels) in pixels.chunks_exact_mut(width).enumerate() {
        for (pixel, &alpha) in pixels.iter_mut().zip(plane.row(y)) {
            let alpha = u32::from(alpha).saturating_sub(black).min(range);
            let alpha = ((alpha * most + range / 2) / range) >> (depth - 8);
            // a colour here is the one that comes out the same when it is drawn
            let straight = |value: u8| {
                let value = u32::from(value);
                let value = if premultiplied {
                    value
                } else {
                    (value * alpha + 255) >> 8
                };
                ((value * 255 + alpha / 2) / alpha).min(255) as u8
            };
            *pixel = match alpha {
                0 => Color::transparent(),
                255 => *pixel,
                _ => Color {
                    red: straight(pixel.red),
                    green: straight(pixel.green),
                    blue: straight(pixel.blue),
                    alpha: alpha as u8,
                },
            };
        }
    }
}
