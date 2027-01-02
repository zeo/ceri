// the arithmetic decoder of a tile and the distributions it reads with, which move towards what
// the tile holds

use super::lanes::Lanes;
use super::tables::*;

pub(super) struct Symbols<'a> {
    data: &'a [u8],
    // the distance into the range in the top 16 bits and below them the bits to come, all of
    // them turned over, and zeros where none has been put yet
    window: u64,
    range: u32,
    // how many bits below the top 16 have come from the data
    held: i32,
    adapts: bool,
}

impl<'a> Symbols<'a> {
    pub(super) fn new(data: &'a [u8], adapts: bool) -> Self {
        let mut symbols = Self {
            data,
            window: 0,
            range: 1 << 15,
            held: -15,
            adapts,
        };
        symbols.fill();
        symbols
    }

    // past the end of the data there are zeros
    #[cold]
    fn fill(&mut self) {
        let next = self.data.first_chunk().copied().unwrap_or_else(|| {
            let mut next = [0; 8];
            next[..self.data.len()].copy_from_slice(self.data);
            next
        });
        // a part of the last byte can come along, which will be put in the same place again
        self.window |= !u64::from_be_bytes(next) >> (16 + self.held);
        let whole = (48 - self.held) & !7;
        self.data = self.data.get(whole as usize / 8..).unwrap_or_default();
        self.held += whole;
    }

    // narrows the range to the part between two bounds
    #[inline(always)]
    fn narrow(&mut self, low: u32, high: u32) {
        let range = high - low;
        let shift = range.leading_zeros() - 16;
        self.window = (self.window - (u64::from(low) << 48)) << shift;
        self.range = range << shift;
        self.held -= shift as i32;
        if self.held < 0 {
            self.fill();
        }
    }

    // a symbol of a distribution, which has a place for each and one more for their count
    #[inline(always)]
    pub(super) fn symbol<const LENGTH: usize>(&mut self, odds: &mut [u16; LENGTH]) -> usize {
        if (4..=9).contains(&LENGTH) {
            self.symbol_of_few(odds)
        } else {
            self.symbol_of_many(odds)
        }
    }

    #[inline(always)]
    fn symbol_of_many<const LENGTH: usize>(&mut self, odds: &mut [u16; LENGTH]) -> usize {
        let last = LENGTH - 2;
        let place = (self.window >> 48) as u32;
        let scale = self.range >> 8;
        // the parts of the symbols follow each other from the end of the range down
        let (mut low, mut high, mut symbol) = (0, self.range, last);
        for (number, &odd) in odds[..last].iter().enumerate() {
            let left = (32768 - u32::from(odd)) >> 6;
            let bound = ((scale * left) >> 1) + 4 * (last - number) as u32;
            if place >= bound {
                (low, symbol) = (bound, number);
                break;
            }
            high = bound;
        }
        self.narrow(low, high);
        if self.adapts {
            let count = odds[LENGTH - 1];
            let rate = 3 + (LENGTH as u32 - 1).ilog2().min(2) + u32::from(count >> 4);
            for (number, odd) in odds[..last].iter_mut().enumerate() {
                *odd = if number < symbol {
                    *odd - (*odd >> rate)
                } else {
                    *odd + ((32768 - *odd) >> rate)
                };
            }
            odds[LENGTH - 1] = count + u16::from(count < 32);
        }
        symbol
    }

