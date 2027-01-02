// the headers of an AV1 bitstream: the units it is made of, the sequence header and the header
// of the intra frame it shows

use super::error;
use crate::image::{ImageError, check_dimensions};

type Read<T> = Result<T, ImageError>;

const LARGEST_RESTORATION_UNIT: usize = 256;

struct Bits<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn bits(&mut self, count: usize) -> Read<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.data.get(self.position / 8);
            let byte = byte.ok_or_else(|| error("a header is cut short"))?;
            value = value << 1 | u32::from(byte >> (7 - self.position % 8) & 1);
            self.position += 1;
        }
        Ok(value)
    }

    fn flag(&mut self) -> Read<bool> {
        Ok(self.bits(1)? == 1)
    }

    fn signed(&mut self, count: usize) -> Read<i32> {
        let value = self.bits(count)? as i32;
        let sign = 1 << (count - 1);
        Ok((value ^ sign) - sign)
    }

    // a number below the limit, the smaller ones of which take a bit less
    fn below(&mut self, limit: usize) -> Read<usize> {
        let width = limit.ilog2() as usize + 1;
        let short = (1 << width) - limit;
        let value = self.bits(width - 1)? as usize;
        if value < short {
            return Ok(value);
        }
        Ok((value << 1) - short + self.bits(1)? as usize)
    }

    // how many more set bits follow, up to a limit
    fn steps(&mut self, limit: usize) -> Read<usize> {
        let mut count = 0;
        while count < limit && self.flag()? {
            count += 1;
        }
        Ok(count)
    }

    fn delta(&mut self) -> Read<i32> {
        if self.flag()? { self.signed(7) } else { Ok(0) }
    }

    // from the next whole byte on
    fn rest(&self) -> &'a [u8] {
        &self.data[self.position.div_ceil(8)..]
    }
}

// what an operating point decodes, a bit for each temporal layer and above them one for each
// spatial one, and whether the decoder model has times for it
struct OperatingPoint {
    layers: u32,
    timed: bool,
}

pub(super) struct Sequence {
    reduced: bool,
    points: Vec<OperatingPoint>,
    // the lengths of the times a decoder model gives each frame, for its removal and, unless
    // frames come at equal intervals, its presentation
    removal_bits: Option<usize>,
    presentation_bits: Option<usize>,
    size_bits: [usize; 2],
    size: [u32; 2],
    frame_id_bits: Option<usize>,
    pub(super) wide_superblocks: bool,
    pub(super) filter_intra: bool,
    pub(super) filter_edges: bool,
    screen_tools: Option<bool>,
    integer_vectors: Option<bool>,
    order_hint_bits: usize,
    superres: bool,
    cdef: bool,
    restoration: bool,
    pub(super) depth: u32,
    pub(super) mono: bool,
    // how far chroma is subsampled across and down, as shifts
    pub(super) subsampling: (usize, usize),
    pub(super) primaries: u16,
    pub(super) transfer: u16,
    pub(super) matrix: u16,
    pub(super) full_range: bool,
    separate_chroma_deltas: bool,
    grain: bool,
}

