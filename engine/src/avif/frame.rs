// one coded picture: its tiles, which do not depend on each other, and what runs over all of
// them once they are decoded

use super::blocks::{Cell, Restoration, Tile};
use super::filters::{Cells, Finish, deblock};
use super::headers::{Coded, Frame, Restoring, Sequence};
use super::{error, grain};
use crate::image::ImageError;
use crate::threads::{share_out, sharers};
use std::sync::Mutex;

// the samples of a plane of whatever depth, row after row. a row has some more than it needs so
// that several at once can be read at its end
pub(super) struct Plane {
    pub(super) samples: Vec<u16>,
    pub(super) stride: usize,
}

impl Plane {
    pub(super) fn new(width: usize, height: usize) -> Self {
        let stride = width + 8;
        Self {
            samples: vec![0; stride * height],
            stride,
        }
    }

    pub(super) fn row(&self, y: usize) -> &[u16] {
        &self.samples[y * self.stride..][..self.stride]
    }

    // takes over the samples of another from its corner on
    pub(super) fn put(
        &mut self,
        other: &Plane,
        (left, top): (usize, usize),
        (width, height): (usize, usize),
    ) {
        let rows = self.samples.chunks_exact_mut(self.stride).skip(top);
        for (y, row) in rows.take(height).enumerate() {
            row[left..left + width].copy_from_slice(&other.row(y)[..width]);
        }
    }
}

// a plane of luma, and two of chroma unless it is gray
pub(super) struct Picture {
    pub(super) planes: Vec<Plane>,
    pub(super) width: usize,
    pub(super) height: usize,
    pub(super) sequence: Sequence,
}

impl Picture {
    // what pictures have to share to stand side by side
    pub(super) fn layout(&self) -> (usize, usize, u32, usize, (usize, usize)) {
        let Sequence {
            depth, subsampling, ..
        } = self.sequence;
        (
            self.width,
            self.height,
            depth,
            self.planes.len(),
            subsampling,
        )
    }
}

// what the tiles of a frame come to
struct Whole {
    planes: Vec<Plane>,
    cells: Cells,
    strengths: Vec<Option<u8>>,
    units: [Vec<Restoration>; 3],
}

impl Whole {
    fn new(sequence: &Sequence, frame: &Frame) -> Self {
        let wide = (frame.columns * 4).max(frame.shown_width.next_multiple_of(8));
        let planes = (0..sequence.planes()).map(|plane| {
            let (across, down) = sequence.shifts(plane);
            Plane::new(wide >> across, (frame.rows * 4) >> down)
        });
        Self {
            planes: planes.collect(),
            cells: Cells {
                cells: vec![Cell::default(); frame.columns * frame.rows],
                columns: frame.columns,
                rows: frame.rows,
            },
            strengths: vec![None; frame.columns.div_ceil(16) * frame.rows.div_ceil(16)],
            units: std::array::from_fn(|plane| {
                if frame.restoring[plane] == Restoring::Nothing {
                    return Vec::new();
                }
                let (columns, rows) = frame.units(plane, sequence.shifts(plane));
                vec![Restoration::Nothing; columns * rows]
            }),
        }
    }

    fn put(&mut self, tile: Tile, widens: bool) {
        let Self {
            planes,
            cells,
            strengths,
            units,
        } = self;
        let (top, left) = (tile.top, tile.left);
        for &(plane, number, unit) in &tile.units {
            units[plane][number] = unit;
        }
        if (tile.rows, tile.columns, widens) == (cells.rows, cells.columns, false) {
            (*planes, cells.cells, *strengths) = (tile.planes, tile.cells, tile.cdef);
            return;
        }
        for (plane, (whole, part)) in planes.iter_mut().zip(&tile.planes).enumerate() {
            let (across, down) = tile.sequence.shifts(plane);
            let corner = ((left * 4) >> across, (top * 4) >> down);
            whole.put(
                part,
                corner,
                ((tile.columns * 4) >> across, (tile.rows * 4) >> down),
            );
        }
        let rows = cells.cells.chunks_exact_mut(cells.columns).skip(top);
        for (row, part) in rows.zip(tile.cells.chunks_exact(tile.columns)) {
            row[left..left + tile.columns].copy_from_slice(part);
        }
        let wide = tile.columns.div_ceil(16);
        let rows = strengths
            .chunks_exact_mut(cells.columns.div_ceil(16))
            .skip(top / 16);
        for (row, part) in rows.zip(tile.cdef.chunks_exact(wide)) {
            row[left / 16..][..wide].copy_from_slice(part);
        }
    }
}

// the first picture, of a spatial layer or else of the highest an operating point takes in
pub(super) fn decode(data: &[u8], point: usize, layer: Option<u32>) -> Result<Picture, ImageError> {
    const WORTH_ONE: usize = 1 << 17;
    let Coded {
        sequence,
        frame,
        tiles,
    } = Coded::read(data, point, layer)?;
    // there is none once a tile turns out to be broken
    let whole = Mutex::new(Some(Whole::new(&sequence, &frame)));
    let threads = sharers(frame.width * frame.height, WORTH_ONE).min(tiles.len());
    share_out(tiles.iter().enumerate(), threads, |(number, data)| {
        if whole.lock().unwrap().is_none() {
            return;
        }
        let mut tile = Tile::new(&sequence, &frame, data, number);
        let decoded = tile.decode();
        let mut whole = whole.lock().unwrap();
        if let (Some(()), Some(whole)) = (decoded, &mut *whole) {
            whole.put(tile, frame.width != frame.shown_width);
        } else {
            *whole = None;
        }
    });
    let whole = whole.into_inner().unwrap();
    let Whole {
        mut planes,
        cells,
        strengths,
        units,
    } = whole.ok_or_else(|| error("a tile is broken"))?;
    deblock(&mut planes, &cells, &sequence, &frame);
    let finish = Finish {
        sequence: &sequence,
        frame: &frame,
        cells: &cells,
        strengths: &strengths,
        units: &units,
    };
    finish.finish(&mut planes);
    let (width, height) = (frame.shown_width, frame.height);
    if let Some(grain) = &frame.grain {
        grain::add(&mut planes, grain, (width, height), &sequence);
    }
    Ok(Picture {
        planes,
        width,
        height,
        sequence,
    })
}
