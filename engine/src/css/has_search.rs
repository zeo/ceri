// finds what answers a :has() below an element. a page with many such rules asks that of
// thousands of its elements, and one look through the document does for them all

use super::*;
use lookup::Lookup;

impl RelativeSelector {
    // whether what answers it can be anywhere below the element asked
    fn looks_below(&self) -> bool {
        match self.combinator {
            Combinator::Descendant => true,
            Combinator::Child => self.selector.parts.iter().skip(1).any(|part| {
                matches!(
                    part.combinator,
                    Some(Combinator::Child | Combinator::Descendant)
                )
            }),
            Combinator::NextSibling | Combinator::SubsequentSibling => false,
        }
    }
}

pub(super) struct Search<'a> {
    document: &'a Document,
    state: &'a StyleState,
    anchors: &'a [&'a HasAnchor],
    // what the arguments end at, for the anchors of the sheet and for those of the browser's own
    // after them
    ends: [(&'a Lookup, usize); 2],
    // how many nodes were gone through one by one
    passed: usize,
    order: Option<Order>,
}

// the elements in the order of the tree
struct Order {
    elements: Vec<NodeId>,
    // by the number of a node its place among them, and the one after all that is below it
    spans: Vec<(u32, u32)>,
    // by the place of the anchor
    ends: Vec<Ends>,
}

// the places of the elements that the argument of an anchor can end at
enum Ends {
    Known(Vec<u32>),
    // not looked for yet, and how many elements were gone through for want of them
    Passed(usize),
}

impl<'a> Search<'a> {
    pub(super) fn new(
        document: &'a Document,
        state: &'a StyleState,
        anchors: &'a [&'a HasAnchor],
        ends: [(&'a Lookup, usize); 2],
    ) -> Self {
        Self {
            document,
            state,
            anchors,
            ends,
            passed: 0,
            order: None,
        }
    }

    // the first element that answers the one asked
    pub(super) fn found(&mut self, index: usize, asked: NodeId) -> Option<NodeId> {
        let relative = &self.anchors[index].relative;
        if relative.looks_below() {
            self.first(index, asked, (asked, false))
        } else {
            relative.found_from_anchor(self.document, asked, self.state)
        }
    }

    // the first that does among a node and those below it
    pub(super) fn found_within(
        &mut self,
        index: usize,
        asked: NodeId,
        branch: NodeId,
    ) -> Option<NodeId> {
        self.first(index, asked, (branch, true))
    }

    fn first(
        &mut self,
        index: usize,
        asked: NodeId,
        (branch, itself): (NodeId, bool),
    ) -> Option<NodeId> {
        // going through as many nodes as the document has this often takes as long as putting
        // them in order
        const OFTEN: usize = if cfg!(feature = "recheck") { 0 } else { 4 };
        let (document, state) = (self.document, self.state);
        let relative = &self.anchors[index].relative;
        let answers = |&node: &NodeId| relative.holds_for(node, document, asked, state);
        let among = || {
            let first = itself.then_some(branch);
            first.into_iter().chain(document.descendants(branch))
        };
        if self.passed >= OFTEN * document.node_count() {
            let order = (self.order)
                .get_or_insert_with(|| Order::of(document, self.anchors.len(), self.ends));
            if let Some((from, to)) = order.span(branch) {
                let from = if itself { from } else { from + 1 };
                let fits = |node| {
                    let last = relative.selector.parts.last();
                    last.zip(document.element(node))
                        .is_some_and(|(last, element)| {
                            last.compound.matches(element, document, node, state)
                        })
                };
                let found = order.first(index, (from, to), fits, answers);
                if cfg!(feature = "recheck") {
                    assert_eq!(
                        found,
                        among().find(answers),
                        "a :has() was answered otherwise"
                    );
                }
                return found;
            }
        }
        among().inspect(|_| self.passed += 1).find(answers)
    }
}

impl Order {
    fn of(document: &Document, anchors: usize, lookups: [(&Lookup, usize); 2]) -> Self {
        crate::profile::count("style: document put in order for :has()");
        let mut ends = Vec::new();
        ends.resize_with(anchors, || Ends::Known(Vec::new()));
        for (lookup, first) in lookups {
            for &index in lookup.untold() {
                ends[first + index] = Ends::Passed(0);
            }
        }
        let mut order = Self {
            elements: Vec::new(),
            spans: Vec::new(),
            ends,
        };
        for node in document.descendants(document.root()) {
            let Some(element) = document.element(node) else {
                continue;
            };
            crate::host::between::pause();
            let place = order.elements.len() as u32;
            order.elements.push(node);
            let number = node.index();
            if order.spans.len() <= number {
                order.spans.resize(number + 1, (0, 0));
            }
            order.spans[number] = (place, place + 1);
            for (lookup, first) in lookups {
                lookup.each_told(element, |index| {
                    if let Ends::Known(ends) = &mut order.ends[first + index] {
                        ends.push(place);
                    }
                });
            }
        }
        for &node in order.elements.iter().rev() {
            let end = order.spans[node.index()].1;
            if let Some(above) = document.parent_element(node) {
                let span = &mut order.spans[above.index()];
                span.1 = span.1.max(end);
            }
        }
        order
    }

    // where an element and those below it are, unless it stands in another tree
    fn span(&self, node: NodeId) -> Option<(u32, u32)> {
        let &span = self.spans.get(node.index())?;
        (self.elements.get(span.0 as usize) == Some(&node)).then_some(span)
    }

    // the first in the span that answers, of those that fit the end of the argument
    fn first(
        &mut self,
        index: usize,
        (from, to): (u32, u32),
        fits: impl Fn(NodeId) -> bool,
        answers: impl Fn(&NodeId) -> bool,
    ) -> Option<NodeId> {
        let Self { elements, ends, .. } = self;
        let ends = &mut ends[index];
        if let Ends::Passed(passed) = ends {
            if *passed < elements.len() {
                let mut branch = elements[from as usize..to as usize].iter().copied();
                return branch.by_ref().inspect(|_| *passed += 1).find(answers);
            }
            let places = (0..).zip(&*elements);
            let fitting = places.filter(|&(_, &node)| {
                crate::host::between::pause();
                fits(node)
            });
            *ends = Ends::Known(fitting.map(|(place, _)| place).collect());
        }
        let Ends::Known(ends) = ends else {
            return None;
        };
        let first = ends.partition_point(|&at| at < from);
        let within = ends[first..].iter().take_while(|&&at| at < to);
        let mut within = within.map(|&at| elements[at as usize]);
        within.find(answers)
    }
}
