// the blocks of a tile: how it is divided, what each block is predicted from and its samples
// before any filter. sizes and places are in units of 4 samples unless they say otherwise, and
// those of a tile count from its own corner

use super::coefficients::{self, Scratch, Transform};
use super::frame::Plane;
use super::headers::{Frame, Restoring, SEGMENT_FILTER, SEGMENT_SKIP, Sequence};
use super::predict::{self, Edges, Mode, Place, Smoothing};
use super::symbols::{Odds, Symbols};
use super::tables::{AC_QUANT, DC_QUANT, SELF_GUIDED};
use super::transform::{self, Kind, Kind::*, PLAIN, Target, Type};

// base 2 logarithms of the width and height of a block by the number of its size
const WIDE: [usize; 22] = [
    0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3, 4, 4, 4, 5, 5, 0, 2, 1, 3, 2, 4,
];
const HIGH: [usize; 22] = [
    0, 1, 0, 1, 2, 1, 2, 3, 2, 3, 4, 3, 4, 5, 4, 5, 2, 0, 3, 1, 4, 2,
];
// the numbers of some sizes in samples; those of 4 by 16 and the like come after all of these
const SIZE_8: usize = 3;
const SIZE_64: usize = 12;
const SIZE_128: usize = 15;

// prediction modes by their number, those between the first and the smooth ones being angles
const DC: usize = 0;
const SMOOTH: usize = 9;
const SMOOTH_HORIZONTAL: usize = 11;
const FROM_LUMA: usize = 13;
const ANGLES: [i32; 9] = [0, 90, 180, 45, 135, 113, 157, 203, 67];

// how far back a block copied from the same picture has to be at least, in samples
const COPY_DELAY: i32 = 256;

// the base 2 logarithms of a transform's width and height
pub(super) type Size = (usize, usize);

// what the filters after a tile need to know of each of its units
#[derive(Clone, Copy, Default)]
pub(super) struct Cell {
    pub(super) skip: bool,
    // the sizes of the transforms of luma and chroma
    pub(super) luma: (u8, u8),
    pub(super) chroma: (u8, u8),
    // for luma's vertical and horizontal edges and for each chroma plane
    pub(super) levels: [u8; 4],
}

#[derive(Clone, Copy, Default)]
pub(super) enum Restoration {
    #[default]
    Nothing,
    // the outer weights of the vertical and of the horizontal filter
    Wiener([[i32; 3]; 2]),
    Guided {
        set: usize,
        shares: [i32; 2],
    },
}

// what a block leaves for those below it or to its right
#[derive(Clone, Copy, Default)]
struct Side {
    // the base 2 logarithms of the block's and its transforms' length along the edge, where
    // there is no block longer than any
    block: u8,
    transform: u8,
    mode: u8,
    skip: bool,
    copied: bool,
    palettes: [u8; 2],
}

impl Side {
    const NONE: Self = Self {
        block: u8::MAX,
        transform: 0,
        mode: DC as u8,
        skip: false,
        copied: false,
        palettes: [0; 2],
    };
}

// one edge of what is decoded, for each plane where it has one
struct Edge {
    sides: Vec<Side>,
    chroma_modes: Vec<u8>,
    // the sum of the levels of a transform's coefficients and above its 6 bits what sign the
    // first of them has
    levels: [Vec<u8>; 3],
    colors: [Vec<[u16; 8]>; 2],
}

impl Edge {
    fn new(length: usize) -> Self {
        Self {
            sides: vec![Side::NONE; length],
            chroma_modes: vec![DC as u8; length],
            levels: std::array::from_fn(|_| vec![0; length]),
            colors: std::array::from_fn(|_| vec![[0; 8]; length]),
        }
    }
}

// where a copied block and the ones around it come from
#[derive(Clone, Copy)]
struct Copied {
    // the base 2 logarithms of the block's sides
    wide: u8,
    high: u8,
    // how many samples down and across from here, for one that is a copy
    vector: Option<(i32, i32)>,
}

struct Block {
    row: usize,
    column: usize,
    size: usize,
    wide: usize,
    high: usize,
    // whether the block comes with chroma, which small ones share
    chroma: bool,
    above: bool,
    left: bool,
    skip: bool,
    segment: usize,
    lossless: bool,
    mode: usize,
    // in degrees
    angle: i32,
    chroma_mode: usize,
    chroma_angle: i32,
    alphas: [i32; 2],
    filter: Option<usize>,
    palettes: [usize; 2],
    vector: Option<(i32, i32)>,
    transform: Size,
    smooth: [bool; 2],
}

pub(super) struct Tile<'a> {
    pub(super) sequence: &'a Sequence,
    frame: &'a Frame,
    symbols: Symbols<'a>,
    odds: Box<Odds>,
    // its corner in the frame
    pub(super) top: usize,
    pub(super) left: usize,
    pub(super) rows: usize,
    pub(super) columns: usize,
    pub(super) planes: Vec<Plane>,
    pub(super) cells: Vec<Cell>,
    // for each 64 by 64 samples the number of the strengths of its cdef, if it has any
    pub(super) cdef: Vec<Option<u8>>,
    // the restoration of the frame's units that start in the tile, by plane and place
    pub(super) units: Vec<(usize, usize, Restoration)>,
    above: Edge,
    beside: Edge,
    segments: Vec<u8>,
    copied: Vec<Option<Copied>>,
    // for each plane of a superblock and a unit around it which units are decoded, a bit each
    decoded: [[u64; 34]; 3],
    quantizer: i32,
    filter_changes: [i32; 4],
    reads_changes: bool,
    last_wiener: [[[i32; 3]; 2]; 3],
    last_shares: [[i32; 2]; 3],
    // for each plane what the first and the other coefficients are multiplied by
    steps: [[u32; 2]; 3],
    colors: [[u16; 8]; 3],
    maps: [Box<[u8; 64 * 64]>; 2],
    // the transforms of a copied block, which differ within it
    transforms: Box<[(u8, u8); 32 * 32]>,
    types: Box<[Type; 32 * 32]>,
    // where the luma of the current block ends, in samples
    luma_ends: (usize, usize),
    scratch: Box<Scratch>,
    edges: Box<Edges>,
}

impl<'a> Tile<'a> {
    pub(super) fn new(
        sequence: &'a Sequence,
        frame: &'a Frame,
        data: &'a [u8],
        number: usize,
    ) -> Self {
        let across = frame.tile_columns.len() - 1;
        let (tile_row, tile_column) = (number / across, number % across);
        let (top, left) = (frame.tile_rows[tile_row], frame.tile_columns[tile_column]);
        let rows = frame.tile_rows[tile_row + 1] - top;
        let columns = frame.tile_columns[tile_column + 1] - left;
        // blocks reach past the edges by less than a superblock
        let (high, wide) = (rows.next_multiple_of(32), columns.next_multiple_of(32));
        let planes = (0..sequence.planes())
            .map(|plane| {
                let (across, down) = sequence.shifts(plane);
                Plane::new((wide * 4) >> across, (high * 4) >> down)
            })
            .collect();
        let units = |wanted: bool| if wanted { rows * columns } else { 0 };
        Self {
            sequence,
            frame,
            symbols: Symbols::new(data, frame.adapts),
            odds: Odds::new(frame.quantizer),
            top,
            left,
            rows,
            columns,
            planes,
            cells: vec![Cell::default(); rows * columns],
            cdef: vec![None; rows.div_ceil(16) * columns.div_ceil(16)],
            units: Vec::new(),
            above: Edge::new(wide + 32),
            beside: Edge::new(64),
            segments: vec![0; units(frame.segments.is_some())],
            copied: vec![None; units(frame.copies_blocks)],
            decoded: [[0; 34]; 3],
            quantizer: frame.quantizer,
            filter_changes: [0; 4],
            reads_changes: false,
            last_wiener: [[[3, -7, 15]; 2]; 3],
            last_shares: [[-32, 31]; 3],
            steps: [[0; 2]; 3],
            colors: [[0; 8]; 3],
            maps: std::array::from_fn(|_| Box::new([0; _])),
            transforms: Box::new([(0, 0); _]),
            types: Box::new([PLAIN; _]),
            luma_ends: (0, 0),
            scratch: Box::default(),
            edges: Box::default(),
        }
    }