impl Sequence {
    fn read(bits: &mut Bits) -> Read<Self> {
        let profile = bits.bits(3)?;
        if profile > 2 {
            return Err(error("unknown profile"));
        }
        let _still = bits.flag()?;
        let reduced = bits.flag()?;
        let mut points = Vec::new();
        let (mut removal_bits, mut presentation_bits) = (None, None);
        if reduced {
            let _level = bits.bits(5)?;
            points.push(OperatingPoint {
                layers: 0,
                timed: false,
            });
        } else {
            let mut delay_bits = 0;
            if bits.flag()? {
                let _units = (bits.bits(32)?, bits.bits(32)?);
                let equal_intervals = bits.flag()?;
                if equal_intervals {
                    let mut zeros = 0;
                    while !bits.flag()? {
                        zeros += 1;
                    }
                    if zeros < 32 {
                        bits.bits(zeros)?;
                    }
                }
                if bits.flag()? {
                    delay_bits = bits.bits(5)? as usize + 1;
                    let _units = bits.bits(32)?;
                    removal_bits = Some(bits.bits(5)? as usize + 1);
                    let length = bits.bits(5)? as usize + 1;
                    presentation_bits = (!equal_intervals).then_some(length);
                }
            }
            let delays = bits.flag()?;
            for _ in 0..=bits.bits(5)? {
                let layers = bits.bits(12)?;
                if bits.bits(5)? > 7 {
                    let _tier = bits.flag()?;
                }
                let timed = removal_bits.is_some() && bits.flag()?;
                if timed {
                    bits.bits(delay_bits)?;
                    bits.bits(delay_bits)?;
                    let _low_delay = bits.flag()?;
                }
                if delays && bits.flag()? {
                    bits.bits(4)?;
                }
                points.push(OperatingPoint { layers, timed });
            }
        }
        let size_bits = [bits.bits(4)? as usize + 1, bits.bits(4)? as usize + 1];
        let size = [bits.bits(size_bits[0])? + 1, bits.bits(size_bits[1])? + 1];
        let frame_id_bits = if !reduced && bits.flag()? {
            let difference = bits.bits(4)? as usize + 2;
            Some(difference + bits.bits(3)? as usize + 1)
        } else {
            None
        };
        let wide_superblocks = bits.flag()?;
        let filter_intra = bits.flag()?;
        let filter_edges = bits.flag()?;
        let (mut screen_tools, mut integer_vectors, mut order_hint_bits) = (None, None, 0);
        if !reduced {
            let _inter_tools = bits.bits(4)?;
            let order_hints = bits.flag()?;
            if order_hints {
                bits.bits(2)?;
            }
            if !bits.flag()? {
                screen_tools = Some(bits.flag()?);
            }
            if screen_tools != Some(false) && !bits.flag()? {
                integer_vectors = Some(bits.flag()?);
            }
            if order_hints {
                order_hint_bits = bits.bits(3)? as usize + 1;
            }
        }
        let superres = bits.flag()?;
        let cdef = bits.flag()?;
        let restoration = bits.flag()?;

        let deep = bits.flag()?;
        let depth = match (deep, profile) {
            (false, _) => 8,
            (true, 2) if bits.flag()? => 12,
            _ => 10,
        };
        let mono = profile != 1 && bits.flag()?;
        let (mut primaries, mut transfer, mut matrix) = (2, 2, 2);
        if bits.flag()? {
            primaries = bits.bits(8)? as u16;
            transfer = bits.bits(8)? as u16;
            matrix = bits.bits(8)? as u16;
        }
        let (mut full_range, mut subsampling) = (true, (0, 0));
        let mut separate_chroma_deltas = false;
        if mono {
            full_range = bits.flag()?;
            subsampling = (1, 1);
        } else {
            if (primaries, transfer, matrix) != (1, 13, 0) {
                full_range = bits.flag()?;
                subsampling = match (profile, depth) {
                    (0, _) => (1, 1),
                    (1, _) => (0, 0),
                    (_, 12) => {
                        let across = bits.flag()?;
                        (usize::from(across), usize::from(across && bits.flag()?))
                    }
                    _ => (1, 0),
                };
                if subsampling == (1, 1) {
                    let _sample_position = bits.bits(2)?;
                }
            }
            separate_chroma_deltas = bits.flag()?;
        }
        Ok(Self {
            reduced,
            points,
            removal_bits,
            presentation_bits,
            size_bits,
            size,
            frame_id_bits,
            wide_superblocks,
            filter_intra,
            filter_edges,
            screen_tools,
            integer_vectors,
            order_hint_bits,
            superres,
            cdef,
            restoration,
            depth,
            mono,
            subsampling,
            primaries,
            transfer,
            matrix,
            full_range,
            separate_chroma_deltas,
            grain: bits.flag()?,
        })
    }