    // the same with all parts looked at together
    #[inline(always)]
    fn symbol_of_few<const LENGTH: usize>(&mut self, odds: &mut [u16; LENGTH]) -> usize {
        let last = LENGTH - 2;
        let all = |value: u16| Lanes([value; 8]);
        let mut own = Lanes::<u16>::ZERO;
        own.0[..=last].copy_from_slice(&odds[..=last]);
        let left = all(32768).minus(own);
        let mut least = Lanes::<u16>::ZERO;
        for (number, least) in least.0[..last].iter_mut().enumerate() {
            *least = 4 * (last - number) as u16;
        }
        // twice as much of these times twice as much of the scale is over the 16 bits that fall
        // away what it has to be
        let whole = left.and(all(!63));
        let scale = all((self.range as u16) & 0xff00);
        let bounds = whole.plus(whole).times(scale).plus(least);
        let past = bounds
            .over(all((self.window >> 48) as u16))
            .same(Lanes::<u16>::ZERO);
        let symbol = past.first_full();
        let high = if symbol == 0 {
            self.range
        } else {
            u32::from(bounds.0[symbol - 1])
        };
        self.narrow(u32::from(bounds.0[symbol]), high);
        if self.adapts {
            let count = odds[LENGTH - 1];
            let rate = 3 + (LENGTH as u32 - 1).ilog2().min(2) + u32::from(count >> 4);
            let change = past.and(left).or(past.lacks(own)).down(rate);
            let moved = own.plus(past.and(change)).minus(past.lacks(change));
            odds[..=last].copy_from_slice(&moved.0[..=last]);
            odds[LENGTH - 1] = count + u16::from(count < 32);
        }
        symbol
    }

    #[inline(always)]
    pub(super) fn flag(&mut self, odds: &mut [u16; 3]) -> bool {
        self.symbol(odds) == 1
    }

    // one of two parts of the range, given the odds of the first
    pub(super) fn either(&mut self, odd: u32) -> bool {
        let place = (self.window >> 48) as u32;
        let bound = (((self.range >> 8) * ((32768 - odd) >> 6)) >> 1) + 4;
        if place < bound {
            self.narrow(0, bound);
            true
        } else {
            self.narrow(bound, self.range);
            false
        }
    }

    #[inline(always)]
    pub(super) fn bit(&mut self) -> bool {
        let bound = ((self.range >> 8) << 7) + 4;
        let first = ((self.window >> 48) as u32) < bound;
        let (low, high) = if first {
            (0, bound)
        } else {
            (bound, self.range)
        };
        self.narrow(low, high);
        first
    }

    pub(super) fn bits(&mut self, count: u32) -> u32 {
        (0..count).fold(0, |value, _| value << 1 | u32::from(self.bit()))
    }

    // a number below the limit, the smaller ones of which take a bit less
    pub(super) fn below(&mut self, limit: u32) -> u32 {
        let width = limit.ilog2() + 1;
        let short = (1 << width) - limit;
        let value = self.bits(width - 1);
        if value < short {
            return value;
        }
        (value << 1) - short + u32::from(self.bit())
    }

    // a number from low to high, coded by its distance from the last one
    pub(super) fn near(&mut self, low: i32, high: i32, shortest: u32, last: i32) -> i32 {
        let count = (high - low + 1) as u32;
        let last = (last - low) as u32;
        let (mut first, mut width) = (0, shortest);
        let distance = loop {
            if count <= first + (3 << width) {
                break first + self.below(count - first);
            }
            if !self.bit() {
                break first + self.bits(width);
            }
            // the second step is as long as the first
            let length = 1 << width;
            width += u32::from(first > 0);
            first += length;
        };
        let around = |middle: u32| {
            if distance > 2 * middle {
                distance
            } else if distance & 1 == 1 {
                middle - distance.div_ceil(2)
            } else {
                middle + distance / 2
            }
        };
        let value = if 2 * last <= count {
            around(last)
        } else {
            count - 1 - around(count - 1 - last)
        };
        low + value as i32
    }
}

