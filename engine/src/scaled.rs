// pictures and layers drawn larger or smaller along the axes, a row at a time. each pixel lies
// between two of a line, and each line between two others, of which the last ones are kept: an
// enlarged picture draws several lines from them

use crate::css::Color;
use std::ops::Range;

// which two pixels of a line a place lies between, and how far on from the near one to the far
// one it is, in 256ths, which is as fine as graphics cards do it
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Step {
    near: u32,
    far: u32,
    on: u16,
}

// what there is past the ends of a line
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Beyond {
    // the last pixel goes on
    Last,
    // the line begins again
    Again,
    // nothing
    Clear,
}

// stands for a pixel that is clear
const CLEAR: u32 = u32::MAX;

impl Step {
    pub(crate) fn at(place: f32, length: u32, beyond: Beyond) -> Self {
        let floor = place.floor();
        let length = i64::from(length);
        let index = |at: i64| match beyond {
            Beyond::Last => at.clamp(0, length - 1) as u32,
            Beyond::Again => at.rem_euclid(length) as u32,
            Beyond::Clear if (0..length).contains(&at) => at as u32,
            Beyond::Clear => CLEAR,
        };
        Self {
            near: index(floor as i64),
            far: index(floor as i64 + 1),
            on: ((place - floor) * 256.0 + 0.5) as u16,
        }
    }

