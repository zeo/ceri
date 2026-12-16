// document selection over rendered prose: the text a reader sees, in document
// order, with flat UTF-16 positions that map back to the DOM text nodes

use std::collections::HashSet;

use crate::dom::{Document, NodeId};
use crate::layout::{LayoutDocument, TextRun};
use crate::text::{
    next_grapheme_boundary, next_word_boundary, previous_grapheme_boundary, previous_word_boundary,
    word_at,
};

struct Segment {
    start: usize,
    end: usize,
    node_start: usize,
    box_node: NodeId,
    run: TextRun,
    // what a reader sees between it and the segment before: a space where a line wrapped
    gap: String,
}

pub(crate) struct ProseText {
    segments: Vec<Segment>,
    // rendered units with the flat position each one starts at, plus the end position
    units: Vec<u16>,
    positions: Vec<usize>,
}

impl ProseText {
    pub(crate) fn new(layout: &LayoutDocument, document: &Document) -> Self {
        let node_starts = document.text_node_offsets();
        let text = document.document_text().encode_utf16().collect::<Vec<_>>();
        let mut segments = layout
            .prose_runs()
            .into_iter()
            .filter_map(|prose| {
                let node_start = *node_starts.get(&prose.node)?;
                let start = node_start + prose.run.node_offset;
                let mut run = prose.run;
                let end = start + run.source_len;
                if let Some(kept) = text.get(start..end)
                    && run.source_len > 0
                    && run.text.trim_matches(' ').is_empty()
                {
                    run.text = String::from_utf16_lossy(kept);
                }
                let segment = Segment {
                    start,
                    end,
                    node_start,
                    box_node: prose.box_node,
                    run,
                    gap: String::new(),
                };
                Some((segment, prose.keeps_breaks))
            })
            .collect::<Vec<_>>();
        segments.sort_by_key(|(segment, _)| segment.start);
        let breaks = break_offsets(layout, document);
        for index in 1..segments.len() {
            let [(previous, _), (segment, keeps_breaks)] = &segments[index - 1..=index] else {
                continue;
            };
            let (from, to) = (previous.end, segment.start);
            let gap = if previous.box_node != segment.box_node {
                "\n".to_string()
            } else {
                let first = breaks.partition_point(|at| *at < from);
                let mut lines = breaks[first..].iter().take_while(|at| **at <= to).count();
                if *keeps_breaks && let Some(source) = text.get(from..to) {
                    lines += source
                        .iter()
                        .filter(|unit| **unit == u16::from(b'\n'))
                        .count();
                }
                if lines > 0 {
                    "\n".repeat(lines)
                } else if previous.run.y != segment.run.y && !segment.run.text.starts_with(' ') {
                    " ".to_string()
                } else {
                    String::new()
                }
            };
            segments[index].0.gap = gap;
        }
        let segments = segments
            .into_iter()
            .map(|(segment, _)| segment)
            .collect::<Vec<_>>();
        let mut units = Vec::new();
        let mut positions = Vec::new();
        let mut previous: Option<&Segment> = None;
        for segment in &segments {
            if let Some(previous) = previous
                && (segment.start > previous.end || segment.box_node != previous.box_node)
            {
                units.push(if segment.box_node == previous.box_node {
                    u16::from(b' ')
                } else {
                    u16::from(b'\n')
                });
                positions.push(previous.end);
            }
            let covered = text
                .get(segment.start..segment.end.min(text.len()))
                .unwrap_or_default();
            units.extend_from_slice(covered);
            positions.extend(segment.start..segment.start + covered.len());
            previous = Some(segment);
        }
        positions.push(previous.map(|segment| segment.end).unwrap_or_default());
        Self {
            segments,
            units,
            positions,
        }
    }

    pub(crate) fn bounds(&self) -> Option<(usize, usize)> {
        Some((self.segments.first()?.start, self.segments.last()?.end))
    }

    fn index_of(&self, position: usize) -> usize {
        self.positions
            .partition_point(|&start| start < position)
            .min(self.units.len())
    }

