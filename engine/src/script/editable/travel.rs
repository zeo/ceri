// where the caret goes from a place in an editing host, or in the page for Selection.modify
use super::*;

#[derive(Clone, Copy, PartialEq)]
enum Reach {
    Character,
    Word,
    Sentence,
    Line,
    LineEdge,
    Paragraph,
    ParagraphEdge,
    DocumentEdge,
}

// the leaves of a paragraph and where one of its places falls in their text
struct Paragraph {
    leaves: Vec<(NodeId, Flow)>,
    units: Vec<u16>,
    at: usize,
}

const OBJECT_REPLACEMENT: u16 = 0xFFFC;

impl ScriptRuntime {
    // one character or word on, over the edges of elements
    pub(super) fn step_caret(
        &mut self,
        host: NodeId,
        from: Boundary,
        forward: bool,
        word: bool,
    ) -> Boundary {
        let mut to = match self.removal(host, from, forward, word) {
            Removal::Range(range) if forward => range.end,
            Removal::Range(range) => range.start,
            Removal::Merge { lower, .. } if forward => lower,
            Removal::Merge { upper, .. } => upper,
            Removal::Nothing | Removal::Block(_) => match self.neighbor(host, from, forward).leaf {
                Some(leaf) => self.leaf_edge(leaf, !forward),
                None => from,
            },
        };
        // a word can go on in the next text of its line
        if word
            && self.is_text(to.node)
            && to.offset
                == if forward {
                    self.units(to.node).len()
                } else {
                    0
                }
            && let Neighbor {
                leaf: Some((_, Flow::Text)),
                crossed: false,
            } = self.neighbor(host, to, forward)
        {
            let paragraph = self.paragraph_around(host, from);
            let at = if forward {
                next_word_boundary(&paragraph.units, paragraph.at)
            } else {
                previous_word_boundary(&paragraph.units, paragraph.at)
            };
            to = self.place_in(&paragraph, at, forward).unwrap_or(to);
        }
        let to = self.settle(host, to);
        // going back, the caret between two texts of a line stays at the end of the first
        if !forward && self.is_text(to.node) && to.offset == 0 {
            let before = self.neighbor(host, to, false);
            if let Some(leaf) = before.leaf.filter(|leaf| leaf.1 == Flow::Text)
                && !before.crossed
            {
                return self.leaf_edge(leaf, true);
            }
        }
        to
    }

    // a line up or down as the page is laid out now, with the x the caret keeps to; past the
    // first or last line it goes to the edge of the text
    pub(super) fn step_line(
        &mut self,
        host: NodeId,
        from: Boundary,
        x: Option<f32>,
        down: bool,
    ) -> (Boundary, Option<f32>) {
        let drawn = self.caret_node(from);
        let found = self.measure().and_then(|measured| {
            let caret = measured.layout.host_caret_rect(drawn.0, drawn.1)?;
            let x = x.unwrap_or(caret.x);
            let document = self.document.borrow();
            let place = measured
                .layout
                .host_place_beside_line(&document, host, caret, x, down);
            Some((x, place))
        });
        let to = match found.and_then(|(_, place)| place) {
            Some(place) => self.settle(host, place),
            None => self.edge_place(host, down),
        };
        (to, found.map(|(x, _)| x))
    }

    pub(super) fn line_edge(&mut self, host: NodeId, from: Boundary, end: bool) -> Boundary {
        let drawn = self.caret_node(from);
        let place = self.measure().and_then(|measured| {
            let caret = measured.layout.host_caret_rect(drawn.0, drawn.1)?;
            Some(
                measured
                    .layout
                    .host_line_edge(drawn.0, caret, end)
                    .unwrap_or(from),
            )
        });
        match place {
            Some(place) => self.settle(host, place),
            None => self.edge_place(host, end),
        }
    }

    pub(super) fn edge_place(&mut self, host: NodeId, end: bool) -> Boundary {
        if end {
            self.last_place(host)
        } else {
            self.first_place(host)
        }
    }

    pub(super) fn kept_x(&self, caret: Boundary) -> Option<f32> {
        self.line_goal
            .filter(|goal| (goal.node, goal.caret) == (caret.node, caret.offset))
            .map(|goal| goal.x)
    }

    fn paragraph_around(&mut self, scope: NodeId, at: Boundary) -> Paragraph {
        let mut leaves = Vec::new();
        let mut before = 0;
        for forward in [false, true] {
            let mut from = at;
            while let Neighbor {
                leaf: Some(leaf),
                crossed: false,
            } = self.neighbor(scope, from, forward)
                && leaf.1 != Flow::Break
            {
                leaves.push(leaf);
                from = if forward {
                    self.after(leaf.0)
                } else {
                    self.before(leaf.0)
                };
            }
            if !forward {
                leaves.reverse();
                before = leaves.len();
                if self.is_text(at.node) {
                    leaves.push((at.node, Flow::Text));
                }
            }
        }
        let mut paragraph = Paragraph {
            leaves,
            units: Vec::new(),
            at: 0,
        };
        for (index, &(node, flow)) in paragraph.leaves.iter().enumerate() {
            if index == before {
                paragraph.at = paragraph.units.len() + if node == at.node { at.offset } else { 0 };
            }
            if flow == Flow::Text {
                paragraph.units.extend(self.units(node));
            } else {
                paragraph.units.push(OBJECT_REPLACEMENT);
            }
        }
        if before == paragraph.leaves.len() {
            paragraph.at = paragraph.units.len();
        }
        paragraph
    }