    pub(super) fn planes(&self) -> usize {
        if self.mono { 1 } else { 3 }
    }

    // how far a plane is subsampled
    pub(super) fn shifts(&self, plane: usize) -> (usize, usize) {
        if plane == 0 { (0, 0) } else { self.subsampling }
    }
}

// the features a segment may change, by their number in the bitstream
pub(super) const SEGMENT_QUANTIZER: usize = 0;
pub(super) const SEGMENT_FILTER: usize = 1;
const SEGMENT_REFERENCE: usize = 5;
pub(super) const SEGMENT_SKIP: usize = 6;

pub(super) struct Segments {
    pub(super) features: [[Option<i32>; 8]; 8],
    // whether a block's segment comes before its skip flag, as one of them sets that
    pub(super) first: bool,
    pub(super) last: usize,
}

pub(super) struct Cdef {
    pub(super) damping: i32,
    pub(super) bits: u32,
    // the primary and secondary strength for luma and for chroma
    pub(super) strengths: [[[i32; 2]; 2]; 8],
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Restoring {
    Nothing,
    Wiener,
    SelfGuided,
    Any,
}

pub(super) struct Grain {
    pub(super) seed: u32,
    // for each plane where the strength of its grain bends, by value and strength
    pub(super) points: [Vec<(i32, i32)>; 3],
    pub(super) chroma_from_luma: bool,
    pub(super) strength_shift: u32,
    pub(super) lag: i32,
    pub(super) filters: [[i32; 25]; 3],
    pub(super) filter_shift: u32,
    pub(super) scale_shift: u32,
    // what a chroma plane's strength goes by: shares of its own value and of luma, and an offset
    pub(super) mixes: [[i32; 3]; 2],
    pub(super) overlap: bool,
    pub(super) restricted: bool,
}

pub(super) struct Frame {
    // as coded, which superres widens to the size that is shown
    pub(super) width: usize,
    pub(super) shown_width: usize,
    pub(super) height: usize,
    // the eighths of the coded width the shown one has
    pub(super) widening: usize,
    // the size in blocks of 4 by 4
    pub(super) columns: usize,
    pub(super) rows: usize,
    pub(super) adapts: bool,
    pub(super) screen_tools: bool,
    pub(super) copies_blocks: bool,
    // where each column and row of tiles starts, and the end
    pub(super) tile_columns: Vec<usize>,
    pub(super) tile_rows: Vec<usize>,
    tile_number_bits: usize,
    tile_size_bytes: usize,
    pub(super) quantizer: i32,
    // for each plane what its first and its other coefficients add to the quantizer
    pub(super) quantizer_deltas: [[i32; 2]; 3],
    pub(super) matrix_levels: Option<[usize; 3]>,
    pub(super) segments: Option<Segments>,
    // the shift of the changes blocks make to the quantizer and to the filter levels, and
    // whether these are apart for each kind of edge
    pub(super) quantizer_steps: Option<u32>,
    pub(super) filter_steps: Option<(u32, bool)>,
    pub(super) lossless: [bool; 8],
    // for luma's vertical and horizontal edges and for each chroma plane
    pub(super) filter_levels: [i32; 4],
    pub(super) sharpness: i32,
    pub(super) filter_delta: i32,
    pub(super) cdef: Option<Cdef>,
    pub(super) restoring: [Restoring; 3],
    pub(super) restoration_units: [usize; 3],
    pub(super) selects_transforms: bool,
    pub(super) fewer_transforms: bool,
    pub(super) grain: Option<Grain>,
}

impl Frame {
    fn read(bits: &mut Bits, sequence: &Sequence, layers: u32) -> Read<Self> {
        let key = if sequence.reduced {
            true
        } else {
            if bits.flag()? {
                return Err(error("a picture shown again is not supported"));
            }
            let kind = bits.bits(2)?;
            if kind & 1 == 1 {
                return Err(error("inter prediction is not supported"));
            }
            let shown = bits.flag()?;
            if !shown {
                return Err(error("a hidden picture is not supported"));
            }
            if let Some(length) = sequence.presentation_bits {
                bits.bits(length)?;
            }
            kind == 0
        };
        let resilient = key || bits.flag()?;
        let adapts = !bits.flag()?;
        let screen_tools = match sequence.screen_tools {
            Some(tools) => tools,
            None => bits.flag()?,
        };
        if screen_tools && sequence.integer_vectors.is_none() {
            bits.flag()?;
        }
        if let Some(length) = sequence.frame_id_bits {
            bits.bits(length)?;
        }
        let own_size = !sequence.reduced && bits.flag()?;
        bits.bits(sequence.order_hint_bits)?;
        if let Some(length) = sequence.removal_bits
            && bits.flag()?
        {
            for point in &sequence.points {
                if point.timed && (point.layers == 0 || point.layers & layers == layers) {
                    bits.bits(length)?;
                }
            }
        }
        if !key {
            bits.bits(8)?;
            if resilient {
                for _ in 0..8 {
                    bits.bits(sequence.order_hint_bits)?;
                }
            }
        }
        let [shown_width, height] = if own_size {
            [
                bits.bits(sequence.size_bits[0])? + 1,
                bits.bits(sequence.size_bits[1])? + 1,
            ]
        } else {
            sequence.size
        };
        check_dimensions(shown_width, height).map_err(|_| error("too large"))?;
        let (shown_width, height) = (shown_width as usize, height as usize);
        let widening = if sequence.superres && bits.flag()? {
            bits.bits(3)? as usize + 9
        } else {
            8
        };
        // decoders keep a width of 16, or all of a picture less wide
        let width = ((shown_width * 8 + widening / 2) / widening).max(shown_width.min(16));
        let (columns, rows) = (width.div_ceil(8) * 2, height.div_ceil(8) * 2);
        if bits.flag()? {
            let _shown_at = bits.bits(32)?;
        }
        let copies_blocks = screen_tools && shown_width == width && bits.flag()?;
        if !sequence.reduced && adapts {
            let _kept_distributions = bits.flag()?;
        }

        let tiles = Tiles::read(bits, sequence, columns, rows)?;
        let chroma = !sequence.mono;
        let quantizer = bits.bits(8)? as i32;
        let mut quantizer_deltas = [[bits.delta()?, 0], [0; 2], [0; 2]];
        if chroma {
            let apart = sequence.separate_chroma_deltas && bits.flag()?;
            quantizer_deltas[1] = [bits.delta()?, bits.delta()?];
            quantizer_deltas[2] = if apart {
                [bits.delta()?, bits.delta()?]
            } else {
                quantizer_deltas[1]
            };
        }
        let matrix_levels = if bits.flag()? {
            let (luma, blue) = (bits.bits(4)? as usize, bits.bits(4)? as usize);
            let red = if sequence.separate_chroma_deltas {
                bits.bits(4)? as usize
            } else {
                blue
            };
            Some([luma, blue, red])
        } else {
            None
        };
        let segments = if bits.flag()? {
            Some(Segments::read(bits)?)
        } else {
            None
        };
        let quantizer_steps = if quantizer > 0 && bits.flag()? {
            Some(bits.bits(2)?)
        } else {
            None
        };
        let filter_steps = if quantizer_steps.is_some() && !copies_blocks && bits.flag()? {
            Some((bits.bits(2)?, bits.flag()?))
        } else {
            None
        };
        let lossless = std::array::from_fn(|segment| {
            segment_quantizer(&segments, segment, quantizer) == 0
                && quantizer_deltas
                    .as_flattened()
                    .iter()
                    .all(|&delta| delta == 0)
        });
        let all_lossless = lossless.iter().all(|&lossless| lossless);

        let (mut filter_levels, mut sharpness, mut filter_delta) = ([0; 4], 0, 1);
        if !all_lossless && !copies_blocks {
            filter_levels[0] = bits.bits(6)? as i32;
            filter_levels[1] = bits.bits(6)? as i32;
            if chroma && filter_levels != [0; 4] {
                filter_levels[2] = bits.bits(6)? as i32;
                filter_levels[3] = bits.bits(6)? as i32;
            }
            sharpness = bits.bits(3)? as i32;
            if !bits.flag()? {
                filter_delta = 0;
            } else if bits.flag()? {
                // of the deltas of eight references and two modes only intra's is used
                for number in 0..10 {
                    if bits.flag()? {
                        let delta = bits.signed(7)?;
                        if number == 0 {
                            filter_delta = delta;
                        }
                    }
                }
            }
        }
        let cdef = if sequence.cdef && !all_lossless && !copies_blocks {
            Some(Cdef::read(bits, chroma)?)
        } else {
            None
        };
        let (mut restoring, mut restoration_units) = ([Restoring::Nothing; 3], [0; 3]);
        if sequence.restoration && !copies_blocks && !(all_lossless && width == shown_width) {
            for restoring in &mut restoring[..sequence.planes()] {
                *restoring = match bits.bits(2)? {
                    0 => Restoring::Nothing,
                    1 => Restoring::Any,
                    2 => Restoring::Wiener,
                    _ => Restoring::SelfGuided,
                };
            }
            if restoring != [Restoring::Nothing; 3] {
                let mut shift = usize::from(bits.flag()?);
                if sequence.wide_superblocks {
                    shift += 1;
                } else if shift == 1 {
                    shift += usize::from(bits.flag()?);
                }
                let chroma_shift = usize::from(
                    sequence.subsampling == (1, 1)
                        && restoring[1..] != [Restoring::Nothing; 2]
                        && bits.flag()?,
                );
                let unit = LARGEST_RESTORATION_UNIT >> (2 - shift);
                restoration_units = [unit, unit >> chroma_shift, unit >> chroma_shift];
            }
        }
        let selects_transforms = !all_lossless && bits.flag()?;
        let fewer_transforms = bits.flag()?;
        let grain = if sequence.grain && bits.flag()? {
            Some(Grain::read(bits, sequence)?)
        } else {
            None
        };
        Ok(Self {
            width,
            shown_width,
            height,
            widening,
            columns,
            rows,
            adapts,
            screen_tools,
            copies_blocks,
            tile_number_bits: tiles.number_bits,
            tile_size_bytes: tiles.size_bytes,
            tile_columns: tiles.columns,
            tile_rows: tiles.rows,
            quantizer,
            quantizer_deltas,
            matrix_levels,
            segments,
            quantizer_steps,
            filter_steps,
            lossless,
            filter_levels,
            sharpness,
            filter_delta,
            cdef,
            restoring,
            restoration_units,
            selects_transforms,
            fewer_transforms,
            grain,
        })
    }