    fn position_at(&self, index: usize) -> usize {
        self.positions[index.min(self.positions.len() - 1)]
    }

    pub(crate) fn step_character(&self, position: usize, forward: bool) -> usize {
        let index = self.index_of(position);
        let next = if forward {
            next_grapheme_boundary(&self.units, index)
        } else {
            previous_grapheme_boundary(&self.units, index)
        };
        self.position_at(next)
    }

    pub(crate) fn step_word(&self, position: usize, forward: bool) -> usize {
        let index = self.index_of(position);
        self.position_at(if forward {
            next_word_boundary(&self.units, index)
        } else {
            previous_word_boundary(&self.units, index)
        })
    }

    // the start or end of the visual line that holds the position
    pub(crate) fn line_edge(&self, position: usize, forward: bool) -> usize {
        // a position shared by two lines belongs to the one that starts there
        let Some(holder) = self
            .segments
            .iter()
            .find(|segment| segment.start <= position && position < segment.end)
            .or_else(|| {
                self.segments
                    .iter()
                    .find(|segment| segment.start <= position && position <= segment.end)
            })
            .or_else(|| {
                self.segments
                    .iter()
                    .rev()
                    .find(|segment| segment.start <= position)
            })
        else {
            return position;
        };
        let line = self
            .segments
            .iter()
            .filter(|segment| segment.box_node == holder.box_node && segment.run.y == holder.run.y);
        if forward {
            line.map(|segment| segment.end).max().unwrap_or(position)
        } else {
            line.map(|segment| segment.start).min().unwrap_or(position)
        }
    }

    // the block of text a triple click selects: every run laid out in the same box
    pub(crate) fn block_around(&self, position: usize) -> Option<(usize, usize)> {
        let holder = self
            .segments
            .iter()
            .find(|segment| segment.start <= position && position <= segment.end)?;
        let block = self
            .segments
            .iter()
            .filter(|segment| segment.box_node == holder.box_node);
        let start = block.clone().map(|segment| segment.start).min()?;
        let end = block.map(|segment| segment.end).max()?;
        Some((start, end))
    }

    // the rendered text between two flat positions, with a line break between blocks
    // and a space where a line wrapped
    pub(crate) fn text_between(&self, start: usize, end: usize) -> String {
        let mut output = String::new();
        for segment in &self.segments {
            if segment.end < start || segment.start > end {
                continue;
            }
            let continued = start < segment.node_start;
            let local_start = start.saturating_sub(segment.node_start);
            let local_end = end.saturating_sub(segment.node_start);
            let Some((from, to)) = segment
                .run
                .selected_units(local_start, local_end, continued)
            else {
                continue;
            };
            let units = segment.run.text.encode_utf16().collect::<Vec<_>>();
            if !output.is_empty() {
                output.push_str(&segment.gap);
            }
            output.push_str(&String::from_utf16_lossy(&units[from..to]));
        }
        output
    }
}

// where each br that has a box falls in the document's text
fn break_offsets(layout: &LayoutDocument, document: &Document) -> Vec<usize> {
    let mut rendered = HashSet::new();
    let mut boxes = vec![&layout.root];
    while let Some(layout_box) = boxes.pop() {
        if layout_box.tag == "br" {
            rendered.insert(layout_box.node);
        }
        boxes.extend(layout_box.children.iter().map(|child| &**child));
    }
    let mut offsets = Vec::new();
    let mut position = 0;
    for node in document.descendants(document.root()) {
        if let Some(text) = document.text(node) {
            position += text.encode_utf16().count();
        } else if rendered.contains(&node) {
            offsets.push(position);
        }
    }
    offsets
}

// the word around a node offset, as flat positions
pub(crate) fn word_around(
    document: &Document,
    node: NodeId,
    offset: usize,
) -> Option<(usize, usize)> {
    let node_start = document.node_text_offset(node)?;
    let units = document
        .character_data(node)?
        .encode_utf16()
        .collect::<Vec<_>>();
    let (start, end) = word_at(&units, offset);
    Some((node_start + start, node_start + end))
}
