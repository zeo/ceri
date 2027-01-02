// rows of premultiplied pixels laid over others by a blend mode, eight pixels at a time. the
// math is laid out so that the compiler makes wide instructions of it, which takes that all of
// it is inlined. modes that take only sums and products go by whole numbers, as in skia

use crate::css::BlendMode;

// eight values side by side
#[derive(Clone, Copy)]
struct Lanes([f32; 8]);

macro_rules! lanes_op {
    ($($op:ident $name:ident $assign:tt),*) => {$(
        impl std::ops::$op for Lanes {
            type Output = Self;

            #[inline(always)]
            fn $name(mut self, other: Self) -> Self {
                for lane in 0..8 {
                    self.0[lane] $assign other.0[lane];
                }
                self
            }
        }
    )*};
}
lanes_op!(Add add +=, Sub sub -=, Mul mul *=, Div div /=);

const NONE: Lanes = Lanes([0.0; 8]);
const ALL: Lanes = Lanes([1.0; 8]);

impl Lanes {
    #[inline(always)]
    fn of(value: f32) -> Self {
        Self([value; 8])
    }

    #[inline(always)]
    fn min(mut self, other: Self) -> Self {
        for lane in 0..8 {
            self.0[lane] = if self.0[lane] < other.0[lane] {
                self.0[lane]
            } else {
                other.0[lane]
            };
        }
        self
    }

    #[inline(always)]
    fn max(mut self, other: Self) -> Self {
        for lane in 0..8 {
            self.0[lane] = if self.0[lane] > other.0[lane] {
                self.0[lane]
            } else {
                other.0[lane]
            };
        }
        self
    }

    #[inline(always)]
    fn sqrt(mut self) -> Self {
        for value in &mut self.0 {
            *value = value.sqrt();
        }
        self
    }

    // one value where this is no more than so much, and another where it is
    #[inline(always)]
    fn up_to(mut self, most: f32, then: Self, or: Self) -> Self {
        for lane in 0..8 {
            self.0[lane] = if self.0[lane] <= most {
                then.0[lane]
            } else {
                or.0[lane]
            };
        }
        self
    }
}

// the same channel of eight pixels
#[inline(always)]
fn channel(pixels: &[[u8; 4]; 8], at: usize) -> Lanes {
    let mut lanes = [0.0; 8];
    for lane in 0..8 {
        let pixel = u32::from_le_bytes(pixels[lane]);
        lanes[lane] = ((pixel >> (8 * at)) & 255) as i32 as f32;
    }
    Lanes(lanes)
}

// red, green and blue from 0 to 1, not premultiplied
type Rgb = [Lanes; 3];

// what shows where a backdrop and a source are both opaque
trait Mix {
    fn mix(below: Rgb, above: Rgb) -> Rgb;
}

// by what each of the channels comes to
trait Each {
    fn each(below: Lanes, above: Lanes) -> Lanes;
}

macro_rules! by_channel {
    ($($name:ident |$below:ident, $above:ident| $mix:expr;)*) => {$(
        struct $name;

        impl Mix for $name {
            #[inline(always)]
            fn mix(below: Rgb, above: Rgb) -> Rgb {
                [
                    Self::each(below[0], above[0]),
                    Self::each(below[1], above[1]),
                    Self::each(below[2], above[2]),
                ]
            }
        }

        impl Each for $name {
            #[inline(always)]
            fn each($below: Lanes, $above: Lanes) -> Lanes {
                $mix
            }
        }
    )*};
}

macro_rules! by_color {
    ($($name:ident |$below:ident, $above:ident| $mix:expr;)*) => {$(
        struct $name;

        impl Mix for $name {
            #[inline(always)]
            fn mix($below: Rgb, $above: Rgb) -> Rgb {
                $mix
            }
        }
    )*};
}