    // only the closer of the two, and the near one where they are as close, as chromium does
    pub(crate) fn nearest(self) -> Self {
        let at = if self.on > 128 { self.far } else { self.near };
        Self {
            near: at,
            far: at,
            on: 0,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Texels<'a> {
    Premultiplied(&'a [[u8; 4]]),
    Picture(&'a crate::image::Image),
}

pub(crate) struct Scaled<'a> {
    texels: Texels<'a>,
    width: usize,
    // the pixels of a line that are of use, by which the columns count, and one clear after them
    held: Range<usize>,
    columns: Vec<Step>,
    rows: Vec<Step>,
    // whether the columns are those of the lines as they are, and whether any of them is clear
    even: bool,
    clears: bool,
}

// two lines as they go across, and what their pixels are worked out in
#[derive(Default)]
pub(crate) struct Room {
    texels: Vec<[u8; 4]>,
    lines: [Line; 2],
    pixels: Vec<[u8; 4]>,
}

#[derive(Default)]
struct Line {
    at: Option<u32>,
    // in 256ths
    across: Vec<[u16; 4]>,
}

impl<'a> Scaled<'a> {
    pub(crate) fn new(
        texels: Texels<'a>,
        width: u32,
        mut columns: Vec<Step>,
        rows: Vec<Step>,
    ) -> Self {
        // one that is right on its near pixel asks for no other, which may be past the line
        for step in columns.iter_mut().filter(|step| step.on == 0) {
            step.far = step.near;
        }
        let ends = columns.iter().flat_map(|step| [step.near, step.far]);
        let (mut first, mut last) = (width, 0);
        for at in ends.filter(|at| *at != CLEAR) {
            (first, last) = (first.min(at), last.max(at + 1));
        }
        let held = first.min(last)..last;
        for step in &mut columns {
            for at in [&mut step.near, &mut step.far] {
                *at = if *at == CLEAR { held.end } else { *at } - held.start;
            }
        }
        let count = held.end - held.start;
        let clears = (columns.iter()).any(|step| step.near >= count || step.far >= count);
        let even = !clears
            && (columns.iter().enumerate())
                .all(|(nth, step)| step.on == 0 && step.near as usize == nth);
        let texels = match texels {
            Texels::Picture(image) => image.texels().map_or(texels, Texels::Premultiplied),
            _ => texels,
        };
        Self {
            texels,
            width: width as usize,
            held: held.start as usize..held.end as usize,
            columns,
            rows,
            even,
            clears,
        }
    }

    // the pixels of one of the rows in some of the columns, which are the same for every row
    // that is worked out in the same room
    pub(crate) fn row<'b>(
        &'b self,
        nth: usize,
        columns: Range<usize>,
        room: &'b mut Room,
    ) -> &'b [[u8; 4]] {
        let step = self.rows[nth];
        if self.even && step.on == 0 && step.near != CLEAR {
            return &self.line(step.near, &mut room.texels)[columns];
        }
        let steps = &self.columns[columns];
        let Room {
            texels,
            lines: [near, far],
            pixels,
        } = room;
        // the far line is the near one of the rows after
        if far.at == Some(step.near) {
            std::mem::swap(near, far);
        }
        for (line, at) in [(&mut *near, step.near), (&mut *far, step.far)] {
            if line.at == Some(at) || (at == step.far && step.on == 0 && at != step.near) {
                continue;
            }
            line.at = Some(at);
            line.across.clear();
            line.across.resize(steps.len(), [0; 4]);
            if at != CLEAR {
                go_across(self.line(at, texels), steps, &mut line.across);
            }
        }
        pixels.resize(steps.len(), [0; 4]);
        let far = if step.on == 0 { &*near } else { &*far };
        go_down([&near.across, &far.across], step.on, pixels);
        pixels
    }

    // the pixels of a line that are of use, premultiplied, with a clear one after them
    fn line<'b>(&'b self, at: u32, texels: &'b mut Vec<[u8; 4]>) -> &'b [[u8; 4]] {
        let start = at as usize * self.width;
        let held = start + self.held.start..start + self.held.end;
        match self.texels {
            Texels::Premultiplied(pixels) if !self.clears => return &pixels[held],
            Texels::Premultiplied(pixels) => {
                texels.clear();
                texels.extend_from_slice(&pixels[held]);
            }
            Texels::Picture(image) => {
                texels.clear();
                let colors = image.pixels[held].iter();
                texels.extend(colors.map(|color| premultiplied(*color)));
            }
        }
        texels.push([0; 4]);
        texels
    }
}

#[inline(always)]
pub(crate) fn premultiplied(color: Color) -> [u8; 4] {
    let Color {
        red,
        green,
        blue,
        alpha,
    } = color;
    if alpha == 255 {
        return [red, green, blue, 255];
    }
    let part = |channel: u8| {
        let product = u32::from(channel) * u32::from(alpha) + 128;
        ((product + (product >> 8)) >> 8) as u8
    };
    [part(red), part(green), part(blue), alpha]
}

#[cfg(target_arch = "x86_64")]
fn go_across(texels: &[[u8; 4]], steps: &[Step], across: &mut [[u16; 4]]) {
    use std::arch::x86_64::*;
    // these are in every x86_64 processor, and the store does not need its eight bytes aligned
    unsafe {
        let whole = |at: u32| _mm_cvtsi32_si128(i32::from_le_bytes(texels[at as usize]));
        for (step, target) in steps.iter().zip(across) {
            // the channels of both side by side, each pair with the shares of the two
            let both = _mm_unpacklo_epi8(whole(step.near), whole(step.far));
            let both = _mm_unpacklo_epi8(both, _mm_setzero_si128());
            let on = i32::from(step.on);
            let sums = _mm_madd_epi16(both, _mm_set1_epi32((on << 16) | (256 - on)));
            // no sum needs more than sixteen bits, which packing takes for signed
            let signed = _mm_srai_epi32::<16>(_mm_slli_epi32::<16>(sums));
            _mm_storel_epi64(target.as_mut_ptr().cast(), _mm_packs_epi32(signed, signed));
        }
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn go_across(texels: &[[u8; 4]], steps: &[Step], across: &mut [[u16; 4]]) {
    for (step, target) in steps.iter().zip(across) {
        let (near, far) = (texels[step.near as usize], texels[step.far as usize]);
        for channel in 0..4 {
            target[channel] =
                u16::from(near[channel]) * (256 - step.on) + u16::from(far[channel]) * step.on;
        }
    }
}

// what lies between two lines
fn go_down([near, far]: [&[[u16; 4]]; 2], on: u16, pixels: &mut [[u8; 4]]) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // the processor has the instructions it is built with
        return unsafe { go_down_wide([near, far], on, pixels) };
    }
    go_down_as([near, far], on, pixels);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn go_down_wide(lines: [&[[u16; 4]]; 2], on: u16, pixels: &mut [[u8; 4]]) {
    go_down_as(lines, on, pixels);
}

#[inline(always)]
fn go_down_as([near, far]: [&[[u16; 4]]; 2], on: u16, pixels: &mut [[u8; 4]]) {
    let (stays, on) = (256 - u32::from(on), u32::from(on));
    let lines = near.as_flattened().iter().zip(far.as_flattened());
    for (channel, (near, far)) in pixels.as_flattened_mut().iter_mut().zip(lines) {
        let sum = u32::from(*near) * stays + u32::from(*far) * on;
        *channel = ((sum + (1 << 15)) >> 16) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drawn(width: u32, height: u32, opaque: bool) -> crate::image::Image {
        let value = |at: usize| (at * 7919 % 251) as u8;
        let mut picture = crate::image::Image::new(width, height);
        for (at, pixel) in picture.pixels.iter_mut().enumerate() {
            *pixel = Color {
                red: value(at * 4),
                green: value(at * 4 + 1),
                blue: value(at * 4 + 2),
                alpha: if opaque { 255 } else { value(at * 4 + 3) },
            };
        }
        picture
    }

    #[test]
    fn rows_come_out_as_each_pixel_would_between_its_four() {
        let (width, height) = (9_u32, 7_u32);
        for (beyond, opaque) in [
            (Beyond::Last, true),
            (Beyond::Again, false),
            (Beyond::Clear, false),
        ] {
            let picture = drawn(width, height, opaque);
            let places = |count: usize, step: f32, length: u32| -> Vec<(f32, Step)> {
                let place = |nth: usize| -1.3 + nth as f32 * step;
                let step = |place: f32| (place, Step::at(place, length, beyond));
                (0..count).map(|nth| step(place(nth))).collect()
            };
            let across = places(17, 0.63, width);
            let down = places(13, 0.71, height);
            let steps = |places: &[(f32, Step)]| places.iter().map(|place| place.1).collect();
            let scaled = Scaled::new(
                Texels::Picture(&picture),
                width,
                steps(&across),
                steps(&down),
            );
            let texel = |step: u32, row: u32| match (step, row) {
                (CLEAR, _) | (_, CLEAR) => [0.0; 4],
                _ => premultiplied(picture.pixel(step, row)).map(f32::from),
            };
            let mut room = Room::default();
            for (nth, (_, row)) in down.iter().enumerate() {
                let pixels = scaled.row(nth, 2..15, &mut room);
                assert_eq!(pixels.len(), 13);
                for (pixel, (_, column)) in pixels.iter().zip(&across[2..15]) {
                    let (right, below) = (f32::from(column.on) / 256.0, f32::from(row.on) / 256.0);
                    for channel in 0..4 {
                        let of = |column: u32, row: u32| texel(column, row)[channel];
                        let above = of(column.near, row.near) * (1.0 - right)
                            + of(column.far, row.near) * right;
                        let under = of(column.near, row.far) * (1.0 - right)
                            + of(column.far, row.far) * right;
                        let expected = above * (1.0 - below) + under * below;
                        let off = (f32::from(pixel[channel]) - expected).abs();
                        assert!(off <= 0.51, "{pixel:?} for {expected}");
                    }
                }
            }
        }
    }

    #[test]
    fn what_is_drawn_at_its_own_size_is_copied() {
        let picture = drawn(4, 3, true);
        let steps = |range: Range<u32>| {
            let step = |at: u32| Step::at(at as f32, 4, Beyond::Last);
            range.map(step).collect::<Vec<_>>()
        };
        let scaled = Scaled::new(Texels::Picture(&picture), 4, steps(1..4), steps(0..3));
        assert!(scaled.even);
        let mut room = Room::default();
        let row = scaled.row(2, 1..3, &mut room);
        assert_eq!(
            row,
            [picture.pixel(2, 2), picture.pixel(3, 2)].map(premultiplied)
        );
        // also where its last column is the last of the picture, and it stands between two rows
        let clear = |place: f32| Step::at(place, 3, Beyond::Clear);
        let pixels: Vec<_> = picture.pixels.iter().copied().map(premultiplied).collect();
        let scaled = Scaled::new(
            Texels::Premultiplied(&pixels),
            4,
            (0..4_u8)
                .map(|at| Step::at(at.into(), 4, Beyond::Clear))
                .collect(),
            vec![clear(1.0), clear(2.5)],
        );
        assert!(scaled.even);
        let mut room = Room::default();
        assert_eq!(scaled.row(0, 0..4, &mut room), &pixels[4..8]);
        let half = scaled.row(1, 0..4, &mut room)[3];
        assert!((half[0].abs_diff(pixels[11][0] / 2)) <= 1, "{half:?}");
    }
}
