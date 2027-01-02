// rows of premultiplied pixels laid over others. every x86_64 processor has the wide
// instructions used for four at once

use crate::css::BlendMode;
use crate::mix::mix_row;

type Four = [u8; 16];

const ALPHAS: u128 = 0xFF00_0000_FF00_0000_FF00_0000_FF00_0000;

// factor is how much of the row shows, in 256ths
pub(crate) fn lay_over(target: &mut [[u8; 4]], source: &[[u8; 4]], factor: u32) {
    let (targets, target_rest) = target.as_flattened_mut().as_chunks_mut::<16>();
    let (sources, source_rest) = source.as_flattened().as_chunks::<16>();
    for (target, source) in targets.iter_mut().zip(sources) {
        let seen = u128::from_le_bytes(*source);
        if seen == 0 {
            continue;
        }
        if factor == 256 && seen & ALPHAS == ALPHAS {
            *target = *source;
            continue;
        }
        lay_four(target, source, factor);
    }
    let rest = target_rest.as_chunks_mut::<4>().0;
    for (target, source) in rest.iter_mut().zip(source_rest.as_chunks::<4>().0) {
        lay_one(target, *source, factor);
    }
}

#[inline(always)]
pub(crate) fn lay_one(target: &mut [u8; 4], source: [u8; 4], factor: u32) {
    let faded = source.map(|channel| (u32::from(channel) * factor) >> 8);
    let inverse = 255 - faded[3];
    for (channel, faded) in target.iter_mut().zip(faded) {
        let product = u32::from(*channel) * inverse;
        *channel = (faded + ((product + 1 + (product >> 8)) >> 8)).min(255) as u8;
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn lay_four(target: &mut Four, source: &Four, factor: u32) {
    use std::arch::x86_64::*;
    // both are 16 bytes, and neither load nor store needs them aligned
    unsafe {
        let factor = _mm_set1_epi16(factor as i16);
        let half = |target: __m128i, source: __m128i| {
            let faded = _mm_srli_epi16::<8>(_mm_mullo_epi16(source, factor));
            let alpha = _mm_shufflehi_epi16::<0xFF>(_mm_shufflelo_epi16::<0xFF>(faded));
            let product = _mm_mullo_epi16(target, _mm_sub_epi16(_mm_set1_epi16(255), alpha));
            let carried = _mm_add_epi16(_mm_set1_epi16(1), _mm_srli_epi16::<8>(product));
            _mm_add_epi16(faded, _mm_srli_epi16::<8>(_mm_add_epi16(product, carried)))
        };
        let zero = _mm_setzero_si128();
        let below = _mm_loadu_si128(target.as_ptr().cast());
        let above = _mm_loadu_si128(source.as_ptr().cast());
        let low = half(
            _mm_unpacklo_epi8(below, zero),
            _mm_unpacklo_epi8(above, zero),
        );
        let high = half(
            _mm_unpackhi_epi8(below, zero),
            _mm_unpackhi_epi8(above, zero),
        );
        _mm_storeu_si128(target.as_mut_ptr().cast(), _mm_packus_epi16(low, high));
    }
}

#[cfg(not(target_arch = "x86_64"))]
#[inline(always)]
fn lay_four(target: &mut Four, source: &Four, factor: u32) {
    let pixels = target.as_chunks_mut::<4>().0.iter_mut();
    for (target, source) in pixels.zip(source.as_chunks::<4>().0) {
        lay_one(target, *source, factor);
    }
}

// the same by a blend mode, where that much of the row shows
pub(crate) fn lay_row(target: &mut [[u8; 4]], source: &[[u8; 4]], opacity: f32, mode: BlendMode) {
    if mode == BlendMode::Normal {
        lay_over(target, source, (opacity * 256.0).round() as u32);
    } else {
        mix_row(target, source, (None, opacity), mode);
    }
}

// the same where each pixel shows by a share of its own
pub(crate) fn lay_shares(
    target: &mut [[u8; 4]],
    source: &[[u8; 4]],
    (shares, opacity): (&[f32], f32),
    mode: BlendMode,
) {
    if mode != BlendMode::Normal {
        return mix_row(target, source, (Some(shares), opacity), mode);
    }
    let whole = (opacity * 256.0).round();
    let factor = |share: f32| (whole * share + 0.5) as u16;
    // a mask that fades from one row to the next lets all of a row through alike
    let first = shares.first().copied().unwrap_or_default();
    let alike = |some: &[f32]| some.iter().fold(true, |all, share| all & (*share == first));
    if shares.chunks(64).all(alike) {
        return lay_over(target, source, factor(first).into());
    }
    let (targets, target_rest) = target.as_flattened_mut().as_chunks_mut::<16>();
    let (sources, source_rest) = source.as_flattened().as_chunks::<16>();
    let (fours, rest) = shares.as_chunks::<4>();
    for ((target, source), [a, b, c, d]) in targets.iter_mut().zip(sources).zip(fours) {
        if u128::from_le_bytes(*source) != 0 {
            let factors = [factor(*a), factor(*b), factor(*c), factor(*d)];
            lay_four_by(target, source, factors);
        }
    }
    let pixels = target_rest.as_chunks_mut::<4>().0.iter_mut();
    for ((target, source), share) in pixels.zip(source_rest.as_chunks::<4>().0).zip(rest) {
        lay_one(target, *source, factor(*share).into());
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn lay_four_by(target: &mut Four, source: &Four, factors: [u16; 4]) {
    use std::arch::x86_64::*;
    // all are 16 bytes, and neither load nor store needs them aligned
    unsafe {
        let half = |target: __m128i, source: __m128i, factors: __m128i| {
            let faded = _mm_srli_epi16::<8>(_mm_mullo_epi16(source, factors));
            let alpha = _mm_shufflehi_epi16::<0xFF>(_mm_shufflelo_epi16::<0xFF>(faded));
            let product = _mm_mullo_epi16(target, _mm_sub_epi16(_mm_set1_epi16(255), alpha));
            let carried = _mm_add_epi16(_mm_set1_epi16(1), _mm_srli_epi16::<8>(product));
            _mm_add_epi16(faded, _mm_srli_epi16::<8>(_mm_add_epi16(product, carried)))
        };
        let zero = _mm_setzero_si128();
        let below = _mm_loadu_si128(target.as_ptr().cast());
        let above = _mm_loadu_si128(source.as_ptr().cast());
        // each of the four for all the channels of its pixel
        let [a, b, c, d] = factors;
        let each = [[a; 4], [b; 4], [c; 4], [d; 4]];
        let each: *const __m128i = each.as_ptr().cast();
        let low = half(
            _mm_unpacklo_epi8(below, zero),
            _mm_unpacklo_epi8(above, zero),
            _mm_loadu_si128(each),
        );
        let high = half(
            _mm_unpackhi_epi8(below, zero),
            _mm_unpackhi_epi8(above, zero),
            _mm_loadu_si128(each.add(1)),
        );
        _mm_storeu_si128(target.as_mut_ptr().cast(), _mm_packus_epi16(low, high));
    }
}

#[cfg(not(target_arch = "x86_64"))]
#[inline(always)]
fn lay_four_by(target: &mut Four, source: &Four, factors: [u16; 4]) {
    let pixels = target.as_chunks_mut::<4>().0.iter_mut();
    for ((target, source), factor) in pixels.zip(source.as_chunks::<4>().0).zip(factors) {
        lay_one(target, *source, factor.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_blend_the_same_whether_four_pixels_go_at_once_or_one() {
        let mut state = 7_u32;
        let mut random = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) as u8
        };
        for round in 0..400 {
            let length = 1 + round % 23;
            let kind = round % 4;
            let source: Vec<[u8; 4]> = (0..length)
                .map(|_| {
                    let alpha = [random(), 0, 255, random() | 128][kind];
                    let premultiplied =
                        |channel: u8| (u32::from(channel) * u32::from(alpha) / 255) as u8;
                    [
                        premultiplied(random()),
                        premultiplied(random()),
                        premultiplied(random()),
                        alpha,
                    ]
                })
                .collect();
            let under: Vec<[u8; 4]> = (0..length)
                .map(|_| [random(), random(), random(), random()])
                .collect();
            for factor in [0, 1, 64, 128, 253, 255, 256] {
                let (mut together, mut apart) = (under.clone(), under.clone());
                lay_over(&mut together, &source, factor);
                for (target, source) in apart.iter_mut().zip(&source) {
                    lay_one(target, *source, factor);
                }
                assert_eq!(together, apart, "{source:?} over {under:?} at {factor}");
            }
        }
    }
}