by_channel! {
    ColorDodge |below, above| {
        below.up_to(0.0, NONE, (below / (ALL - above).max(Lanes::of(1e-9))).min(ALL))
    };
    ColorBurn |below, above| {
        let dark = ALL - ((ALL - below) / above.max(Lanes::of(1e-9))).min(ALL);
        (NONE - below).up_to(-1.0, ALL, dark)
    };
    SoftLight |below, above| {
        let curve = ((Lanes::of(16.0) * below - Lanes::of(12.0)) * below + Lanes::of(4.0)) * below;
        let curve = below.up_to(0.25, curve, below.sqrt());
        let by = above + above - ALL;
        above.up_to(0.5, below + by * below * (ALL - below), below + by * (curve - below))
    };
}

by_color! {
    Normal |_below, above| above;
    Hue |below, above| {
        with_luminosity(with_saturation(above, saturation(below)), luminosity(below))
    };
    Saturation |below, above| {
        with_luminosity(with_saturation(below, saturation(above)), luminosity(below))
    };
    Color |below, above| with_luminosity(above, luminosity(below));
    Luminosity |below, above| with_luminosity(below, luminosity(above));
}

#[inline(always)]
fn luminosity(color: Rgb) -> Lanes {
    let [red, green, blue] = color;
    Lanes::of(0.3) * red + Lanes::of(0.59) * green + Lanes::of(0.11) * blue
}

#[inline(always)]
fn ends([red, green, blue]: Rgb) -> (Lanes, Lanes) {
    (red.min(green).min(blue), red.max(green).max(blue))
}

// a color moved to that luminosity, and then toward it until each channel can be shown
#[inline(always)]
fn with_luminosity([red, green, blue]: Rgb, aim: Lanes) -> Rgb {
    let by = aim - luminosity([red, green, blue]);
    let [red, green, blue] = [red + by, green + by, blue + by];
    let middle = luminosity([red, green, blue]);
    let (least, most) = ends([red, green, blue]);
    let tiny = Lanes::of(1e-9);
    let lifted = (NONE - least).up_to(0.0, ALL, middle / (middle - least).max(tiny));
    let lowered = most.up_to(1.0, ALL, (ALL - middle) / (most - middle).max(tiny));
    let part = lifted * lowered;
    [
        middle + (red - middle) * part,
        middle + (green - middle) * part,
        middle + (blue - middle) * part,
    ]
}

#[inline(always)]
fn saturation(color: Rgb) -> Lanes {
    let (least, most) = ends(color);
    most - least
}

#[inline(always)]
fn with_saturation([red, green, blue]: Rgb, aim: Lanes) -> Rgb {
    let (least, most) = ends([red, green, blue]);
    let by = aim / (most - least).max(Lanes::of(1e-9));
    [
        (red - least) * by,
        (green - least) * by,
        (blue - least) * by,
    ]
}

// eight premultiplied pixels with others laid over them by shares of their own
#[inline(always)]
fn mix_eight<M: Mix>(onto: &mut [[u8; 4]; 8], from: &[[u8; 4]; 8], shares: Lanes) {
    let (tiny, byte) = (Lanes::of(1e-6), Lanes::of(255.0));
    let alpha = channel(from, 3);
    let whole = ALL / alpha.max(tiny);
    let above = [
        (channel(from, 0) * whole).min(ALL),
        (channel(from, 1) * whole).min(ALL),
        (channel(from, 2) * whole).min(ALL),
    ];
    let over = alpha * shares / byte;
    let alpha = channel(onto, 3);
    let whole = ALL / alpha.max(tiny);
    let below = [
        (channel(onto, 0) * whole).min(ALL),
        (channel(onto, 1) * whole).min(ALL),
        (channel(onto, 2) * whole).min(ALL),
    ];
    let under = alpha / byte;
    let both = M::mix(below, above);
    let (bare, stays) = (over * (ALL - under), under * (ALL - over));
    let shown = over * under;
    store(
        onto,
        [
            (bare * above[0] + shown * both[0] + stays * below[0]) * byte,
            (bare * above[1] + shown * both[1] + stays * below[1]) * byte,
            (bare * above[2] + shown * both[2] + stays * below[2]) * byte,
            (over + stays) * byte,
        ],
    );
}

