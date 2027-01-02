// values that take the same steps side by side, each step written so that the compiler does it
// for all of them at once

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Lanes<Value>(pub(super) [Value; 8]);

impl<Value: Copy> Lanes<Value> {
    #[inline(always)]
    pub(super) fn each(mut self, step: impl Fn(Value) -> Value) -> Self {
        for value in &mut self.0 {
            *value = step(*value);
        }
        self
    }

    #[inline(always)]
    pub(super) fn with(mut self, other: Self, step: impl Fn(Value, Value) -> Value) -> Self {
        for (value, other) in self.0.iter_mut().zip(other.0) {
            *value = step(*value, other);
        }
        self
    }

    // eight of them with their rows as columns
    #[inline(always)]
    pub(super) fn turned(mut rows: [Self; 8]) -> [Self; 8] {
        for _ in 0..3 {
            let before = rows;
            for place in 0..4 {
                [rows[2 * place], rows[2 * place + 1]] = before[place].mixed(before[place + 4]);
            }
        }
        rows
    }

    // the values of both by turns, in the order they have
    #[cfg(not(target_arch = "x86_64"))]
    #[inline(always)]
    fn mixed(self, other: Self) -> [Self; 2] {
        let mut mixed = [self, other];
        for lane in 0..8 {
            let to = &mut mixed[lane / 4].0;
            to[lane % 4 * 2] = self.0[lane];
            to[lane % 4 * 2 + 1] = other.0[lane];
        }
        mixed
    }

    // the same in registers, as the compiler takes the values apart otherwise
    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn mixed(self, other: Self) -> [Self; 2] {
        use std::arch::x86_64::*;
        use std::mem::transmute_copy;
        const { assert!(size_of::<Value>() == 2 || size_of::<Value>() == 4) };
        // safety: the lanes fill one register or two as their values have two or four bytes, and
        // the results hold nothing but these values
        unsafe {
            if size_of::<Value>() == 2 {
                let [a, b]: [__m128i; 2] = [transmute_copy(&self), transmute_copy(&other)];
                transmute_copy(&[_mm_unpacklo_epi16(a, b), _mm_unpackhi_epi16(a, b)])
            } else {
                let [a, b]: [[__m128i; 2]; 2] = [transmute_copy(&self), transmute_copy(&other)];
                transmute_copy(&[
                    _mm_unpacklo_epi32(a[0], b[0]),
                    _mm_unpackhi_epi32(a[0], b[0]),
                    _mm_unpacklo_epi32(a[1], b[1]),
                    _mm_unpackhi_epi32(a[1], b[1]),
                ])
            }
        }
    }
}

// steps for which the compiler is given the instruction, as it takes the values apart when it
// sees what each of them comes from
macro_rules! steps {
    ($($name:ident: $instruction:ident, |$own:ident, $other:ident| $step:expr;)*) => {
        impl Lanes<u16> {
            $(#[inline(always)]
            pub(super) fn $name(self, other: Self) -> Self {
                #[cfg(not(target_arch = "x86_64"))]
                return self.with(other, |$own, $other| $step);
                #[cfg(target_arch = "x86_64")]
                // safety: every processor has this instruction
                unsafe {
                    Self::of(std::arch::x86_64::$instruction(self.register(), other.register()))
                }
            })*
        }
    };
}

steps! {
    plus: _mm_add_epi16, |own, other| own.wrapping_add(other);
    minus: _mm_sub_epi16, |own, other| own.wrapping_sub(other);
    // how much more it is
    over: _mm_subs_epu16, |own, other| own.saturating_sub(other);
    // the upper halves of the products
    times: _mm_mulhi_epu16, |own, other| ((u32::from(own) * u32::from(other)) >> 16) as u16;
    and: _mm_and_si128, |own, other| own & other;
    or: _mm_or_si128, |own, other| own | other;
    // the bits of the other where it has none
    lacks: _mm_andnot_si128, |own, other| !own & other;
    // all bits where both are the same
    same: _mm_cmpeq_epi16, |own, other| if own == other { u16::MAX } else { 0 };
    // of numbers with a sign
    lower: _mm_min_epi16, |own, other| (own as i16).min(other as i16) as u16;
    higher: _mm_max_epi16, |own, other| (own as i16).max(other as i16) as u16;
}

impl Lanes<u16> {
    pub(super) const ZERO: Self = Self([0; 8]);

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn register(self) -> std::arch::x86_64::__m128i {
        // safety: both are 16 bytes that can hold anything
        unsafe { std::mem::transmute(self) }
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn of(register: std::arch::x86_64::__m128i) -> Self {
        // safety: both are 16 bytes that can hold anything
        unsafe { std::mem::transmute(register) }
    }

    #[inline(always)]
    pub(super) fn apart(self, other: Self) -> Self {
        self.over(other).or(other.over(self))
    }

    #[inline(always)]
    pub(super) fn down(self, places: u32) -> Self {
        #[cfg(not(target_arch = "x86_64"))]
        return self.each(|value| value >> places);
        #[cfg(target_arch = "x86_64")]
        // safety: every processor has these instructions
        unsafe {
            use std::arch::x86_64::*;
            Self::of(_mm_srl_epi16(
                self.register(),
                _mm_cvtsi32_si128(places as i32),
            ))
        }
    }

    // the first that has all bits, of which there has to be one
    #[inline(always)]
    pub(super) fn first_full(self) -> usize {
        #[cfg(not(target_arch = "x86_64"))]
        return (self.0.iter())
            .position(|&value| value == u16::MAX)
            .unwrap_or(0);
        #[cfg(target_arch = "x86_64")]
        {
            // safety: every processor has this instruction
            let bits = unsafe { std::arch::x86_64::_mm_movemask_epi8(self.register()) };
            bits.trailing_zeros() as usize / 2 % 8
        }
    }
}
