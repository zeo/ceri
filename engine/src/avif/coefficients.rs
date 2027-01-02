// the coefficients of a transform as a tile holds them: where the last one is, then a level for
// each from there back to the first, then the signs and what large levels lack

use super::blocks::Size;
use super::symbols::{Odds, Symbols};
use super::tables::BASE_CONTEXTS;
use super::transform::{Coefficients, Extent, Kind, Steps, Type};

static MATRICES: &[u8; 15 * 2 * (SQUARE + 512)] = include_bytes!("matrices.bin");
// the lower triangle of a matrix of 32 by 32
const SQUARE: usize = 32 * 33 / 2;

// a place in a transform is its column times this and its row
pub(super) const COLUMN: usize = 64;
const PLACE: usize = COLUMN * 32 - 1;
// levels are summed up in a field with this much above and to the left of the transform
const MARGIN: usize = 4 * COLUMN + 4;

// what of a transform is read
pub(super) struct Transform {
    pub(super) size: Size,
    // the number of its plane's kind
    pub(super) chroma: usize,
    pub(super) kinds: Type,
    pub(super) sign_context: usize,
    // what the first and the other coefficients are multiplied by, and the level of the matrix
    // that adjusts this
    pub(super) steps: [u32; 2],
    pub(super) matrix: Option<usize>,
    pub(super) depth: u32,
}

impl Transform {
    // the number its size has where odds depend on it
    pub(super) fn size_context((wide, high): Size) -> usize {
        (wide + high).div_ceil(2)
    }
}

// what was read: where it is, the sum of its levels and the sign of the first, 1 for minus and
// 2 for plus
pub(super) struct Nonzero {
    pub(super) extent: Extent,
    pub(super) levels: u32,
    pub(super) sign: u8,
}

pub(super) struct Scratch {
    // those of the transform that was read last, which has to leave zeros
    pub(super) coefficients: Coefficients,
    pub(super) steps: Steps,
    // for each place what the levels that come before it in the reading and near it in the
    // transform sum up to, in the low byte with each of them 3 at most and in the high one 15
    near: [u16; 4096],
    found: [(u16, u16); 1024],
}

impl Default for Scratch {
    fn default() -> Self {
        Self {
            coefficients: [0; _],
            steps: Steps::default(),
            near: [0; _],
            found: [(0, 0); _],
        }
    }
}

// the order coefficients come in for each width and height, which are base 2 logarithms in 4s:
// diagonals from the corner on, those of a wide transform run up to the right, those of a tall
// one down to the left, and those of a square one take turns. above its place each has the first
// of the contexts of its level
struct Scans {
    places: [u16; 7440],
    starts: [[usize; 5]; 5],
}

static SCANS: Scans = Scans::new();

impl Scans {
    const fn new() -> Self {
        let mut scans = Self {
            places: [0; _],
            starts: [[0; 5]; 5],
        };
        let mut filled = 0;
        let mut size = 0_usize;
        while size < 25 {
            let (wide, high) = (size / 5, size % 5);
            size += 1;
            if wide.abs_diff(high) > 2 {
                continue;
            }
            scans.starts[wide][high] = filled;
            let shape = if wide == high {
                0
            } else {
                1 + (wide > high) as usize
            };
            // the rest of a longer side has no coefficients
            let width = if wide == 4 { 32 } else { 4 << wide };
            let height = if high == 4 { 32 } else { 4 << high };
            let mut diagonal = 0;
            while diagonal < width + height - 1 {
                let down = width < height || width == height && diagonal % 2 == 1;
                let mut step = 0;
                while step <= diagonal {
                    let (row, column) = if down {
                        (step, diagonal - step)
                    } else {
                        (diagonal - step, step)
                    };
                    step += 1;
                    if row < height && column < width {
                        let near = (
                            if row < 4 { row } else { 4 },
                            if column < 4 { column } else { 4 },
                        );
                        let context = BASE_CONTEXTS[shape][near.0][near.1] as usize;
                        scans.places[filled] = ((context << 11) | (column * COLUMN) | row) as u16;
                        filled += 1;
                    }
                }
                diagonal += 1;
            }
        }
        scans
    }
}

// both directions are transformed or none is, only the rows are, or only the columns
const BOTH: u8 = 0;
const ACROSS: u8 = 1;
const DOWN: u8 = 2;

