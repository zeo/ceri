// which children a selector sees otherwise once one beside them changed, came or went

use super::*;
use crate::dom::{ChildMove, ElementKind};

// what a compound asks of the place of an element among its siblings
#[derive(Clone, Copy, Debug)]
pub(super) enum Ask {
    First,
    Last,
    Only,
    FirstOfType,
    LastOfType,
    OnlyOfType,
    Nth(NthPattern),
    NthLast(NthPattern),
    NthOfType(NthPattern),
    NthLastOfType(NthPattern),
    // the one before it, or the few before it
    Previous(usize),
    // any before it, as after a ~ and for the of in :nth-child()
    Before,
    // any after it
    After,
    // what else stands anywhere around it
    Anything,
}

impl Ask {
    pub(super) fn of(class: &PseudoClass) -> Option<Self> {
        Some(match class {
            PseudoClass::FirstChild => Self::First,
            PseudoClass::LastChild => Self::Last,
            PseudoClass::OnlyChild => Self::Only,
            PseudoClass::FirstOfType => Self::FirstOfType,
            PseudoClass::LastOfType => Self::LastOfType,
            PseudoClass::OnlyOfType => Self::OnlyOfType,
            PseudoClass::NthChild(pattern, of) if of.is_empty() => Self::Nth(*pattern),
            PseudoClass::NthLastChild(pattern, of) if of.is_empty() => Self::NthLast(*pattern),
            PseudoClass::NthChild(_, of) | PseudoClass::NthLastChild(_, of)
                if of.iter().any(asks_around) =>
            {
                Self::Anything
            }
            PseudoClass::NthChild(..) => Self::Before,
            PseudoClass::NthLastChild(..) => Self::After,
            PseudoClass::NthOfType(pattern) => Self::NthOfType(*pattern),
            PseudoClass::NthLastOfType(pattern) => Self::NthLastOfType(*pattern),
            _ => return None,
        })
    }

    // whether the answer for the child at this place hangs on a child whose attributes changed,
    // by the first and the last place of one
    fn hears_of(self, at: usize, (first, last): (usize, usize)) -> bool {
        match self {
            Self::Previous(few) => first < at && last + few >= at,
            Self::Before => first < at,
            Self::After => last > at,
            Self::Anything => true,
            _ => false,
        }
    }

    fn differs(self, was: &Place, is: &Place) -> bool {
        let nth = |pattern: NthPattern, was: usize, is: usize| {
            was != is && pattern.matches(was as i32 + 1) != pattern.matches(is as i32 + 1)
        };
        let first = |was: usize, is: usize| (was == 0) != (is == 0);
        let only = |was: [usize; 2], is: [usize; 2]| (was == [0, 0]) != (is == [0, 0]);
        match self {
            Self::First => first(was.before, is.before),
            Self::Last => first(was.after, is.after),
            Self::Only => only([was.before, was.after], [is.before, is.after]),
            Self::FirstOfType => first(was.alike_before, is.alike_before),
            Self::LastOfType => first(was.alike_after, is.alike_after),
            Self::OnlyOfType => only(
                [was.alike_before, was.alike_after],
                [is.alike_before, is.alike_after],
            ),
            Self::Nth(pattern) => nth(pattern, was.before, is.before),
            Self::NthLast(pattern) => nth(pattern, was.after, is.after),
            Self::NthOfType(pattern) => nth(pattern, was.alike_before, is.alike_before),
            Self::NthLastOfType(pattern) => nth(pattern, was.alike_after, is.alike_after),
            // told by the lists the places are in
            Self::Previous(_) | Self::Before | Self::After | Self::Anything => false,
        }
    }
}

// how many elements stand around one among its siblings
#[derive(Clone, Copy, Debug, Default)]
struct Place {
    before: usize,
    after: usize,
    alike_before: usize,
    alike_after: usize,
}

// whether it asks of an element more than its own name and attributes
pub(super) fn asks_around(selector: &Selector) -> bool {
    match &selector.parts[..] {
        [part] => part.compound.asks_around() != Around::Nothing,
        _ => true,
    }
}

type Child = (NodeId, ElementKind);