#[inline(always)]
fn store(pixels: &mut [[u8; 4]; 8], channels: [Lanes; 4]) {
    let mut whole = [0_i32; 8];
    for (at, lanes) in channels.into_iter().enumerate() {
        let lanes = lanes.max(NONE).min(Lanes::of(255.0)) + Lanes::of(0.5);
        for lane in 0..8 {
            // from nothing to what a byte holds
            whole[lane] |= unsafe { lanes.0[lane].to_int_unchecked::<i32>() } << (8 * at);
        }
    }
    for lane in 0..8 {
        pixels[lane] = whole[lane].to_le_bytes();
    }
}

// eight values of sixteen bits, which hold the product of any two parts of 255 and what modes
// add up of them: the channels of two pixels one after the other
#[cfg(target_arch = "x86_64")]
mod eight {
    use std::arch::x86_64::*;

    pub(super) type Eight = __m128i;

    // all of these are in every x86_64 processor
    macro_rules! each {
        ($($name:ident |$one:ident, $other:ident| $does:expr;)*) => {$(
            #[inline(always)]
            pub(super) fn $name($one: Eight, $other: Eight) -> Eight {
                unsafe { $does }
            }
        )*};
    }
    each! {
        add |one, other| _mm_add_epi16(one, other);
        sub |one, other| _mm_sub_epi16(one, other);
        mul |one, other| _mm_mullo_epi16(one, other);
        // by what one has over the other
        min |one, other| _mm_sub_epi16(one, _mm_subs_epu16(one, other));
        max |one, other| _mm_add_epi16(other, _mm_subs_epu16(one, other));
        // all ones where the first is more, for values that leave room for a sign
        more |one, other| _mm_cmpgt_epi16(one, other);
        and |one, other| _mm_and_si128(one, other);
        without |one, other| _mm_andnot_si128(other, one);
    }

    #[inline(always)]
    pub(super) fn of(value: u16) -> Eight {
        unsafe { _mm_set1_epi16(value as i16) }
    }

    #[inline(always)]
    pub(super) fn over_256(value: Eight) -> Eight {
        unsafe { _mm_srli_epi16::<8>(value) }
    }

    // every channel's alpha
    #[inline(always)]
    pub(super) fn alphas(value: Eight) -> Eight {
        unsafe { _mm_shufflehi_epi16::<0xFF>(_mm_shufflelo_epi16::<0xFF>(value)) }
    }

    // both are 16 bytes, and neither load nor store needs them aligned
    #[inline(always)]
    pub(super) fn from_words(words: &[u16; 8]) -> Eight {
        unsafe { _mm_loadu_si128(words.as_ptr().cast()) }
    }

    #[inline(always)]
    pub(super) fn from_bytes(bytes: &[u8; 16]) -> [Eight; 2] {
        unsafe {
            let (bytes, none) = (_mm_loadu_si128(bytes.as_ptr().cast()), _mm_setzero_si128());
            [
                _mm_unpacklo_epi8(bytes, none),
                _mm_unpackhi_epi8(bytes, none),
            ]
        }
    }

    #[inline(always)]
    pub(super) fn to_bytes([low, high]: [Eight; 2], bytes: &mut [u8; 16]) {
        unsafe { _mm_storeu_si128(bytes.as_mut_ptr().cast(), _mm_packus_epi16(low, high)) }
    }
}

#[cfg(not(target_arch = "x86_64"))]
mod eight {
    use std::array::from_fn;

    pub(super) type Eight = [u16; 8];

    macro_rules! each {
        ($($name:ident |$one:ident, $other:ident| $does:expr;)*) => {$(
            #[inline(always)]
            pub(super) fn $name(one: Eight, other: Eight) -> Eight {
                from_fn(|lane| {
                    let ($one, $other) = (one[lane], other[lane]);
                    $does
                })
            }
        )*};
    }
    each! {
        add |one, other| one.wrapping_add(other);
        sub |one, other| one.wrapping_sub(other);
        mul |one, other| one.wrapping_mul(other);
        min |one, other| one.min(other);
        max |one, other| one.max(other);
        more |one, other| if one > other { u16::MAX } else { 0 };
        and |one, other| one & other;
        without |one, other| one & !other;
    }