// where two are kept of something, they are for luma and chroma, or for rows and columns
pub(super) struct Odds {
    pub(super) skip: [[u16; 3]; 3],
    pub(super) segment: [[u16; 9]; 3],
    pub(super) quantizer: [u16; 5],
    // the one for all levels and then those for each of the four
    pub(super) filter_levels: [[u16; 5]; 5],
    pub(super) partition_8: [[u16; 5]; 4],
    pub(super) partitions: [[[u16; 11]; 4]; 3],
    pub(super) partition_128: [[u16; 9]; 4],
    pub(super) y_mode: [[[u16; 14]; 5]; 5],
    pub(super) uv_mode: [[u16; 14]; 13],
    pub(super) uv_mode_cfl: [[u16; 15]; 13],
    pub(super) angle: [[u16; 8]; 8],
    pub(super) cfl_signs: [u16; 9],
    pub(super) cfl_alpha: [[u16; 17]; 6],
    pub(super) filter_intra: [[u16; 3]; 22],
    pub(super) filter_intra_mode: [u16; 6],
    pub(super) has_palette: [[[u16; 3]; 3]; 7],
    pub(super) has_chroma_palette: [[u16; 3]; 2],
    pub(super) palette_sizes: [[[u16; 8]; 7]; 2],
    pub(super) palette_2: [[[u16; 3]; 5]; 2],
    pub(super) palette_3: [[[u16; 4]; 5]; 2],
    pub(super) palette_4: [[[u16; 5]; 5]; 2],
    pub(super) palette_5: [[[u16; 6]; 5]; 2],
    pub(super) palette_6: [[[u16; 7]; 5]; 2],
    pub(super) palette_7: [[[u16; 8]; 5]; 2],
    pub(super) palette_8: [[[u16; 9]; 5]; 2],
    pub(super) copies_block: [u16; 3],
    pub(super) vector_joint: [u16; 5],
    pub(super) vector_class: [[u16; 12]; 2],
    pub(super) vector_short: [[u16; 3]; 2],
    pub(super) vector_bits: [[[u16; 3]; 10]; 2],
    pub(super) vector_sign: [[u16; 3]; 2],
    pub(super) depth_8: [[u16; 3]; 3],
    pub(super) depths: [[[u16; 4]; 3]; 3],
    pub(super) splits: [[u16; 3]; 21],
    pub(super) intra_type_7: [[[u16; 8]; 13]; 2],
    pub(super) intra_type_5: [[[u16; 6]; 13]; 3],
    pub(super) inter_type_16: [[u16; 17]; 2],
    pub(super) inter_type_12: [u16; 13],
    pub(super) inter_type_2: [[u16; 3]; 4],
    pub(super) uses_wiener: [u16; 3],
    pub(super) uses_guided: [u16; 3],
    pub(super) restoration: [u16; 4],
    pub(super) all_zero: [[[u16; 3]; 13]; 5],
    pub(super) end_16: [[[u16; 6]; 2]; 2],
    pub(super) end_32: [[[u16; 7]; 2]; 2],
    pub(super) end_64: [[[u16; 8]; 2]; 2],
    pub(super) end_128: [[[u16; 9]; 2]; 2],
    pub(super) end_256: [[[u16; 10]; 2]; 2],
    pub(super) end_512: [[u16; 11]; 2],
    pub(super) end_1024: [[u16; 12]; 2],
    pub(super) end_extra: [[[[u16; 3]; 9]; 2]; 5],
    pub(super) dc_sign: [[[u16; 3]; 3]; 2],
    pub(super) base_end: [[[[u16; 4]; 4]; 2]; 5],
    pub(super) base: [[[[u16; 5]; 42]; 2]; 5],
    pub(super) range: [[[[u16; 5]; 21]; 2]; 5],
}