    // none where the data breaks a rule that decoding relies on
    pub(super) fn decode(&mut self) -> Option<()> {
        let size = if self.sequence.wide_superblocks {
            SIZE_128
        } else {
            SIZE_64
        };
        let step = 1 << WIDE[size];
        for row in (0..self.rows).step_by(step) {
            self.beside.sides.fill(Side::NONE);
            self.beside.chroma_modes.fill(DC as u8);
            for levels in &mut self.beside.levels {
                levels.fill(0);
            }
            for column in (0..self.columns).step_by(step) {
                self.reads_changes = self.frame.quantizer_steps.is_some();
                self.start_superblock(row, column, step);
                self.read_restoration(row, column, step);
                self.partition(row, column, size)?;
            }
        }
        Some(())
    }

    // around a superblock the row above is decoded to one unit past its end and the column to
    // the left down to its own, as far as the tile goes
    fn start_superblock(&mut self, row: usize, column: usize, step: usize) {
        for (plane, decoded) in self.decoded.iter_mut().enumerate() {
            let (across, down) = self.sequence.shifts(plane);
            let wide = ((step >> across) + 1).min((self.columns - column) >> across);
            let high = (step >> down).min((self.rows - row) >> down);
            decoded.fill(0);
            decoded[0] = (1 << (wide + 1)) - 1;
            decoded[1..=high].fill(1);
        }
    }

    fn read_restoration(&mut self, row: usize, column: usize, step: usize) {
        let frame = self.frame;
        for plane in 0..self.planes.len() {
            let kind = frame.restoring[plane];
            if kind == Restoring::Nothing {
                continue;
            }
            let (across, down) = self.sequence.shifts(plane);
            let unit = frame.restoration_units[plane];
            let (columns, rows) = frame.units(plane, (across, down));
            let (row, column) = (self.top + row, self.left + column);
            let first_row = (row * (4 >> down)).div_ceil(unit);
            let last_row = ((row + step) * (4 >> down)).div_ceil(unit).min(rows);
            // across, units are counted in the width that is shown
            let place =
                |column: usize| (column * (4 >> across) * frame.widening).div_ceil(unit * 8);
            let last_column = place(column + step).min(columns);
            for unit_row in first_row..last_row {
                for unit_column in place(column)..last_column {
                    let unit = self.read_unit(plane, kind);
                    let number = unit_row * columns + unit_column;
                    self.units.push((plane, number, unit));
                }
            }
        }
    }

    fn read_unit(&mut self, plane: usize, kind: Restoring) -> Restoration {
        // the least and most each weight can be and how short its changes are
        const WEIGHTS: [(i32, i32, u32); 3] = [(-5, 10, 1), (-23, 8, 2), (-17, 46, 3)];
        const SHARES: [(i32, i32); 2] = [(-96, 31), (-32, 95)];
        let Self { symbols, odds, .. } = self;
        let kind = match kind {
            Restoring::Wiener => usize::from(symbols.flag(&mut odds.uses_wiener)),
            Restoring::SelfGuided => 2 * usize::from(symbols.flag(&mut odds.uses_guided)),
            _ => symbols.symbol(&mut odds.restoration),
        };
        match kind {
            0 => Restoration::Nothing,
            1 => {
                let last = &mut self.last_wiener[plane];
                let mut weights = [[0; 3]; 2];
                for (weights, last) in weights.iter_mut().zip(last) {
                    // chroma's filters are shorter
                    for index in usize::from(plane > 0)..3 {
                        let (low, high, shortest) = WEIGHTS[index];
                        last[index] = symbols.near(low, high, shortest, last[index]);
                        weights[index] = last[index];
                    }
                }
                Restoration::Wiener(weights)
            }
            _ => {
                let set = symbols.bits(4) as usize;
                let last = &mut self.last_shares[plane];
                for index in 0..2 {
                    let (low, high) = SHARES[index];
                    last[index] = if SELF_GUIDED[set][index * 2] > 0 {
                        symbols.near(low, high, 4, last[index])
                    } else if index == 1 {
                        (128 - last[0]).clamp(low, high)
                    } else {
                        0
                    };
                }
                Restoration::Guided { set, shares: *last }
            }
        }
    }

    // a square that is divided or a block of its own
    fn partition(&mut self, row: usize, column: usize, size: usize) -> Option<()> {
        const NONE: usize = 0;
        const ROWS: usize = 1;
        const COLUMNS: usize = 2;
        const SPLIT: usize = 3;
        if row >= self.rows || column >= self.columns {
            return Some(());
        }
        let log = WIDE[size];
        let half = (1 << log) >> 1;
        let quarter = half >> 1;
        let has_rows = row + half < self.rows;
        let has_columns = column + half < self.columns;
        let kind = if size < SIZE_8 {
            NONE
        } else {
            let above = usize::from(usize::from(self.above.sides[column].block) < log);
            let beside = usize::from(usize::from(self.beside.sides[row % 32].block) < log);
            let context = beside * 2 + above;
            let Self { symbols, odds, .. } = self;
            if has_rows && has_columns {
                match log {
                    1 => symbols.symbol(&mut odds.partition_8[context]),
                    5 => symbols.symbol(&mut odds.partition_128[context]),
                    _ => symbols.symbol(&mut odds.partitions[log - 2][context]),
                }
            } else {
                let odds: &[u16] = match log {
                    1 => &odds.partition_8[context],
                    5 => &odds.partition_128[context],
                    _ => &odds.partitions[log - 2][context],
                };
                // where a part lies outside only dividing it away is left, and the odds are
                // those of all kinds that do
                let odds = |kinds: &[usize]| {
                    (kinds.iter())
                        .filter(|&&kind| kind < odds.len() - 1)
                        .map(|&kind| u32::from(odds[kind]) - u32::from(odds[kind - 1]))
                        .sum::<u32>()
                };
                match (has_rows, has_columns) {
                    (false, true) => {
                        if symbols.either(32768 - odds(&[2, 3, 4, 6, 7, 9])) {
                            SPLIT
                        } else {
                            ROWS
                        }
                    }
                    (true, false) => {
                        if symbols.either(32768 - odds(&[1, 3, 4, 5, 6, 8])) {
                            SPLIT
                        } else {
                            COLUMNS
                        }
                    }
                    _ => SPLIT,
                }
            }
        };
        let (rows, columns, split) = (
            size.wrapping_sub(1),
            size.wrapping_sub(2),
            size.wrapping_sub(3),
        );
        match kind {
            NONE => self.block(row, column, size),
            ROWS => {
                self.block(row, column, rows)?;
                if has_rows {
                    self.block(row + half, column, rows)?;
                }
                Some(())
            }
            COLUMNS => {
                self.block(row, column, columns)?;
                if has_columns {
                    self.block(row, column + half, columns)?;
                }
                Some(())
            }
            SPLIT => {
                for (down, across) in [(0, 0), (0, half), (half, 0), (half, half)] {
                    self.partition(row + down, column + across, split)?;
                }
                Some(())
            }
            4 => {
                self.block(row, column, split)?;
                self.block(row, column + half, split)?;
                self.block(row + half, column, rows)
            }
            5 => {
                self.block(row, column, rows)?;
                self.block(row + half, column, split)?;
                self.block(row + half, column + half, split)
            }
            6 => {
                self.block(row, column, split)?;
                self.block(row + half, column, split)?;
                self.block(row, column + half, columns)
            }
            7 => {
                self.block(row, column, columns)?;
                self.block(row, column + half, split)?;
                self.block(row + half, column + half, split)
            }
            8 => {
                for row in (row..self.rows.min(row + 2 * half)).step_by(quarter) {
                    self.block(row, column, 13 + 2 * log)?;
                }
                Some(())
            }
            _ => {
                for column in (column..self.columns.min(column + 2 * half)).step_by(quarter) {
                    self.block(row, column, 12 + 2 * log)?;
                }
                Some(())
            }
        }
    }