    pub(super) fn of(value: u16) -> Eight {
        [value; 8]
    }

    pub(super) fn over_256(value: Eight) -> Eight {
        value.map(|value| value >> 8)
    }

    pub(super) fn alphas(value: Eight) -> Eight {
        from_fn(|lane| value[lane | 3])
    }

    pub(super) fn from_words(words: &[u16; 8]) -> Eight {
        *words
    }

    pub(super) fn from_bytes(bytes: &[u8; 16]) -> [Eight; 2] {
        [0, 8].map(|first| from_fn(|lane| u16::from(bytes[first + lane])))
    }

    pub(super) fn to_bytes(values: [Eight; 2], bytes: &mut [u8; 16]) {
        for (byte, value) in bytes.iter_mut().zip(values.as_flattened()) {
            *byte = (*value).min(255) as u8;
        }
    }
}

use eight::{Eight, add, alphas, and, max, min, more, mul, of, sub, without};

// a product of two parts of 255 as such a part, rounded as skia does
#[inline(always)]
fn part(product: Eight) -> Eight {
    eight::over_256(add(product, of(255)))
}

#[inline(always)]
fn rest(part: Eight) -> Eight {
    sub(of(255), part)
}

#[inline(always)]
fn twice(value: Eight) -> Eight {
    add(value, value)
}

// what comes of the channels of a source and of what is beneath it, and of their alphas
trait MixWhole {
    // whether that goes for the alphas as well, which add up as layers do otherwise
    const ALPHAS_TOO: bool = false;

    fn mix(above: Eight, below: Eight, over: Eight, under: Eight) -> Eight;
}

macro_rules! by_whole {
    ($($name:ident |$above:ident, $below:ident, $over:ident, $under:ident| $mix:expr;)*) => {$(
        struct $name;

        impl MixWhole for $name {
            #[inline(always)]
            fn mix($above: Eight, $below: Eight, $over: Eight, $under: Eight) -> Eight {
                $mix
            }
        }
    )*};
}

by_whole! {
    Multiply |above, below, over, under| {
        part(add(beside(above, below, over, under), mul(above, below)))
    };
    Screen |above, below, _over, _under| sub(add(above, below), part(mul(above, below)));
    Overlay |above, below, over, under| {
        hard(above, below, over, under, more(twice(below), under))
    };
    HardLight |above, below, over, under| {
        hard(above, below, over, under, more(twice(above), over))
    };
    Darken |above, below, over, under| {
        sub(add(above, below), part(max(mul(above, under), mul(below, over))))
    };
    Lighten |above, below, over, under| {
        sub(add(above, below), part(min(mul(above, under), mul(below, over))))
    };
    Difference |above, below, over, under| {
        let both = part(min(mul(above, under), mul(below, over)));
        sub(add(above, below), twice(both))
    };
    Exclusion |above, below, _over, _under| {
        sub(add(above, below), twice(part(mul(above, below))))
    };
}

struct PlusLighter;

impl MixWhole for PlusLighter {
    const ALPHAS_TOO: bool = true;

    #[inline(always)]
    fn mix(above: Eight, below: Eight, _over: Eight, _under: Eight) -> Eight {
        add(above, below)
    }
}

// what each shows where the other does not
#[inline(always)]
fn beside(above: Eight, below: Eight, over: Eight, under: Eight) -> Eight {
    add(mul(above, rest(under)), mul(below, rest(over)))
}

// both multiplied or screened, by which of the two halves of its range one of them is in
#[inline(always)]
fn hard(above: Eight, below: Eight, over: Eight, under: Eight, lit: Eight) -> Eight {
    let dark = twice(mul(above, below));
    let light = twice(mul(sub(over, above), sub(under, below)));
    let light = sub(mul(over, under), light);
    let both = add(and(light, lit), without(dark, lit));
    part(add(beside(above, below, over, under), both))
}

// shares as parts of 255
#[inline(always)]
fn factors(shares: [f32; 8]) -> [u16; 8] {
    let mut factors = [0; 8];
    for lane in 0..8 {
        // no share is less than nothing or more than all
        factors[lane] = (shares[lane] * 255.0 + 0.5) as u16;
    }
    factors
}