    // how many units of restoration a subsampled plane has across and down
    pub(super) fn units(&self, plane: usize, (across, down): (usize, usize)) -> (usize, usize) {
        let unit = self.restoration_units[plane];
        let count =
            |length: usize, shift: usize| ((length.div_ceil(1 << shift) + unit / 2) / unit).max(1);
        (count(self.shown_width, across), count(self.height, down))
    }

    fn tiles(&self) -> usize {
        (self.tile_columns.len() - 1) * (self.tile_rows.len() - 1)
    }

    // the tiles of a group, which follow those before
    fn add_tiles<'a>(&self, mut bits: Bits<'a>, tiles: &mut Vec<&'a [u8]>) -> Read<()> {
        let count = self.tiles();
        let (mut first, mut last) = (0, count - 1);
        if count > 1 && bits.flag()? {
            first = bits.bits(self.tile_number_bits)? as usize;
            last = bits.bits(self.tile_number_bits)? as usize;
        }
        if first != tiles.len() || last < first || last >= count {
            return Err(error("tiles out of order"));
        }
        let mut data = bits.rest();
        for _ in first..last {
            let cut = || error("a tile is cut short");
            let (size, rest) = (data.split_at_checked(self.tile_size_bytes)).ok_or_else(cut)?;
            let size = (size.iter().rev()).fold(0, |size, &byte| size << 8 | usize::from(byte));
            let (tile, rest) = rest.split_at_checked(size + 1).ok_or_else(cut)?;
            tiles.push(tile);
            data = rest;
        }
        tiles.push(data);
        Ok(())
    }