    fn block(&mut self, row: usize, column: usize, size: usize) -> Option<()> {
        let (across, down) = self.sequence.subsampling;
        // chroma of half the width only has blocks that are not higher than wide
        if (across, down) == (1, 0) && HIGH[size] > WIDE[size] {
            return None;
        }
        let (wide, high) = (1 << WIDE[size], 1 << HIGH[size]);
        let mut block = Block {
            row,
            column,
            size,
            wide,
            high,
            chroma: !self.sequence.mono
                && (high > 1 || down == 0 || row % 2 == 1)
                && (wide > 1 || across == 0 || column % 2 == 1),
            above: row > 0,
            left: column > 0,
            skip: false,
            segment: 0,
            lossless: false,
            mode: DC,
            angle: 0,
            chroma_mode: DC,
            chroma_angle: 0,
            alphas: [0; 2],
            filter: None,
            palettes: [0; 2],
            vector: None,
            transform: (0, 0),
            smooth: [false; 2],
        };
        self.read_modes(&mut block)?;
        for plane in 0..2 {
            self.read_map(&block, plane);
        }
        self.read_transforms(&mut block);
        self.leave(&block);
        if let Some(vector) = block.vector {
            self.copy(&block, vector);
        }
        self.residual(&block)
    }

    fn read_modes(&mut self, block: &mut Block) -> Option<()> {
        let frame = self.frame;
        let (above, beside) = (
            self.above.sides[block.column],
            self.beside.sides[block.row % 32],
        );
        let segment_first = frame.segments.as_ref().is_some_and(|all| all.first);
        if segment_first {
            self.read_segment(block)?;
        }
        block.skip = segment_first && frame.feature(block.segment, SEGMENT_SKIP).is_some() || {
            let context = usize::from(above.skip) + usize::from(beside.skip);
            self.symbols.flag(&mut self.odds.skip[context])
        };
        if !segment_first {
            self.read_segment(block)?;
        }
        block.lossless = frame.lossless[block.segment];
        self.read_cdef(block);
        self.read_changes(block);
        self.set_steps(block.segment);

        let Self { symbols, odds, .. } = self;
        if frame.copies_blocks && symbols.flag(&mut odds.copies_block) {
            block.vector = Some(self.read_vector(block)?);
            return Some(());
        }
        const CONTEXTS: [usize; 13] = [0, 1, 2, 3, 4, 4, 4, 4, 3, 0, 1, 2, 0];
        let contexts = [above.mode, beside.mode].map(|mode| CONTEXTS[usize::from(mode)]);
        block.mode = symbols.symbol(&mut odds.y_mode[contexts[0]][contexts[1]]);
        let mut angle = |symbols: &mut Symbols, mode: usize| {
            if !(DC + 1..SMOOTH).contains(&mode) {
                return 0;
            }
            let steps = if block.size >= SIZE_8 {
                symbols.symbol(&mut odds.angle[mode - 1]) as i32 - 3
            } else {
                0
            };
            ANGLES[mode] + 3 * steps
        };
        block.angle = angle(symbols, block.mode);
        if block.chroma {
            let (across, down) = self.sequence.subsampling;
            let small = if block.lossless {
                block.wide >> across <= 1 && block.high >> down <= 1
            } else {
                block.wide <= 8 && block.high <= 8
            };
            block.chroma_mode = if small {
                symbols.symbol(&mut odds.uv_mode_cfl[block.mode])
            } else {
                symbols.symbol(&mut odds.uv_mode[block.mode])
            };
            if block.chroma_mode == FROM_LUMA {
                // each sign is none, minus or plus, and never both are none
                let signs = symbols.symbol(&mut odds.cfl_signs) + 1;
                let signs = [signs / 3, signs % 3];
                for plane in 0..2 {
                    let (sign, other) = (signs[plane], signs[1 - plane]);
                    if sign > 0 {
                        let context = (sign - 1) * 3 + other;
                        let size = symbols.symbol(&mut odds.cfl_alpha[context]) as i32 + 1;
                        block.alphas[plane] = if sign == 1 { -size } else { size };
                    }
                }
            }
            block.chroma_angle = angle(symbols, block.chroma_mode);
        }
        if frame.screen_tools && block.size >= SIZE_8 && block.wide <= 16 && block.high <= 16 {
            self.read_palettes(block, above, beside);
        }
        let Self { symbols, odds, .. } = self;
        if self.sequence.filter_intra
            && block.mode == DC
            && block.palettes[0] == 0
            && block.wide <= 8
            && block.high <= 8
            && symbols.flag(&mut odds.filter_intra[block.size])
        {
            block.filter = Some(symbols.symbol(&mut odds.filter_intra_mode));
        }
        let smooth = |mode: u8| (SMOOTH..=SMOOTH_HORIZONTAL).contains(&usize::from(mode));
        let (across, down) = self.sequence.subsampling;
        block.smooth = [
            smooth(above.mode) || smooth(beside.mode),
            smooth(self.above.chroma_modes[block.column >> across])
                || smooth(self.beside.chroma_modes[(block.row >> down) % 32]),
        ];
        Some(())
    }

    fn read_segment(&mut self, block: &mut Block) -> Option<()> {
        let Some(segments) = &self.frame.segments else {
            return Some(());
        };
        let at = |up: usize, back: usize| {
            let place = (block.row - up) * self.columns + block.column - back;
            usize::from(self.segments[place])
        };
        let corner = (block.above && block.left).then(|| at(1, 1));
        let above = block.above.then(|| at(1, 0));
        let beside = block.left.then(|| at(0, 1));
        let predicted = match (above, beside) {
            (None, beside) => beside.unwrap_or(0),
            (above, Some(beside)) if above != corner => beside,
            (Some(above), _) => above,
        };
        if block.skip {
            block.segment = predicted;
            return Some(());
        }
        let context = match corner {
            None => 0,
            _ if corner == above && corner == beside => 2,
            _ if corner == above || corner == beside || above == beside => 1,
            _ => 0,
        };
        let coded = self.symbols.symbol(&mut self.odds.segment[context]);
        // numbers alternate around the predicted one as long as there are any on both sides
        let count = segments.last + 1;
        let around = predicted.min(count.saturating_sub(predicted + 1));
        block.segment = if predicted == 0 {
            coded
        } else if predicted + 1 >= count {
            count.checked_sub(coded + 1)?
        } else if coded <= 2 * around {
            if coded % 2 == 1 {
                predicted + coded.div_ceil(2)
            } else {
                predicted - coded / 2
            }
        } else if 2 * predicted < count {
            coded
        } else {
            count.checked_sub(coded + 1)?
        };
        (block.segment < count).then_some(())
    }