impl Odds {
    pub(super) fn new(quantizer: i32) -> Box<Self> {
        let coarse = match quantizer {
            ..=20 => 0,
            21..=60 => 1,
            61..=120 => 2,
            _ => 3,
        };
        Box::new(Self {
            skip: SKIP,
            segment: SEGMENT_ID,
            quantizer: DELTA_Q,
            filter_levels: [DELTA_LF; 5],
            partition_8: PARTITION_8,
            partitions: [PARTITION_16, PARTITION_32, PARTITION_64],
            partition_128: PARTITION_128,
            y_mode: Y_MODE,
            uv_mode: UV_MODE,
            uv_mode_cfl: UV_MODE_CFL,
            angle: ANGLE_DELTA,
            cfl_signs: CFL_SIGN,
            cfl_alpha: CFL_ALPHA,
            filter_intra: FILTER_INTRA,
            filter_intra_mode: FILTER_INTRA_MODE,
            has_palette: PALETTE_Y_MODE,
            has_chroma_palette: PALETTE_UV_MODE,
            palette_sizes: [PALETTE_Y_SIZE, PALETTE_UV_SIZE],
            palette_2: [PALETTE_2_Y, PALETTE_2_UV],
            palette_3: [PALETTE_3_Y, PALETTE_3_UV],
            palette_4: [PALETTE_4_Y, PALETTE_4_UV],
            palette_5: [PALETTE_5_Y, PALETTE_5_UV],
            palette_6: [PALETTE_6_Y, PALETTE_6_UV],
            palette_7: [PALETTE_7_Y, PALETTE_7_UV],
            palette_8: [PALETTE_8_Y, PALETTE_8_UV],
            copies_block: INTRABC,
            vector_joint: MV_JOINT,
            vector_class: MV_CLASS,
            vector_short: [MV_CLASS0_BIT; 2],
            vector_bits: [MV_BIT; 2],
            vector_sign: [MV_SIGN; 2],
            depth_8: TX_DEPTH_8,
            depths: [TX_DEPTH_16, TX_DEPTH_32, TX_DEPTH_64],
            splits: TX_SPLIT,
            intra_type_7: INTRA_TX_1,
            intra_type_5: INTRA_TX_2,
            inter_type_16: INTER_TX_1,
            inter_type_12: INTER_TX_2,
            inter_type_2: INTER_TX_3,
            uses_wiener: USE_WIENER,
            uses_guided: USE_SGRPROJ,
            restoration: RESTORATION_TYPE,
            all_zero: ALL_ZERO[coarse],
            end_16: EOB_16[coarse],
            end_32: EOB_32[coarse],
            end_64: EOB_64[coarse],
            end_128: EOB_128[coarse],
            end_256: EOB_256[coarse],
            end_512: EOB_512[coarse],
            end_1024: EOB_1024[coarse],
            end_extra: EOB_EXTRA[coarse],
            dc_sign: DC_SIGN[coarse],
            base_end: BASE_EOB[coarse],
            base: BASE[coarse],
            range: RANGE[coarse],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_both_ways<const LENGTH: usize>(random: &mut impl FnMut() -> u64) {
        let data: Vec<u8> = (0..300).flat_map(|_| random().to_be_bytes()).collect();
        let mut odds = [[0; LENGTH]; 4];
        for odds in &mut odds {
            let mut rising: Vec<u16> = (2..LENGTH).map(|_| 1 + (random() % 32767) as u16).collect();
            rising.sort_unstable();
            odds[..LENGTH - 2].copy_from_slice(&rising);
            odds[LENGTH - 2] = 32768;
        }
        let mut other_odds = odds;
        let [mut symbols, mut others] = [(); 2].map(|()| Symbols::new(&data, true));
        for step in 0..3000 {
            let number = step * 7 % 4;
            let symbol = symbols.symbol_of_few(&mut odds[number]);
            assert_eq!(symbol, others.symbol_of_many(&mut other_odds[number]));
            assert_eq!(odds[number], other_odds[number]);
            assert_eq!(symbols.window >> 48, others.window >> 48);
        }
    }

    #[test]
    fn few_symbols_are_found_together_as_they_are_one_by_one() {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20 {
            read_both_ways::<4>(&mut random);
            read_both_ways::<5>(&mut random);
            read_both_ways::<8>(&mut random);
            read_both_ways::<9>(&mut random);
        }
    }
}