    pub(super) fn feature(&self, segment: usize, feature: usize) -> Option<i32> {
        self.segments.as_ref()?.features[segment][feature]
    }

    // the quantizer of a segment where the blocks before have brought the frame's to this
    pub(super) fn segment_quantizer(&self, segment: usize, quantizer: i32) -> i32 {
        segment_quantizer(&self.segments, segment, quantizer)
    }
}

fn segment_quantizer(segments: &Option<Segments>, segment: usize, quantizer: i32) -> i32 {
    let change = (segments.as_ref())
        .and_then(|segments| segments.features[segment][SEGMENT_QUANTIZER])
        .unwrap_or(0);
    (quantizer + change).clamp(0, 255)
}

struct Tiles {
    columns: Vec<usize>,
    rows: Vec<usize>,
    number_bits: usize,
    size_bytes: usize,
}

impl Tiles {
    fn read(bits: &mut Bits, sequence: &Sequence, columns: usize, rows: usize) -> Read<Self> {
        const MOST: usize = 64;
        const WIDEST: usize = 4096;
        const LARGEST: usize = 4096 * 2304;
        // how often one doubles until it covers the other
        let doublings =
            |size: usize, target: usize| target.div_ceil(size).next_power_of_two().ilog2() as usize;
        let shift = if sequence.wide_superblocks { 5 } else { 4 };
        let (wide, high) = (columns.div_ceil(1 << shift), rows.div_ceil(1 << shift));
        let widest = WIDEST >> (shift + 2);
        let largest = LARGEST >> (2 * (shift + 2));
        let least_columns = doublings(widest, wide);
        let least = least_columns.max(doublings(largest, wide * high));
        let starts = |sizes: &[usize], end: usize| {
            let mut starts = vec![0];
            for size in sizes {
                let next = starts[starts.len() - 1] + (size << shift);
                starts.push(next.min(end));
            }
            starts
        };
        let even = |count: usize, log: usize| {
            let size = count.div_ceil(1 << log);
            vec![size; count.div_ceil(size)]
        };
        let (wides, highs, logs);
        if bits.flag()? {
            let most = doublings(1, wide.min(MOST));
            let across = least_columns + bits.steps(most.saturating_sub(least_columns))?;
            wides = even(wide, across);
            let most = doublings(1, high.min(MOST));
            let fewest = least.saturating_sub(across);
            let down = fewest + bits.steps(most.saturating_sub(fewest))?;
            highs = even(high, down);
            logs = across + down;
        } else {
            let mut sizes = |count: usize, most: usize| -> Read<Vec<usize>> {
                let (mut sizes, mut left) = (Vec::new(), count);
                while left > 0 {
                    let size = bits.below(left.min(most))? + 1;
                    sizes.push(size);
                    left -= size;
                }
                Ok(sizes)
            };
            wides = sizes(wide, widest)?;
            let widest = wides.iter().copied().max().unwrap_or(1);
            let area = if least > 0 {
                (wide * high) >> (least + 1)
            } else {
                wide * high
            };
            highs = sizes(high, (area / widest).max(1))?;
            logs = doublings(1, wides.len()) + doublings(1, highs.len());
        }
        if wides.len() > MOST || highs.len() > MOST {
            return Err(error("too many tiles"));
        }
        let mut size_bytes = 0;
        if logs > 0 {
            let _kept_tile = bits.bits(logs)?;
            size_bytes = bits.bits(2)? as usize + 1;
        }
        Ok(Self {
            columns: starts(&wides, columns),
            rows: starts(&highs, rows),
            number_bits: logs,
            size_bytes,
        })
    }
}