    // the first block of each 64 by 64 samples that isn't skipped says how they are filtered
    fn read_cdef(&mut self, block: &Block) {
        let Some(cdef) = &self.frame.cdef else {
            return;
        };
        let wide = self.columns.div_ceil(16);
        let (row, column) = (block.row / 16, block.column / 16);
        if block.skip || self.cdef[row * wide + column].is_some() {
            return;
        }
        let number = self.symbols.bits(cdef.bits) as u8;
        for row in row..(row + block.high.div_ceil(16)).min(self.rows.div_ceil(16)) {
            for column in column..(column + block.wide.div_ceil(16)).min(wide) {
                self.cdef[row * wide + column] = Some(number);
            }
        }
    }

    // how much the first block of a superblock changes the quantizer and the filter levels
    fn read_changes(&mut self, block: &Block) {
        let whole = if self.sequence.wide_superblocks {
            SIZE_128
        } else {
            SIZE_64
        };
        let reads = std::mem::take(&mut self.reads_changes);
        let Some(shift) = self.frame.quantizer_steps else {
            return;
        };
        if !reads || block.size == whole && block.skip {
            return;
        }
        let Self { symbols, odds, .. } = self;
        let change = |symbols: &mut Symbols, odds: &mut [u16; 5]| {
            let mut size = symbols.symbol(odds) as i32;
            if size == 3 {
                let length = symbols.bits(3) + 1;
                size = (symbols.bits(length) + (1 << length)) as i32 + 1;
            }
            if size > 0 && symbols.bit() {
                -size
            } else {
                size
            }
        };
        let steps = change(symbols, &mut odds.quantizer);
        self.quantizer = (self.quantizer + (steps << shift)).clamp(1, 255);
        if let Some((shift, apart)) = self.frame.filter_steps {
            let (first, count) = match (apart, self.sequence.mono) {
                (false, _) => (0, 1),
                (true, true) => (1, 2),
                (true, false) => (1, 4),
            };
            let odds = &mut odds.filter_levels[first..][..count];
            for (level, odds) in self.filter_changes.iter_mut().zip(odds) {
                *level = (*level + (change(symbols, odds) << shift)).clamp(-63, 63);
            }
        }
    }

    fn set_steps(&mut self, segment: usize) {
        let quantizer = self.frame.segment_quantizer(segment, self.quantizer);
        let table = (self.sequence.depth - 8) as usize / 2;
        for (steps, deltas) in self.steps.iter_mut().zip(&self.frame.quantizer_deltas) {
            let at = |delta: i32| (quantizer + delta).clamp(0, 255) as usize;
            *steps = [
                DC_QUANT[table][at(deltas[0])] as u32,
                AC_QUANT[table][at(deltas[1])] as u32,
            ];
        }
    }

    fn read_palettes(&mut self, block: &mut Block, above: Side, beside: Side) {
        let depth = self.sequence.depth;
        let size = WIDE[block.size] + HIGH[block.size] - 2;
        let Self { symbols, odds, .. } = self;
        if block.mode == DC {
            let context = usize::from(above.palettes[0] > 0) + usize::from(beside.palettes[0] > 0);
            if symbols.flag(&mut odds.has_palette[size][context]) {
                block.palettes[0] = symbols.symbol(&mut odds.palette_sizes[0][size]) + 2;
                self.read_colors(block, 0, above, beside);
            }
        }
        let Self { symbols, odds, .. } = self;
        let context = usize::from(block.palettes[0] > 0);
        if !block.chroma
            || block.chroma_mode != DC
            || !symbols.flag(&mut odds.has_chroma_palette[context])
        {
            return;
        }
        let count = symbols.symbol(&mut odds.palette_sizes[1][size]) + 2;
        block.palettes[1] = count;
        self.read_colors(block, 1, above, beside);
        let Self { symbols, .. } = self;
        let colors = &mut self.colors[2][..count];
        if !symbols.bit() {
            for color in colors {
                *color = symbols.bits(depth) as u16;
            }
            return;
        }
        let length = depth - 4 + symbols.bits(2);
        let mut last = symbols.bits(depth) as i32;
        for (index, color) in colors.iter_mut().enumerate() {
            if index > 0 {
                let change = symbols.bits(length) as i32;
                let change = if change > 0 && symbols.bit() {
                    -change
                } else {
                    change
                };
                last = (last + change) & ((1 << depth) - 1);
            }
            *color = last as u16;
        }
    }

    // colors of luma or of the first chroma plane, in rising order; those of the blocks around
    // can be taken over
    fn read_colors(&mut self, block: &Block, plane: usize, above: Side, beside: Side) {
        let depth = self.sequence.depth;
        let count = block.palettes[plane];
        let mut known = Vec::with_capacity(16);
        if !block.row.is_multiple_of(16) {
            let colors = &self.above.colors[plane][block.column];
            known.extend_from_slice(&colors[..usize::from(above.palettes[plane])]);
        }
        let colors = &self.beside.colors[plane][block.row % 32];
        known.extend_from_slice(&colors[..usize::from(beside.palettes[plane])]);
        known.sort_unstable();
        known.dedup();
        let symbols = &mut self.symbols;
        let colors = &mut self.colors[plane][..count];
        let mut taken = 0;
        for color in known {
            if taken < count && symbols.bit() {
                colors[taken] = color;
                taken += 1;
            }
        }
        if taken < count {
            // no two of luma's are the same
            let least = u32::from(plane == 0);
            let mut color = symbols.bits(depth);
            colors[taken] = color as u16;
            if taken + 1 < count {
                let mut length = depth - 3 + symbols.bits(2);
                for place in &mut colors[taken + 1..] {
                    color = (color + symbols.bits(length) + least).min((1 << depth) - 1);
                    *place = color as u16;
                    let left = (1 << depth) - color - least;
                    length = length.min(left.next_power_of_two().ilog2());
                }
            }
        }
        colors.sort_unstable();
    }

    // which color of its palette each sample has
    fn read_map(&mut self, block: &Block, plane: usize) {
        let count = block.palettes[plane];
        if count == 0 {
            return;
        }
        let (across, down) = self.sequence.shifts(plane);
        // the chroma of a block 4 wide is that of two
        let sides = |length: usize, left: usize, shift: usize| {
            let side = ((length * 4) >> shift, (length.min(left) * 4) >> shift);
            if side.0 < 4 {
                (side.0 + 2, side.1 + 2)
            } else {
                side
            }
        };
        let (wide, shown_wide) = sides(block.wide, self.columns - block.column, across);
        let (high, shown_high) = sides(block.high, self.rows - block.row, down);
        let map = &mut self.maps[plane];
        let shown = (shown_wide, shown_high);
        let (symbols, odds) = (&mut self.symbols, &mut self.odds);
        match count {
            2 => read_indices(symbols, &mut odds.palette_2[plane], map, shown),
            3 => read_indices(symbols, &mut odds.palette_3[plane], map, shown),
            4 => read_indices(symbols, &mut odds.palette_4[plane], map, shown),
            5 => read_indices(symbols, &mut odds.palette_5[plane], map, shown),
            6 => read_indices(symbols, &mut odds.palette_6[plane], map, shown),
            7 => read_indices(symbols, &mut odds.palette_7[plane], map, shown),
            _ => read_indices(symbols, &mut odds.palette_8[plane], map, shown),
        }
        for row in map.chunks_mut(64).take(shown_high) {
            let last = row[shown_wide - 1];
            row[shown_wide..wide].fill(last);
        }
        for row in shown_high..high {
            map.copy_within(
                (shown_high - 1) * 64..(shown_high - 1) * 64 + wide,
                row * 64,
            );
        }
    }