fn places(children: &[Child]) -> Vec<Place> {
    let mut alike: HashMap<ElementKind, usize> = HashMap::default();
    let mut places: Vec<Place> = (children.iter().enumerate())
        .map(|(before, (_, kind))| {
            let alike = alike.entry(*kind).or_default();
            *alike += 1;
            Place {
                before,
                after: children.len() - 1 - before,
                alike_before: *alike - 1,
                alike_after: 0,
            }
        })
        .collect();
    for (place, (_, kind)) in places.iter_mut().zip(children) {
        place.alike_after = alike[kind] - 1 - place.alike_before;
    }
    places
}

// the element children of a parent as they were and as they are
struct Relisted {
    was: Vec<Child>,
    is: Vec<Child>,
    places_then: Vec<Place>,
    places_now: Vec<Place>,
    // how many stand at the start and at the end of both
    head: usize,
    tail: usize,
    then: HashMap<NodeId, usize>,
}

impl Relisted {
    // none where the moves do not lead back from the list as it is
    fn new(document: &Document, parent: NodeId, moves: &[&ChildMove]) -> Option<Self> {
        let kind = |node: NodeId| document.element(node).map(ElementKind::of);
        let now = document.children(parent).iter();
        let now: Vec<_> = now.map(|&node| (node, kind(node))).collect();
        let mut then = now.clone();
        for moved in moves {
            if !moved.came {
                if moved.index > then.len() {
                    return None;
                }
                then.insert(moved.index, (moved.child, moved.kind));
            } else if then.get(moved.index).map(|(node, _)| *node) == Some(moved.child) {
                then.remove(moved.index);
            } else {
                return None;
            }
        }
        let elements = |children: Vec<(NodeId, Option<ElementKind>)>| -> Vec<Child> {
            let elements = children.into_iter();
            elements
                .filter_map(|(node, kind)| Some((node, kind?)))
                .collect()
        };
        let (was, is) = (elements(then), elements(now));
        let same = |(a, b): &(&Child, &Child)| a.0 == b.0;
        Some(Self {
            head: was.iter().zip(&is).take_while(same).count(),
            tail: (was.iter().rev())
                .zip(is.iter().rev())
                .take_while(same)
                .count(),
            then: (was.iter().enumerate())
                .map(|(at, &(node, _))| (node, at))
                .collect(),
            places_then: places(&was),
            places_now: places(&is),
            was,
            is,
        })
    }

    // whether the compound may answer otherwise for the child that stands here now; one that
    // came is matched anew whatever it asks
    fn differs(&self, asks: &[Ask], now: usize) -> bool {
        let Some(&then) = self.then.get(&self.is[now].0) else {
            return true;
        };
        asks.iter().any(|&ask| match ask {
            Ask::Previous(few) => {
                let was = &self.was[then.saturating_sub(few)..then];
                let is = &self.is[now.saturating_sub(few)..now];
                !was.iter()
                    .map(|child| child.0)
                    .eq(is.iter().map(|child| child.0))
            }
            Ask::Anything => true,
            Ask::Before => now > self.head || then != now,
            Ask::After => {
                let (then, now) = (self.was.len() - then, self.is.len() - now);
                then != now || now > self.tail + 1
            }
            ask => ask.differs(&self.places_then[then], &self.places_now[now]),
        })
    }
}

// what was written of the siblings of some elements
pub(super) struct SiblingWrites<'a, Changes> {
    pub(super) changes: Changes,
    // those whose text or style attribute was
    pub(super) subjects: &'a [NodeId],
    // the elements that gained or lost children, after the stamp
    pub(super) relisted: &'a [NodeId],
    pub(super) since: u64,
}