#[inline(always)]
fn mix_eight_whole<M: MixWhole>(onto: &mut [[u8; 4]; 8], from: &[[u8; 4]; 8], factors: [u16; 8]) {
    const ALPHAS: [u16; 8] = [0, 0, 0, u16::MAX, 0, 0, 0, u16::MAX];
    let fours = onto.as_flattened_mut().as_chunks_mut::<16>().0.iter_mut();
    let sources = from.as_flattened().as_chunks::<16>().0;
    for (nth, (onto, from)) in fours.zip(sources).enumerate() {
        let factors = |at: usize| {
            let (one, other) = (factors[nth * 4 + at], factors[nth * 4 + at + 1]);
            eight::from_words(&[one, one, one, one, other, other, other, other])
        };
        let (above, below) = (eight::from_bytes(from), eight::from_bytes(onto));
        let lay = |above: Eight, below: Eight, factors: Eight| {
            let above = part(mul(above, factors));
            let (over, under) = (alphas(above), alphas(below));
            let mixed = M::mix(above, below, over, under);
            if M::ALPHAS_TOO {
                return mixed;
            }
            let alpha = add(over, part(mul(under, rest(over))));
            let own = eight::from_words(&ALPHAS);
            add(without(mixed, own), and(alpha, own))
        };
        let laid = [
            lay(above[0], below[0], factors(0)),
            lay(above[1], below[1], factors(2)),
        ];
        eight::to_bytes(laid, onto);
    }
}