    fn read_transforms(&mut self, block: &mut Block) {
        if block.lossless {
            return;
        }
        let largest = (WIDE[block.size].min(4), HIGH[block.size].min(4));
        block.transform = largest;
        let copied = block.vector.is_some();
        if self.frame.selects_transforms && block.size > 0 {
            if copied && !block.skip {
                for row in (block.row..block.row + block.high).step_by(1 << largest.1) {
                    for column in (block.column..block.column + block.wide).step_by(1 << largest.0)
                    {
                        self.read_split(block, row, column, largest, 0);
                    }
                }
                return;
            }
            if !copied {
                let above = self.above.sides[block.column];
                let beside = self.beside.sides[block.row % 32];
                // a copied block counts as a whole
                let length = |side: Side| {
                    if side.copied {
                        side.block
                    } else {
                        side.transform
                    }
                };
                let context = usize::from(block.above && usize::from(length(above)) >= largest.0)
                    + usize::from(block.left && usize::from(length(beside)) >= largest.1);
                let Self { symbols, odds, .. } = self;
                let depth = match largest.0.max(largest.1) {
                    1 => symbols.symbol(&mut odds.depth_8[context]),
                    longest => symbols.symbol(&mut odds.depths[longest - 2][context]),
                };
                for _ in 0..depth {
                    block.transform = halved(block.transform);
                }
            }
        }
        if copied {
            let size = (block.transform.0 as u8, block.transform.1 as u8);
            self.transforms.fill(size);
        }
    }

    // the transforms of a copied block, which divide further one by one
    fn read_split(&mut self, block: &Block, row: usize, column: usize, size: Size, depth: usize) {
        if row >= self.rows || column >= self.columns {
            return;
        }
        let place = row % 32 * 32 + column % 32;
        if size != (0, 0) && depth < 2 {
            let before = |side: Side, there: bool| {
                if !there {
                    4
                } else if side.skip && side.copied {
                    side.block
                } else {
                    side.transform
                }
            };
            let above = if row == block.row {
                before(self.above.sides[column], block.above)
            } else {
                self.transforms[place - 32].0
            };
            let beside = if column == block.column {
                before(self.beside.sides[row % 32], block.left)
            } else {
                self.transforms[place - 1].1
            };
            let largest = WIDE[block.size].max(HIGH[block.size]).min(4);
            let context = usize::from(size.0.max(size.1) != largest) * 3
                + (4 - largest) * 6
                + usize::from(usize::from(above) < size.0)
                + usize::from(usize::from(beside) < size.1);
            if self.symbols.flag(&mut self.odds.splits[context]) {
                let part = halved(size);
                for row in (row..row + (1 << size.1)).step_by(1 << part.1) {
                    for column in (column..column + (1 << size.0)).step_by(1 << part.0) {
                        self.read_split(block, row, column, part, depth + 1);
                    }
                }
                return;
            }
        }
        for row in self.transforms[place..].chunks_mut(32).take(1 << size.1) {
            row[..1 << size.0].fill((size.0 as u8, size.1 as u8));
        }
    }

    // writes down what the blocks after this one and the filters ask of it
    fn leave(&mut self, block: &Block) {
        let (row, column) = (block.row, block.column);
        let (wide, high) = (block.wide, block.high);
        let side = Side {
            block: WIDE[block.size] as u8,
            transform: block.transform.0 as u8,
            mode: block.mode as u8,
            skip: block.skip,
            copied: block.vector.is_some(),
            palettes: block.palettes.map(|count| count as u8),
        };
        self.above.sides[column..][..wide].fill(side);
        self.beside.sides[row % 32..][..high].fill(Side {
            block: HIGH[block.size] as u8,
            transform: block.transform.1 as u8,
            ..side
        });
        if block.vector.is_some() {
            for (across, side) in self.above.sides[column..][..wide].iter_mut().enumerate() {
                let place = (row + high - 1) % 32 * 32 + (column + across) % 32;
                side.transform = self.transforms[place].0;
            }
            for (down, side) in self.beside.sides[row % 32..][..high].iter_mut().enumerate() {
                let place = (row + down) % 32 * 32 + (column + wide - 1) % 32;
                side.transform = self.transforms[place].1;
            }
        }
        let (across, down) = self.sequence.subsampling;
        if block.chroma {
            let mode = block.chroma_mode as u8;
            self.above.chroma_modes[column >> across..][..wide.div_ceil(1 << across)].fill(mode);
            self.beside.chroma_modes[(row >> down) % 32..][..high.div_ceil(1 << down)].fill(mode);
        }
        for plane in 0..2 {
            if block.palettes[plane] > 0 {
                self.above.colors[plane][column..][..wide].fill(self.colors[plane]);
                self.beside.colors[plane][row % 32..][..high].fill(self.colors[plane]);
            }
        }
        if block.skip {
            for plane in 0..if block.chroma { 3 } else { 1 } {
                let (across, down) = self.sequence.shifts(plane);
                let wide = wide.div_ceil(1 << across);
                self.above.levels[plane][column >> across..][..wide].fill(0);
                let high = high.div_ceil(1 << down);
                self.beside.levels[plane][(row >> down) % 32..][..high].fill(0);
            }
        }
        let shown = wide.min(self.columns - column);
        let places = (row..self.rows.min(row + high)).map(|row| row * self.columns + column);
        let chroma = self.chroma_transform(block);
        let cell = Cell {
            skip: block.skip,
            luma: (block.transform.0 as u8, block.transform.1 as u8),
            chroma: (chroma.0 as u8, chroma.1 as u8),
            levels: self.filter_levels(block.segment),
        };
        for place in places {
            self.cells[place..][..shown].fill(cell);
            if self.frame.segments.is_some() {
                self.segments[place..][..shown].fill(block.segment as u8);
            }
            if self.frame.copies_blocks {
                self.copied[place..][..shown].fill(Some(Copied {
                    wide: WIDE[block.size] as u8,
                    high: HIGH[block.size] as u8,
                    vector: block.vector,
                }));
            }
        }
    }

    fn filter_levels(&self, segment: usize) -> [u8; 4] {
        let frame = self.frame;
        let apart = frame.filter_steps.is_some_and(|(_, apart)| apart);
        std::array::from_fn(|index| {
            let change = self.filter_changes[if apart { index } else { 0 }];
            let mut level = (frame.filter_levels[index] + change).clamp(0, 63);
            if let Some(change) = frame.feature(segment, SEGMENT_FILTER + index) {
                level = (level + change).clamp(0, 63);
            }
            (level + (frame.filter_delta << (level >> 5))).clamp(0, 63) as u8
        })
    }

    fn chroma_transform(&self, block: &Block) -> Size {
        if block.lossless {
            return (0, 0);
        }
        let (across, down) = self.sequence.subsampling;
        (
            WIDE[block.size].saturating_sub(across).min(3),
            HIGH[block.size].saturating_sub(down).min(3),
        )
    }