// none where a level is longer than any can be
pub(super) fn read(
    symbols: &mut Symbols,
    odds: &mut Odds,
    scratch: &mut Scratch,
    transform: &Transform,
) -> Option<Nonzero> {
    let class = match (transform.kinds.down, transform.kinds.across) {
        (Kind::Identity, Kind::Identity) => BOTH,
        (Kind::Identity, _) => ACROSS,
        (_, Kind::Identity) => DOWN,
        _ => BOTH,
    };
    let (wide, high) = (transform.size.0.min(3), transform.size.1.min(3));
    let chroma = transform.chroma;
    let flat = usize::from(class != BOTH);
    let number = match wide + high {
        0 => symbols.symbol(&mut odds.end_16[chroma][flat]),
        1 => symbols.symbol(&mut odds.end_32[chroma][flat]),
        2 => symbols.symbol(&mut odds.end_64[chroma][flat]),
        3 => symbols.symbol(&mut odds.end_128[chroma][flat]),
        4 => symbols.symbol(&mut odds.end_256[chroma][flat]),
        5 => symbols.symbol(&mut odds.end_512[chroma]),
        _ => symbols.symbol(&mut odds.end_1024[chroma]),
    };
    let mut end = number + 1;
    if number > 1 {
        let context = Transform::size_context(transform.size);
        let extra = number - 1;
        let upper = symbols.flag(&mut odds.end_extra[context][chroma][number - 2]);
        let lower = symbols.bits(extra as u32 - 1) as usize;
        end = (1 << extra) + 1 + (usize::from(upper) << (extra - 1)) + lower;
    }
    if end > 1 {
        let columns = scratch.near[MARGIN..]
            .as_chunks_mut::<COLUMN>()
            .0
            .iter_mut()
            .take(4 << wide);
        match high {
            0 => columns.for_each(|column| column[..4].fill(0)),
            1 => columns.for_each(|column| column[..8].fill(0)),
            2 => columns.for_each(|column| column[..16].fill(0)),
            _ => columns.for_each(|column| column[..32].fill(0)),
        }
    }
    let count = match class {
        BOTH => read_levels::<BOTH>(symbols, odds, scratch, transform, end),
        ACROSS => read_levels::<ACROSS>(symbols, odds, scratch, transform, end),
        _ => read_levels::<DOWN>(symbols, odds, scratch, transform, end),
    };
    finish(symbols, odds, scratch, transform, count)
}

// finds the places and levels of all that are not zero, the last ones first, and returns how
// many there are
#[inline(always)]
fn read_levels<const CLASS: u8>(
    symbols: &mut Symbols,
    odds: &mut Odds,
    scratch: &mut Scratch,
    transform: &Transform,
    end: usize,
) -> usize {
    let (wide, high) = (transform.size.0.min(3), transform.size.1.min(3));
    let context = Transform::size_context(transform.size);
    let chroma = transform.chroma;
    let ends = &mut odds.base_end[context][chroma];
    let base = &mut odds.base[context][chroma];
    let ranges = &mut odds.range[context.min(3)][chroma];
    let scan = SCANS.starts[transform.size.0][transform.size.1];
    let scan = &SCANS.places[scan..][..16 << (wide + high)];
    let Scratch { near, found, .. } = scratch;
    let mut count = 0;
    // where a coefficient is and the first of its contexts
    let place_of = |number: usize| match CLASS {
        BOTH => {
            let entry = usize::from(scan[number]);
            (entry & PLACE, entry >> 11)
        }
        ACROSS => {
            let (row, column) = (number % (4 << high), number >> (high + 2));
            (column * COLUMN + row, 26 + 5 * column.min(2))
        }
        _ => {
            let (row, column) = (number >> (wide + 2), number % (4 << wide));
            (column * COLUMN + row, 26 + 5 * row.min(2))
        }
    };
    for number in (0..end).rev() {
        let (place, first) = place_of(number);
        // nothing comes before the last one
        let last = number + 1 == end;
        let sums = if last {
            0
        } else {
            usize::from(near[(place + MARGIN) % 4096])
        };
        let mut level = if last {
            let whole = 16 << (wide + high);
            let context = match number {
                0 => 0,
                _ if number <= whole / 8 => 1,
                _ if number <= whole / 4 => 2,
                _ => 3,
            };
            symbols.symbol(&mut ends[context]) + 1
        } else {
            let context = if CLASS == BOTH && number == 0 {
                0
            } else {
                first + ((sums % 256 + 1) >> 1).min(4)
            };
            symbols.symbol(&mut base[context])
        };
        if level == 0 {
            continue;
        }
        if level == 3 {
            let (row, column) = (place % COLUMN, place / COLUMN);
            let close = match CLASS {
                BOTH => row < 2 && column < 2,
                ACROSS => column == 0,
                _ => row == 0,
            };
            let context = ((sums / 256 + 1) >> 1).min(6)
                + match place {
                    0 => 0,
                    _ if close => 7,
                    _ => 14,
                };
            for _ in 0..4 {
                let more = symbols.symbol(&mut ranges[context]);
                level += more;
                if more < 3 {
                    break;
                }
            }
        }
        found[count % 1024] = (place as u16, level as u16);
        count += 1;
        // those that depend on this one are above it and to its left, maybe in the margin, which
        // nobody reads
        const BACK: usize = 4 * COLUMN + 1;
        let small = level.min(3) as u16;
        let share = small | (level as u16) << 8;
        let Some(before) = near[place + MARGIN + 1 - BACK..].first_chunk_mut::<BACK>() else {
            break;
        };
        let mut tell = |columns: usize, rows: usize, share: u16| {
            let sums = &mut before[BACK - 1 - columns * COLUMN - rows];
            *sums = sums.wrapping_add(share);
        };
        tell(0, 1, share);
        tell(1, 0, share);
        match CLASS {
            BOTH => {
                tell(1, 1, share);
                tell(0, 2, small);
                tell(2, 0, small);
            }
            ACROSS => {
                tell(2, 0, share);
                tell(3, 0, small);
                tell(4, 0, small);
            }
            _ => {
                tell(0, 2, share);
                tell(0, 3, small);
                tell(0, 4, small);
            }
        }
    }
    count
}