impl Segments {
    fn read(bits: &mut Bits) -> Read<Self> {
        // the bits of each feature's value and the largest it may have, and whether it has a sign
        const FEATURES: [(usize, i32, bool); 8] = [
            (8, 255, true),
            (6, 63, true),
            (6, 63, true),
            (6, 63, true),
            (6, 63, true),
            (3, 7, false),
            (0, 0, false),
            (0, 0, false),
        ];
        let mut segments = Self {
            features: [[None; 8]; 8],
            first: false,
            last: 0,
        };
        for (number, features) in segments.features.iter_mut().enumerate() {
            for (feature, (length, limit, signed)) in FEATURES.into_iter().enumerate() {
                if !bits.flag()? {
                    continue;
                }
                let value = if signed {
                    bits.signed(length + 1)?
                } else {
                    bits.bits(length)? as i32
                };
                features[feature] = Some(value.clamp(-limit, limit));
                segments.last = number;
                segments.first |= feature >= SEGMENT_REFERENCE;
            }
        }
        Ok(segments)
    }
}

impl Cdef {
    fn read(bits: &mut Bits, chroma: bool) -> Read<Self> {
        let damping = bits.bits(2)? as i32 + 3;
        let length = bits.bits(2)?;
        let mut strengths = [[[0; 2]; 2]; 8];
        for strengths in &mut strengths[..1 << length] {
            for strengths in &mut strengths[..1 + usize::from(chroma)] {
                let (primary, secondary) = (bits.bits(4)? as i32, bits.bits(2)? as i32);
                *strengths = [primary, secondary + i32::from(secondary == 3)];
            }
        }
        Ok(Self {
            damping,
            bits: length,
            strengths,
        })
    }
}