    fn read_vector(&mut self, block: &Block) -> Option<(i32, i32)> {
        let (mut down, mut across) = self.predict_vector(block);
        let Self { symbols, odds, .. } = self;
        let joint = symbols.symbol(&mut odds.vector_joint);
        let mut change = |direction: usize| {
            let negative = symbols.flag(&mut odds.vector_sign[direction]);
            let class = symbols.symbol(&mut odds.vector_class[direction]);
            let size = if class == 0 {
                i32::from(symbols.flag(&mut odds.vector_short[direction])) + 1
            } else {
                let bits = odds.vector_bits[direction][..class].iter_mut().enumerate();
                let low: i32 = bits
                    .map(|(bit, odds)| i32::from(symbols.flag(odds)) << bit)
                    .sum();
                (1 << class) + low + 1
            };
            if negative { -size } else { size }
        };
        if joint >= 2 {
            down += change(0);
        }
        if joint % 2 == 1 {
            across += change(1);
        }
        self.may_copy(block, (down, across))
            .then_some((down, across))
    }

    // the vector most of the blocks around a copied one have
    fn predict_vector(&self, block: &Block) -> (i32, i32) {
        const MOST: usize = 8;
        let (row, column) = (block.row as i32, block.column as i32);
        let (wide, high) = (block.wide as i32, block.high as i32);
        // the vectors found and how long the edges of the blocks they are from are
        let mut found: Vec<((i32, i32), i32)> = Vec::with_capacity(MOST);
        let at = |row: i32, column: i32| {
            let inside =
                (0..self.rows as i32).contains(&row) && (0..self.columns as i32).contains(&column);
            inside.then(|| self.copied[row as usize * self.columns + column as usize])
        };
        let add = |found: &mut Vec<((i32, i32), i32)>, copied: Copied, weight: i32| {
            let Some(vector) = copied.vector else {
                return;
            };
            if let Some((_, weights)) = found.iter_mut().find(|(other, _)| *other == vector) {
                *weights += weight;
            } else if found.len() < MOST {
                found.push((vector, weight));
            }
        };
        // along the row or the column so far before the block
        let scan = |found: &mut Vec<((i32, i32), i32)>, back: i32, beside: bool| {
            let (own, left, parity) = if beside {
                (high, self.rows as i32 - row, (column & 1, row & 1))
            } else {
                (wide, self.columns as i32 - column, (row & 1, column & 1))
            };
            let (back, shift) = if back > 1 {
                (back - parity.0, 1 - parity.1)
            } else {
                (back, 0)
            };
            let mut step = 0;
            while step < own.min(left).min(16) {
                let place = if beside {
                    at(row + shift + step, column - back)
                } else {
                    at(row - back, column + shift + step)
                };
                let Some(copied) = place else {
                    return;
                };
                let Some(copied) = copied else {
                    return;
                };
                let length = 1 << if beside { copied.high } else { copied.wide };
                let mut length = own.min(length);
                if back > 1 {
                    length = length.max(2);
                }
                if own >= 16 {
                    length = length.max(4);
                }
                add(found, copied, length * 2);
                step += length;
            }
        };
        let point = |found: &mut Vec<((i32, i32), i32)>, across: i32| {
            if let Some(Some(copied)) = at(row - 1, column + across) {
                add(found, copied, 4);
            }
        };
        scan(&mut found, 1, false);
        scan(&mut found, 1, true);
        if wide.max(high) <= 16 {
            point(&mut found, wide);
        }
        let nearest = found.len();
        for (_, weight) in &mut found {
            *weight += 640;
        }
        point(&mut found, -1);
        scan(&mut found, 3, false);
        scan(&mut found, 3, true);
        if high > 1 {
            scan(&mut found, 5, false);
        }
        if wide > 1 {
            scan(&mut found, 5, true);
        }
        let (near, far) = found.split_at_mut(nearest);
        for part in [near, far] {
            part.sort_by_key(|&(_, weight)| std::cmp::Reverse(weight));
        }
        // no further outside of the picture than the block's size and a bit
        let clamped = |value: i32, before: usize, length: i32, whole: usize| {
            let before = before as i32 * 4;
            value.clamp(-before - length * 4 - 16, whole as i32 * 4 - before + 16)
        };
        let mut vectors = found.iter().take(2).map(|&((down, across), _)| {
            (
                clamped(down, self.top + block.row, high, self.frame.rows),
                clamped(across, self.left + block.column, wide, self.frame.columns),
            )
        });
        let side = if self.sequence.wide_superblocks {
            128
        } else {
            64
        };
        let above = if row * 4 >= side {
            (-side, 0)
        } else {
            (0, -side - COPY_DELAY)
        };
        vectors.find(|&vector| vector != (0, 0)).unwrap_or(above)
    }

    // whether all of what a block would copy is decoded for long enough
    fn may_copy(&self, block: &Block, (down, across): (i32, i32)) -> bool {
        const LONGEST: i32 = 2048;
        let (rows, columns) = (self.rows as i32, self.columns as i32);
        let (row, column) = (block.row as i32 * 4, block.column as i32 * 4);
        let (height, width) = (block.high as i32 * 4, block.wide as i32 * 4);
        let (mut top, mut left) = (row + down, column + across);
        let (bottom, right) = (top + height, left + width);
        let (half_wide, half_high) = self.sequence.subsampling;
        if block.chroma {
            left -= if width < 8 && half_wide == 1 { 4 } else { 0 };
            top -= if height < 8 && half_high == 1 { 4 } else { 0 };
        }
        if down.abs() >= LONGEST
            || across.abs() >= LONGEST
            || top < 0
            || left < 0
            || bottom > rows * 4
            || right > columns * 4
        {
            return false;
        }
        let wide = self.sequence.wide_superblocks;
        let side = if wide { 128 } else { 64 };
        let delay = COPY_DELAY / 64;
        let (own_row, own_column) = (row / side, column / 64);
        let (from_row, from_column) = ((bottom - 1) / side, (right - 1) / 64);
        let per_row = (columns - 1) / 16 + 1;
        let own = own_row * per_row + own_column;
        let from = from_row * per_row + from_column;
        let lead = (1 + delay + i32::from(wide)) * (own_row - from_row);
        from < own - delay && from_row <= own_row && from_column < own_column - delay + lead
    }

    fn copy(&mut self, block: &Block, (down, across): (i32, i32)) {
        for number in 0..if block.chroma { 3 } else { 1 } {
            let (half_wide, half_high) = self.sequence.shifts(number);
            let from = |place: usize, by: i32, shift: usize| {
                (place as i32 * 16 + ((by * 16) >> shift)) as usize
            };
            let (x, y) = (
                (block.column >> half_wide) * 4,
                (block.row >> half_high) * 4,
            );
            let size = (
                ((block.wide * 4) >> half_wide).max(4),
                ((block.high * 4) >> half_high).max(4),
            );
            let from = (from(x, across, half_wide), from(y, down, half_high));
            predict::copy(&mut self.planes[number], (x, y), size, from);
        }
    }

    // predicts and completes a block, which is done by parts of 64 by 64 samples of luma
    fn residual(&mut self, block: &Block) -> Option<()> {
        for down in (0..block.high).step_by(16) {
            for across in (0..block.wide).step_by(16) {
                for plane in 0..if block.chroma { 3 } else { 1 } {
                    let (half_wide, half_high) = self.sequence.shifts(plane);
                    let size = if plane == 0 {
                        block.transform
                    } else {
                        self.chroma_transform(block)
                    };
                    let (x, y) = (
                        (block.column >> half_wide) + (across >> half_wide),
                        (block.row >> half_high) + (down >> half_high),
                    );
                    let wide = (block.wide.min(16) >> half_wide).max(1);
                    let high = (block.high.min(16) >> half_high).max(1);
                    if plane == 0 && block.vector.is_some() && !block.lossless {
                        let size = (wide.ilog2() as usize, high.ilog2() as usize);
                        self.divided(block, (x, y), size)?;
                        continue;
                    }
                    for y in (y..y + high).step_by(1 << size.1) {
                        for x in (x..x + wide).step_by(1 << size.0) {
                            self.complete(block, plane, (x, y), size)?;
                        }
                    }
                }
            }
        }
        Some(())
    }