#[inline(always)]
fn finish(
    symbols: &mut Symbols,
    odds: &mut Odds,
    scratch: &mut Scratch,
    transform: &Transform,
    count: usize,
) -> Option<Nonzero> {
    let area = transform.size.0 + transform.size.1;
    let shift = u32::from(area > 4) + u32::from(area > 6);
    let largest = (1 << (transform.depth + 7)) - 1;
    let (mut levels, mut sign, mut reached, mut total) = (0, 0, 0, 0);
    for &(place, level) in scratch.found[..count].iter().rev() {
        let (place, mut level) = (usize::from(place), u32::from(level));
        let negative = if place == 0 {
            let negative =
                symbols.flag(&mut odds.dc_sign[transform.chroma][transform.sign_context]);
            sign = if negative { 1 } else { 2 };
            negative
        } else {
            symbols.bit()
        };
        if level > 14 {
            let mut length = 0;
            while !symbols.bit() {
                length += 1;
                if length == 20 {
                    return None;
                }
            }
            level = (1 << length) + symbols.bits(length) + 14;
        }
        levels += level;
        reached |= place;
        let mut step = transform.steps[usize::from(place > 0)];
        if let Some(matrix) = transform.matrix {
            step = (step * weight(matrix, transform, place % COLUMN, place / COLUMN) + 16) >> 5;
        }
        let size = (level.wrapping_mul(step) & 0xff_ffff) as i32 >> shift;
        let value = if negative {
            -size.min(largest + 1)
        } else {
            size.min(largest)
        };
        scratch.coefficients[place] = value;
        total += value.unsigned_abs();
    }
    // the bits of all places together can stand for one further on, which does no harm
    let extent = Extent {
        rows: reached % COLUMN + 1,
        columns: reached / COLUMN + 1,
        total,
    };
    Some(Nonzero {
        extent,
        levels,
        sign,
    })
}

// what a matrix holds for a coefficient, in 32nds; smaller transforms take every second, fourth
// or eighth row and column of the largest of their shape
fn weight(level: usize, transform: &Transform, row: usize, column: usize) -> u32 {
    let (wide, high) = (transform.size.0.min(3), transform.size.1.min(3));
    let matrix = &MATRICES[(level * 2 + transform.chroma) * (SQUARE + 512)..];
    let pick = |place: usize, steps: usize| (place << steps) + ((1 << steps) - 1) / 2;
    if wide == high {
        let (row, column) = (pick(row, 3 - wide), pick(column, 3 - wide));
        let (long, short) = (row.max(column), row.min(column));
        return u32::from(matrix[long * (long + 1) / 2 + short]);
    }
    let (long, short, place) = if wide > high {
        (wide, high, (column, row))
    } else {
        (high, wide, (row, column))
    };
    let (row, column) = (pick(place.0, 3 - long), pick(place.1, 2 - short));
    u32::from(matrix[SQUARE + row * 16 + column])
}