impl Stylesheet {
    // calls back with each element that a compound may match otherwise for what is beside it,
    // until the answer for that element is that it is enough
    pub(super) fn each_restyled_sibling<'a, 'b>(
        &'a self,
        ua: &'a Self,
        document: &Document,
        written: SiblingWrites<'_, impl Iterator<Item = (NodeId, &'b [String])>>,
        mut restyled: impl FnMut(NodeId, &'a SiblingUse) -> std::ops::ControlFlow<()>,
    ) {
        let uses: Vec<&SiblingUse> = self.sibling_uses().chain(ua.sibling_uses()).collect();
        if uses.is_empty() {
            return;
        }
        let first_of_ua = self.sibling_uses().count();
        let lookups = [(self, 0), (ua, first_of_ua)].map(|(sheet, first)| {
            let of = || lookup::Lookup::of_siblings(sheet.sibling_uses());
            (sheet.indexes.siblings.get_or_init(of), first)
        });
        let mut moves: Option<HashMap<NodeId, Vec<&ChildMove>>> = None;
        if !written.relisted.is_empty()
            && let Some(moved) = document.child_moves_since(written.since)
        {
            let by_parent = moves.insert(HashMap::default());
            for moved in moved {
                by_parent.entry(moved.parent).or_default().push(moved);
            }
        }
        for &parent in written.relisted {
            if !document.is_connected(parent) {
                continue;
            }
            let moved = moves.as_ref().map(|moves| moves.get(&parent));
            let relisted = match moved {
                // only text came or went
                Some(None) => continue,
                Some(Some(moved)) => Relisted::new(document, parent, moved),
                None => None,
            };
            for (at, child) in document.element_children(parent).enumerate() {
                let Some(element) = document.element(child) else {
                    continue;
                };
                let mut fitting = Vec::new();
                for (lookup, first) in lookups {
                    lookup.each_for(element, |index| fitting.push(uses[first + index]));
                }
                for used in fitting.into_iter().filter(|used| used.fit.fits(element)) {
                    let differs = |lists: &Relisted| lists.differs(&used.asks, at);
                    if relisted.as_ref().is_none_or(differs) && restyled(child, used).is_break() {
                        break;
                    }
                }
            }
        }
        // gathered per parent, so writes to all of its children stay linear, with the places of
        // the first and the last child each compound is asked for
        type Asked = HashMap<usize, (usize, usize)>;
        let mut parents: HashMap<NodeId, (HashMap<NodeId, usize>, Asked)> = HashMap::default();
        let mut ask = |node: NodeId, asking: &[usize]| {
            let several = |&parent: &NodeId| document.children(parent).len() > 1;
            let Some(parent) = document.parent(node).filter(several) else {
                return;
            };
            if asking.is_empty() {
                return;
            }
            let (places, asked) = parents.entry(parent).or_insert_with(|| {
                let children = document.element_children(parent).enumerate();
                (
                    children.map(|(at, child)| (child, at)).collect(),
                    Asked::default(),
                )
            });
            let Some(&at) = places.get(&node) else {
                return;
            };
            for &index in asking {
                let (first, last) = asked.entry(index).or_insert((at, at));
                *first = at.min(*first);
                *last = at.max(*last);
            }
        };

        // elements made alike change alike
        let mut reading: HashMap<&[String], Vec<usize>> = HashMap::default();
        for (node, changed) in written.changes {
            let reading = reading.entry(changed).or_insert_with(|| {
                let keys = Changed::of(changed);
                let of = |(lookup, first): (&lookup::Lookup, usize)| {
                    let found = lookup.reading(&keys).map(|index| first + index);
                    found.collect::<Vec<_>>()
                };
                lookups.into_iter().flat_map(of).collect()
            });
            ask(node, reading);
        }
        if !written.subjects.is_empty() {
            let unversioned: Vec<usize> = (0..uses.len())
                .filter(|&index| uses[index].unversioned)
                .collect();
            for &node in written.subjects {
                ask(node, &unversioned);
            }
        }
        for (parent, (_, asked)) in parents {
            if !document.is_connected(parent) {
                continue;
            }
            for (at, child) in document.element_children(parent).enumerate() {
                let Some(element) = document.element(child) else {
                    continue;
                };
                for (&index, &span) in &asked {
                    let used = uses[index];
                    if used.asks.iter().any(|ask| ask.hears_of(at, span))
                        && used.fit.fits(element)
                        && restyled(child, used).is_break()
                    {
                        break;
                    }
                }
            }
        }
    }
}