#[inline(always)]
fn mix(
    target: &mut [[u8; 4]],
    source: &[[u8; 4]],
    (shares, opacity): (Option<&[f32]>, f32),
    mode: BlendMode,
) {
    // a function handed to another would be called for every eight pixels, with plain instructions
    macro_rules! by_eights {
        ($lay:expr, $shares:expr) => {{
            let even = $shares([opacity; 8]);
            for start in (0..target.len()).step_by(8) {
                let end = target.len().min(start + 8);
                let shown = match shares {
                    None => even,
                    Some(shares) => {
                        let mut own = [0.0; 8];
                        for (own, share) in own.iter_mut().zip(&shares[start..end]) {
                            *own = opacity * share;
                        }
                        $shares(own)
                    }
                };
                let (targets, sources) = (&mut target[start..end], &source[start..end]);
                if let (Ok(onto), Ok(from)) = ((&mut *targets).try_into(), sources.try_into()) {
                    $lay(onto, from, shown);
                    continue;
                }
                // the last ones with room for eight
                let (mut onto, mut from) = ([[0; 4]; 8], [[0; 4]; 8]);
                onto[..end - start].copy_from_slice(targets);
                from[..end - start].copy_from_slice(sources);
                $lay(&mut onto, &from, shown);
                targets.copy_from_slice(&onto[..end - start]);
            }
        }};
    }
    match mode {
        BlendMode::Normal => by_eights!(mix_eight::<Normal>, Lanes),
        BlendMode::Multiply => by_eights!(mix_eight_whole::<Multiply>, factors),
        BlendMode::Screen => by_eights!(mix_eight_whole::<Screen>, factors),
        BlendMode::Overlay => by_eights!(mix_eight_whole::<Overlay>, factors),
        BlendMode::Darken => by_eights!(mix_eight_whole::<Darken>, factors),
        BlendMode::Lighten => by_eights!(mix_eight_whole::<Lighten>, factors),
        BlendMode::ColorDodge => by_eights!(mix_eight::<ColorDodge>, Lanes),
        BlendMode::ColorBurn => by_eights!(mix_eight::<ColorBurn>, Lanes),
        BlendMode::HardLight => by_eights!(mix_eight_whole::<HardLight>, factors),
        BlendMode::SoftLight => by_eights!(mix_eight::<SoftLight>, Lanes),
        BlendMode::Difference => by_eights!(mix_eight_whole::<Difference>, factors),
        BlendMode::Exclusion => by_eights!(mix_eight_whole::<Exclusion>, factors),
        BlendMode::Hue => by_eights!(mix_eight::<Hue>, Lanes),
        BlendMode::Saturation => by_eights!(mix_eight::<Saturation>, Lanes),
        BlendMode::Color => by_eights!(mix_eight::<Color>, Lanes),
        BlendMode::Luminosity => by_eights!(mix_eight::<Luminosity>, Lanes),
        BlendMode::PlusLighter => by_eights!(mix_eight_whole::<PlusLighter>, factors),
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn mix_wide(
    target: &mut [[u8; 4]],
    source: &[[u8; 4]],
    shares: (Option<&[f32]>, f32),
    mode: BlendMode,
) {
    mix(target, source, shares, mode);
}

// lays a row over another by a mode, where it shows by that share and by one of each pixel's own
pub(crate) fn mix_row(
    target: &mut [[u8; 4]],
    source: &[[u8; 4]],
    shares: (Option<&[f32]>, f32),
    mode: BlendMode,
) {
    if mode == BlendMode::PlusLighter && shares == (None, 1.0) {
        let channels = target.as_flattened_mut().iter_mut();
        for (channel, more) in channels.zip(source.as_flattened()) {
            *channel = channel.saturating_add(*more);
        }
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // the processor has the instructions it is built with
        return unsafe { mix_wide(target, source, shares, mode) };
    }
    mix(target, source, shares, mode);
}

#[cfg(test)]
mod tests {
    use super::*;

    // rgb(60 180 220) at an opacity of .7 over rgb(200 100 30), as chromium draws it
    #[test]
    fn modes_mix_as_chromium_has_them() {
        let drawn = [
            (BlendMode::Multiply, [93, 79, 27]),
            (BlendMode::Screen, [209, 177, 166]),
            (BlendMode::Overlay, [179, 129, 45]),
            (BlendMode::Darken, [102, 100, 30]),
            (BlendMode::Lighten, [200, 156, 163]),
            (BlendMode::ColorDodge, [239, 208, 162]),
            (BlendMode::ColorBurn, [75, 55, 9]),
            (BlendMode::HardLight, [125, 144, 144]),
            (BlendMode::SoftLight, [184, 117, 58]),
            (BlendMode::Difference, [158, 86, 142]),
            (BlendMode::Exclusion, [176, 126, 146]),
            (BlendMode::Hue, [80, 139, 148]),
            (BlendMode::Saturation, [197, 101, 34]),
            (BlendMode::Color, [84, 138, 145]),
            (BlendMode::Luminosity, [218, 118, 48]),
            (BlendMode::PlusLighter, [242, 226, 184]),
        ];
        for (mode, [red, green, blue]) in drawn {
            for count in [1, 8, 11] {
                let mut target = vec![[200, 100, 30, 255]; count];
                mix_row(
                    &mut target,
                    &vec![[60, 180, 220, 255]; count],
                    (None, 0.7),
                    mode,
                );
                let mut shared = vec![[200, 100, 30, 255]; count];
                let shares = (Some(&vec![0.5; count][..]), 1.4);
                mix(&mut shared, &vec![[60, 180, 220, 255]; count], shares, mode);
                assert_eq!(target, shared, "{mode:?}");
                let near = |pixel: &[u8; 4]| {
                    let sides = pixel.iter().zip([red, green, blue, 255]);
                    sides.map(|(one, other)| one.abs_diff(other)).max() <= Some(2)
                };
                assert!(target.iter().all(near), "{mode:?}: {target:?}");
            }
        }
    }

    #[test]
    fn what_shows_over_nothing_stays_as_it_is() {
        for mode in [BlendMode::Multiply, BlendMode::Hue, BlendMode::PlusLighter] {
            let mut target = [[0; 4]; 3];
            mix_row(&mut target, &[[30, 90, 110, 128]; 3], (None, 1.0), mode);
            assert_eq!(target, [[30, 90, 110, 128]; 3], "{mode:?}");
            mix_row(&mut target, &[[0; 4]; 3], (None, 1.0), mode);
            assert_eq!(target, [[30, 90, 110, 128]; 3], "{mode:?}");
        }
    }
}