    // the luma of a copied block, whose transforms can differ
    fn divided(&mut self, block: &Block, (x, y): (usize, usize), size: Size) -> Option<()> {
        if x >= self.columns || y >= self.rows {
            return Some(());
        }
        let (wide, high) = self.transforms[y % 32 * 32 + x % 32];
        if size.0 <= usize::from(wide) && size.1 <= usize::from(high) {
            return self.complete(block, 0, (x, y), size);
        }
        let part = halved(size);
        for down in (0..1 << size.1).step_by(1 << part.1) {
            for across in (0..1 << size.0).step_by(1 << part.0) {
                self.divided(block, (x + across, y + down), part)?;
            }
        }
        Some(())
    }

    // predicts the samples of one transform and adds its coefficients to them
    fn complete(
        &mut self,
        block: &Block,
        plane: usize,
        (x, y): (usize, usize),
        size: Size,
    ) -> Option<()> {
        let (half_wide, half_high) = self.sequence.shifts(plane);
        let (columns, rows) = (self.columns >> half_wide, self.rows >> half_high);
        if x >= columns || y >= rows {
            return Some(());
        }
        let (wide, high) = (1 << size.0, 1 << size.1);
        let mask = if self.sequence.wide_superblocks {
            31
        } else {
            15
        };
        // the place in the superblock, counted from the unit before it
        let (column, row) = (
            x % ((mask + 1) >> half_wide) + 1,
            y % ((mask + 1) >> half_high) + 1,
        );
        let (first_x, first_y) = (block.column >> half_wide, block.row >> half_high);
        if block.vector.is_none() {
            let place = Place {
                x: x * 4,
                y: y * 4,
                width: wide * 4,
                height: high * 4,
                above: y > 0,
                left: x > 0,
                above_right: self.decoded[plane][row - 1] >> (column + wide) & 1 == 1,
                below_left: self.decoded[plane][row + high] >> (column - 1) & 1 == 1,
                ends: (columns * 4, rows * 4),
            };
            self.predict(block, plane, &place, (x - first_x, y - first_y));
        }
        if !block.skip {
            self.add_residual(block, plane, (x, y), size)?;
        }
        for decoded in &mut self.decoded[plane][row..row + high] {
            *decoded |= ((1 << wide) - 1) << column;
        }
        Some(())
    }

    fn predict(&mut self, block: &Block, plane: usize, place: &Place, (x, y): (usize, usize)) {
        let depth = self.sequence.depth;
        let kind = plane.min(1);
        if plane == 0 {
            self.luma_ends = (place.x + place.width, place.y + place.height);
        }
        if block.palettes[kind] > 0 {
            let to = &mut self.planes[plane];
            let rows = to.samples[place.y * to.stride + place.x..].chunks_mut(to.stride);
            let map = self.maps[kind][y * 4 * 64 + x * 4..].chunks(64);
            for (row, map) in rows.zip(map).take(place.height) {
                for (sample, &color) in row[..place.width].iter_mut().zip(map) {
                    *sample = self.colors[plane][usize::from(color)];
                }
            }
            return;
        }
        let (mode, angle) = if plane == 0 {
            (block.mode, block.angle)
        } else {
            (block.chroma_mode, block.chroma_angle)
        };
        let mode = match (mode, block.filter) {
            (DC, Some(filter)) if plane == 0 => Mode::Filter(filter),
            (DC | FROM_LUMA, _) => Mode::Dc,
            (SMOOTH, _) => Mode::Smooth,
            (10, _) => Mode::SmoothVertical,
            (SMOOTH_HORIZONTAL, _) => Mode::SmoothHorizontal,
            (12, _) => Mode::Paeth,
            _ => Mode::Angle(angle),
        };
        let smoothing = Smoothing {
            filters: self.sequence.filter_edges,
            smooth: block.smooth[kind],
        };
        let edges = &mut self.edges;
        predict::intra(
            &mut self.planes[plane],
            place,
            mode,
            smoothing,
            depth,
            edges,
        );
        if plane > 0 && block.chroma_mode == FROM_LUMA {
            let (luma, chroma) = self.planes.split_at_mut(1);
            predict::from_luma(
                &luma[0],
                &mut chroma[plane - 1],
                place,
                self.sequence.subsampling,
                self.luma_ends,
                block.alphas[plane - 1],
                depth,
            );
        }
    }

    fn add_residual(
        &mut self,
        block: &Block,
        plane: usize,
        (x, y): (usize, usize),
        size: Size,
    ) -> Option<()> {
        let (half_wide, half_high) = self.sequence.shifts(plane);
        let (columns, rows) = (self.columns >> half_wide, self.rows >> half_high);
        let (wide, high) = (1 << size.0, 1 << size.1);
        // what lies past the edges of the picture stays zero
        let across = x..(x + wide).min(columns);
        let down = y % 32..y % 32 + high.min(rows - y);
        let above = &self.above.levels[plane][across.clone()];
        let beside = &self.beside.levels[plane][down.clone()];
        let whole = (WIDE[block.size], HIGH[block.size]);
        let whole = (
            whole.0.saturating_sub(half_wide),
            whole.1.saturating_sub(half_high),
        );
        let context = if plane == 0 {
            let most = |levels: &[u8]| levels.iter().map(|level| level & 63).max().unwrap_or(0);
            let (above, beside) = (most(above), most(beside));
            let (less, more) = (above.min(beside), above.max(beside));
            match (less, more) {
                _ if whole == size => 0,
                (0, 0) => 1,
                (0, ..=3) => 2,
                (0, _) => 3,
                (_, ..=3) => 4,
                (..=3, _) => 5,
                _ => 6,
            }
        } else {
            let any = |levels: &[u8]| usize::from(levels.iter().any(|&level| level != 0));
            7 + any(above) + any(beside) + 3 * usize::from(whole.0 + whole.1 > size.0 + size.1)
        };
        let signs = |levels: &[u8]| -> i32 {
            (levels.iter())
                .map(|level| [0, -1, 1, 0][usize::from(level >> 6)])
                .sum()
        };
        let sign_context = match signs(above) + signs(beside) {
            0 => 0,
            ..0 => 1,
            _ => 2,
        };
        let size_context = Transform::size_context(size);
        let mut level = 0;
        if self
            .symbols
            .flag(&mut self.odds.all_zero[size_context][context])
        {
            if plane == 0 && block.vector.is_some() {
                self.set_type((x, y), size, PLAIN);
            }
        } else {
            let kinds = if plane == 0 {
                self.read_type(block, (x, y), size)
            } else {
                self.chroma_type(block, (x, y), size)
            };
            let level_of = |levels: [usize; 3]| Some(levels[plane]).filter(|&level| level < 15);
            let transform = Transform {
                size,
                chroma: plane.min(1),
                kinds,
                sign_context,
                steps: self.steps[plane],
                matrix: (self.frame.matrix_levels)
                    .filter(|_| {
                        !block.lossless
                            && kinds.down != Kind::Identity
                            && kinds.across != Kind::Identity
                    })
                    .and_then(level_of),
                depth: self.sequence.depth,
            };
            let scratch = &mut *self.scratch;
            let nonzero =
                coefficients::read(&mut self.symbols, &mut self.odds, scratch, &transform);
            let nonzero = nonzero?;
            level = nonzero.levels.min(63) as u8 | nonzero.sign << 6;
            let plane = &mut self.planes[plane];
            let target = Target {
                depth: self.sequence.depth,
                samples: &mut plane.samples[y * 4 * plane.stride + x * 4..],
                stride: plane.stride,
            };
            let Scratch {
                coefficients,
                steps,
                ..
            } = scratch;
            if block.lossless {
                transform::add_lossless(coefficients, target);
            } else {
                transform::add(coefficients, steps, &nonzero.extent, size, kinds, target);
            }
        }
        self.above.levels[plane][across].fill(level);
        self.beside.levels[plane][down].fill(level);
        Some(())
    }