impl Grain {
    fn read(bits: &mut Bits, sequence: &Sequence) -> Read<Self> {
        let seed = bits.bits(16)?;
        let mut points = [Self::read_points(bits, 14)?, Vec::new(), Vec::new()];
        let chroma_from_luma = !sequence.mono && bits.flag()?;
        let bare = sequence.subsampling == (1, 1) && points[0].is_empty();
        if !sequence.mono && !chroma_from_luma && !bare {
            points[1] = Self::read_points(bits, 10)?;
            points[2] = Self::read_points(bits, 10)?;
        }
        let strength_shift = bits.bits(2)? + 8;
        let lag = bits.bits(2)? as i32;
        let mut filters = [[0; 25]; 3];
        for (plane, filter) in filters.iter_mut().enumerate() {
            if points[plane].is_empty() && (plane == 0 || !chroma_from_luma) {
                continue;
            }
            // chroma takes a share of luma's grain as well
            let shares = plane > 0 && !points[0].is_empty();
            for weight in &mut filter[..(2 * lag * (lag + 1)) as usize + usize::from(shares)] {
                *weight = bits.bits(8)? as i32 - 128;
            }
        }
        let filter_shift = bits.bits(2)? + 6;
        let scale_shift = bits.bits(2)?;
        let mut mixes = [[0; 3]; 2];
        for (mix, points) in mixes.iter_mut().zip(&points[1..]) {
            if !points.is_empty() {
                *mix = [
                    bits.bits(8)? as i32 - 128,
                    bits.bits(8)? as i32 - 128,
                    bits.bits(9)? as i32 - 256,
                ];
            }
        }
        Ok(Self {
            seed,
            points,
            chroma_from_luma,
            strength_shift,
            lag,
            filters,
            filter_shift,
            scale_shift,
            mixes,
            overlap: bits.flag()?,
            restricted: bits.flag()?,
        })
    }