    fn place_in(&mut self, paragraph: &Paragraph, at: usize, forward: bool) -> Option<Boundary> {
        let mut start = 0;
        let mut found = None;
        for &(node, flow) in &paragraph.leaves {
            let length = if flow == Flow::Text {
                self.units(node).len()
            } else {
                1
            };
            if (start..=start + length).contains(&at) {
                found = Some(if flow == Flow::Text {
                    Boundary {
                        node,
                        offset: at - start,
                    }
                } else if at == start {
                    self.before(node)
                } else {
                    self.after(node)
                });
                if forward {
                    break;
                }
            }
            start += length;
        }
        found
    }

    fn paragraph_edge(&mut self, scope: NodeId, at: Boundary, end: bool) -> Boundary {
        let paragraph = self.paragraph_around(scope, at);
        let leaf = if end {
            paragraph.leaves.last()
        } else {
            paragraph.leaves.first()
        };
        match leaf {
            Some(&leaf) => self.leaf_edge(leaf, end),
            None => at,
        }
    }

    fn sentence_edge(&mut self, scope: NodeId, from: Boundary, forward: bool) -> Boundary {
        let mut from = from;
        // from the edge of a paragraph the sentence is one of the next
        if from == self.paragraph_edge(scope, from, forward) {
            from = self.step_caret(scope, from, forward, false);
        }
        let paragraph = self.paragraph_around(scope, from);
        let sentences = crate::segment::sentence_segments(&paragraph.units);
        let to = if forward {
            sentences
                .iter()
                .map(|sentence| sentence.1)
                .find(|&end| end > paragraph.at)
        } else {
            sentences
                .iter()
                .map(|sentence| sentence.0)
                .rfind(|&start| start < paragraph.at)
        };
        to.and_then(|to| self.place_in(&paragraph, to, forward))
            .unwrap_or(from)
    }

    // the same x in the paragraph above or below
    fn step_paragraph(
        &mut self,
        scope: NodeId,
        from: Boundary,
        forward: bool,
    ) -> (Boundary, Option<f32>) {
        let here = self.paragraph_edge(scope, from, false);
        let (mut at, mut x) = (from, self.kept_x(from));
        loop {
            let (next, kept) = self.step_line(scope, at, x, forward);
            let (now, then) = (self.boundary_position(at), self.boundary_position(next));
            let further = if forward { then > now } else { then < now };
            if !further || self.paragraph_edge(scope, next, false) != here {
                return (next, kept);
            }
            (at, x) = (next, kept);
        }
    }

    // Selection.modify: what it does not know it leaves alone
    pub(in crate::script) fn modify_selection(
        &mut self,
        alter: &str,
        direction: &str,
        granularity: &str,
    ) {
        let Some((anchor, focus)) = self.selection.anchor_focus() else {
            return;
        };
        let extend = match alter.to_ascii_lowercase().as_str() {
            "extend" => true,
            "move" => false,
            _ => return,
        };
        let reach = match granularity.to_ascii_lowercase().as_str() {
            "character" => Reach::Character,
            "word" => Reach::Word,
            "sentence" | "sentenceboundary" => Reach::Sentence,
            "line" => Reach::Line,
            "lineboundary" => Reach::LineEdge,
            "paragraph" => Reach::Paragraph,
            "paragraphboundary" => Reach::ParagraphEdge,
            "documentboundary" => Reach::DocumentEdge,
            _ => return,
        };
        let forward = match direction.to_ascii_lowercase().as_str() {
            "forward" => true,
            "backward" => false,
            "right" => !self.runs_right_to_left(focus.node),
            "left" => self.runs_right_to_left(focus.node),
            _ => return,
        };
        let scope = match self.editing_host(focus.node) {
            Some((host, _)) => host,
            None => {
                let document = self.document.borrow();
                let root = document.ancestors(focus.node).last().unwrap_or(focus.node);
                match document.body() {
                    Some(body) if document.shadow_host(root).is_none() => body,
                    _ => root,
                }
            }
        };
        let from = self.settle(scope, focus);
        let mut x = None;
        let to = match reach {
            Reach::Character if !extend && anchor != focus => {
                let Some(range) = self.selection.range().map(|range| range.get()) else {
                    return;
                };
                let covered = self.trimmed(scope, range);
                if forward { covered.end } else { covered.start }
            }
            Reach::Character | Reach::Word => {
                self.step_caret(scope, from, forward, reach == Reach::Word)
            }
            Reach::Sentence => self.sentence_edge(scope, from, forward),
            Reach::Line => {
                let kept = self.kept_x(focus);
                let (to, kept) = self.step_line(scope, from, kept, forward);
                x = kept;
                to
            }
            Reach::Paragraph => {
                let (to, kept) = self.step_paragraph(scope, from, forward);
                x = kept;
                to
            }
            Reach::LineEdge => self.line_edge(scope, from, forward),
            Reach::ParagraphEdge => self.paragraph_edge(scope, from, forward),
            Reach::DocumentEdge => self.edge_place(scope, forward),
        };
        self.line_goal = x.map(|x| LineGoal {
            node: to.node,
            caret: to.offset,
            x,
        });
        self.editables.typing = None;
        let selection = self.selection.clone();
        self.select_points(&selection, if extend { anchor } else { to }, to, true);
    }

    fn runs_right_to_left(&mut self, node: NodeId) -> bool {
        let element = {
            let document = self.document.borrow();
            std::iter::once(node)
                .chain(document.ancestors(node))
                .find(|&node| document.element(node).is_some())
        };
        element.is_some_and(|element| {
            self.with_computed_styles(Some(element), |stylesheet, document, state| {
                stylesheet
                    .computed_style(document, element, state)
                    .map(|(style, _)| style.rtl)
            })
            .unwrap_or(false)
        })
    }
}