    fn set_type(&mut self, (x, y): (usize, usize), size: Size, kinds: Type) {
        for row in self.types[y % 32 * 32 + x % 32..]
            .chunks_mut(32)
            .take(1 << size.1)
        {
            row[..1 << size.0].fill(kinds);
        }
    }

    // the kinds of a luma transform
    fn read_type(&mut self, block: &Block, (x, y): (usize, usize), size: Size) -> Type {
        let copied = block.vector.is_some();
        let set = self.types_of(copied, size);
        let Self { symbols, odds, .. } = self;
        // a filter counts as the mode it is most like
        let mode = match block.filter {
            Some(filter) => [DC, 1, 2, 6, DC][filter],
            None => block.mode,
        };
        let less = size.0.min(size.1);
        let coded = self
            .frame
            .segment_quantizer(block.segment, self.frame.quantizer)
            > 0;
        let kinds = match set.len() {
            7 if coded => set[symbols.symbol(&mut odds.intra_type_7[less][mode])],
            5 if coded => set[symbols.symbol(&mut odds.intra_type_5[less][mode])],
            16 if coded => set[symbols.symbol(&mut odds.inter_type_16[less])],
            12 if coded => set[symbols.symbol(&mut odds.inter_type_12)],
            2 if coded => set[symbols.symbol(&mut odds.inter_type_2[less])],
            _ => PLAIN,
        };
        if copied {
            self.set_type((x, y), size, kinds);
        }
        kinds
    }

    // those of a chroma transform follow from the mode, or from luma where the block is a copy
    fn chroma_type(&self, block: &Block, (x, y): (usize, usize), size: Size) -> Type {
        if block.lossless {
            return PLAIN;
        }
        let copied = block.vector.is_some();
        let kinds = if copied {
            let (half_wide, half_high) = self.sequence.subsampling;
            let row = (y << half_high).max(block.row);
            let column = (x << half_wide).max(block.column);
            self.types[row % 32 * 32 + column % 32]
        } else {
            let kind = |modes: &[usize]| {
                if modes.contains(&block.chroma_mode) {
                    Kind::Sine
                } else {
                    Kind::Cosine
                }
            };
            Type {
                down: kind(&[1, 4, 5, 8, 9, 10, 12]),
                across: kind(&[2, 4, 6, 7, 9, 11, 12]),
            }
        };
        if self.types_of(copied, size).contains(&kinds) {
            kinds
        } else {
            PLAIN
        }
    }

    // the kinds a transform of this size can have, in the order of their numbers
    fn types_of(&self, copied: bool, (wide, high): Size) -> &'static [Type] {
        let fewer = self.frame.fewer_transforms;
        match (copied, wide.min(high), wide.max(high)) {
            (_, _, 4) | (false, _, 3) => &[PLAIN],
            (false, 2, _) => &FIVE,
            (false, ..) => {
                if fewer {
                    &FIVE
                } else {
                    &SEVEN
                }
            }
            (true, _, 3) => &TWO,
            (true, ..) if fewer => &TWO,
            (true, 2, _) => &TWELVE,
            (true, ..) => &SIXTEEN,
        }
    }
}

const fn kinds(down: Kind, across: Kind) -> Type {
    Type { down, across }
}

const TWO: [Type; 2] = [kinds(Identity, Identity), PLAIN];
const FIVE: [Type; 5] = [
    kinds(Identity, Identity),
    PLAIN,
    kinds(Sine, Sine),
    kinds(Sine, Cosine),
    kinds(Cosine, Sine),
];
const SEVEN: [Type; 7] = [
    kinds(Identity, Identity),
    PLAIN,
    kinds(Cosine, Identity),
    kinds(Identity, Cosine),
    kinds(Sine, Sine),
    kinds(Sine, Cosine),
    kinds(Cosine, Sine),
];
const TWELVE: [Type; 12] = [
    kinds(Identity, Identity),
    kinds(Cosine, Identity),
    kinds(Identity, Cosine),
    PLAIN,
    kinds(Sine, Cosine),
    kinds(Cosine, Sine),
    kinds(Flipped, Cosine),
    kinds(Cosine, Flipped),
    kinds(Sine, Sine),
    kinds(Flipped, Flipped),
    kinds(Sine, Flipped),
    kinds(Flipped, Sine),
];
const SIXTEEN: [Type; 16] = [
    kinds(Identity, Identity),
    kinds(Cosine, Identity),
    kinds(Identity, Cosine),
    kinds(Sine, Identity),
    kinds(Identity, Sine),
    kinds(Flipped, Identity),
    kinds(Identity, Flipped),
    PLAIN,
    kinds(Sine, Cosine),
    kinds(Cosine, Sine),
    kinds(Flipped, Cosine),
    kinds(Cosine, Flipped),
    kinds(Sine, Sine),
    kinds(Flipped, Flipped),
    kinds(Sine, Flipped),
    kinds(Flipped, Sine),
];

// the halves of a square in both directions and of other transforms along the longer side
fn halved((wide, high): Size) -> Size {
    (
        if wide >= high {
            wide.saturating_sub(1)
        } else {
            wide
        },
        if high >= wide {
            high.saturating_sub(1)
        } else {
            high
        },
    )
}

// the palette's colors for the samples of a block in the order of its diagonals, where those
// of the samples above and to the left are the likely ones
fn read_indices<const LENGTH: usize>(
    symbols: &mut Symbols,
    odds: &mut [[u16; LENGTH]; 5],
    map: &mut [u8; 64 * 64],
    (wide, high): (usize, usize),
) {
    map[0] = symbols.below(LENGTH as u32 - 1) as u8;
    for diagonal in 1..wide + high - 1 {
        for x in (diagonal.saturating_sub(high - 1)..=diagonal.min(wide - 1)).rev() {
            let y = diagonal - x;
            let place = y * 64 + x;
            // the colors around in the order of how likely they are, and how many there are
            let (context, near, count) = if y == 0 {
                (0, [map[place - 1], 0, 0], 1)
            } else if x == 0 {
                (0, [map[place - 64], 0, 0], 1)
            } else {
                let (left, corner, above) = (map[place - 1], map[place - 65], map[place - 64]);
                if left == above && left == corner {
                    (4, [left, 0, 0], 1)
                } else if left == above {
                    (3, [left, corner, 0], 2)
                } else if left == corner {
                    (2, [left, above, 0], 2)
                } else if above == corner {
                    (2, [above, left, 0], 2)
                } else {
                    (1, [left.min(above), left.max(above), corner], 3)
                }
            };
            let number = symbols.symbol(&mut odds[context]);
            map[place] = if number < count {
                near[number]
            } else {
                // the others follow by their number
                let mut others =
                    (0..LENGTH as u8 - 1).filter(|color| !near[..count].contains(color));
                others.nth(number - count).unwrap_or(0)
            };
        }
    }
}