    fn read_points(bits: &mut Bits, most: u32) -> Read<Vec<(i32, i32)>> {
        let count = bits.bits(4)?;
        let mut points: Vec<(i32, i32)> = Vec::new();
        for _ in 0..count {
            let point = (bits.bits(8)? as i32, bits.bits(8)? as i32);
            if points.last().is_some_and(|before| before.0 >= point.0) {
                return Err(error("film grain points are out of order"));
            }
            points.push(point);
        }
        if count > most {
            return Err(error("too many film grain points"));
        }
        Ok(points)
    }
}

// the picture a bitstream shows, the last one where several layers show one each
pub(super) struct Coded<'a> {
    pub(super) sequence: Sequence,
    pub(super) frame: Frame,
    // row after row
    pub(super) tiles: Vec<&'a [u8]>,
}

impl<'a> Coded<'a> {
    // the first picture, of a spatial layer or else of the highest an operating point takes in
    pub(super) fn read(mut data: &'a [u8], point: usize, layer: Option<u32>) -> Read<Self> {
        const SEQUENCE_HEADER: u8 = 1;
        const FRAME_HEADER: u8 = 3;
        const TILE_GROUP: u8 = 4;
        const FRAME: u8 = 6;
        let cut = || error("a unit is cut short");
        let mut sequence: Option<Sequence> = None;
        let (mut coming, mut shown, mut reached) = (None, None, None);
        while let Some(&header) = data.first() {
            let (kind, extended, sized) = (header >> 3 & 15, header & 4 != 0, header & 2 != 0);
            let mut at = 1;
            let (mut temporal, mut spatial) = (0, 0);
            if extended {
                let layers = u32::from(*data.get(at).ok_or_else(cut)?);
                (temporal, spatial) = (layers >> 5, layers >> 3 & 3);
                at += 1;
            }
            let mut length = data.len() - at;
            if sized {
                length = 0;
                for shift in (0..56).step_by(7) {
                    let byte = *data.get(at).ok_or_else(cut)?;
                    length |= usize::from(byte & 127) << shift;
                    at += 1;
                    if byte < 128 {
                        break;
                    }
                }
            }
            let end = at.checked_add(length).filter(|&end| end <= data.len());
            let unit = &data[at..end.ok_or_else(cut)?];
            data = &data[at + length..];
            if kind == SEQUENCE_HEADER {
                if sequence.is_none() {
                    sequence = Some(Sequence::read(&mut Bits::new(unit))?);
                }
                continue;
            }
            let Some(sequence) = &sequence else {
                continue;
            };
            let taken = sequence
                .points
                .get(point)
                .unwrap_or(&sequence.points[0])
                .layers;
            let layers = 1 << temporal | 1 << (spatial + 8);
            if extended && taken != 0 && taken & layers != layers
                || layer.is_some_and(|layer| layer != spatial)
            {
                continue;
            }
            let mut bits = Bits::new(unit);
            if matches!(kind, FRAME_HEADER | FRAME) && coming.is_none() {
                // the next picture begins where the layers stop rising
                if reached >= Some(spatial) {
                    break;
                }
                reached = Some(spatial);
                coming = Some((Frame::read(&mut bits, sequence, layers)?, Vec::new()));
                bits = Bits::new(bits.rest());
            }
            if matches!(kind, TILE_GROUP | FRAME)
                && let Some((frame, tiles)) = &mut coming
            {
                frame.add_tiles(bits, tiles)?;
                if tiles.len() == frame.tiles() {
                    shown = coming.take();
                }
            }
        }
        let missing = || error("no picture in the bitstream");
        let (frame, tiles) = shown.ok_or_else(missing)?;
        Ok(Self {
            sequence: sequence.ok_or_else(missing)?,
            frame,
            tiles,
        })
    }
}
