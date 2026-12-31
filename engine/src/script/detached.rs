// frees detached trees that nothing but their own scripts refer to. every wrapper is a root
// while its node exists, so a removed element whose listener or property leads back to it
// would otherwise stay for as long as the page does

use super::*;
use heap::Tracer;
use std::rc::Weak;

// collections tried for one set of trees, each leaving out the trees the last one found held
const ATTEMPTS: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    // following what the page itself holds; a tree met here is kept
    Reach,
    // following what only the trees left over hold, and counting their references to each other
    Count,
    // the counts are done, so a tree met now makes them worthless
    Closed,
}

struct Tree {
    root: NodeId,
    handles: Vec<Weak<NodeHandle>>,
    listeners: Vec<(ListenerTarget, Vec<events::Listener>)>,
    handlers: Vec<((ListenerTarget, String), Value)>,
    attribute_handlers: Vec<((NodeId, String), (String, Value))>,
    // what getContext answered for its canvases
    contexts: Vec<ObjectHandle>,
    reached: bool,
}

pub(super) struct Detached {
    stage: Stage,
    trees: Vec<Tree>,
    // the tree of each handle, by the handle's address
    tree_of: HashMap<usize, usize>,
    // the tree of each node
    owner: HashMap<NodeId, usize>,
    waiting: Vec<usize>,
    // where each counted reference is stored, so that none counts twice
    places: HashSet<usize>,
    counts: HashMap<usize, usize>,
    disturbed: bool,
    // the roots nothing outside refers to, and those something out of the tracer's sight holds
    free: Vec<NodeId>,
    stuck: Vec<NodeId>,
}

fn address(handle: &ElementHandle) -> usize {
    Rc::as_ptr(handle) as usize
}

impl Detached {
    pub(super) fn holds(&self, handle: &ElementHandle) -> bool {
        self.tree_of.contains_key(&address(handle))
    }

    pub(super) fn is_waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    fn holds_node(&self, node: NodeId) -> bool {
        self.owner.contains_key(&node)
    }

    // a reference the tracer came across; `stored` when it is one that lives in the heap
    pub(super) fn meet(&mut self, handle: &ElementHandle, stored: bool) {
        let Some(&index) = self.tree_of.get(&address(handle)) else {
            return;
        };
        if self.trees[index].reached {
            return;
        }
        match self.stage {
            Stage::Reach => {
                self.trees[index].reached = true;
                self.waiting.push(index);
            }
            Stage::Count => {
                if stored && self.places.insert(std::ptr::from_ref(handle) as usize) {
                    *self.counts.entry(address(handle)).or_default() += 1;
                }
            }
            Stage::Closed => self.disturbed = true,
        }
    }

    // whether a weak table keeps the value it has for this node
    fn keeps_entry(&self, handle: &ElementHandle) -> bool {
        self.stage != Stage::Reach
            || self
                .tree_of
                .get(&address(handle))
                .is_some_and(|&index| self.trees[index].reached)
    }

    // judges the trees left over, before anything they hold is swept, and gives the handles
    // about to go for the weak tables that have entries for them
    pub(super) fn settle(&mut self) -> HashSet<usize> {
        let mut doomed = HashSet::default();
        if self.stage != Stage::Closed || self.disturbed {
            return doomed;
        }
        for tree in self.trees.iter().filter(|tree| !tree.reached) {
            let alone = tree.handles.iter().all(|handle| {
                let counted = self.counts.get(&(handle.as_ptr() as usize));
                // the runtime's own table holds the other one
                handle.strong_count() == 1 + counted.copied().unwrap_or(0)
            });
            if alone {
                self.free.push(tree.root);
            } else {
                self.stuck.push(tree.root);
            }
        }
        // a tree that stays may lead to any of the others
        if !self.stuck.is_empty() {
            self.free.clear();
            return doomed;
        }
        for tree in self.trees.iter().filter(|tree| !tree.reached) {
            doomed.extend(tree.handles.iter().map(|handle| handle.as_ptr() as usize));
        }
        doomed
    }
}

impl Tracer {
    #[cold]
    #[inline(never)]
    pub(super) fn meet_detached(&mut self, handle: &ElementHandle, stored: bool) {
        if let Some(detached) = &mut self.detached {
            detached.meet(handle, stored);
        }
    }

    pub(super) fn defers_node(&self, node: NodeId) -> bool {
        self.detached
            .as_ref()
            .is_some_and(|detached| detached.holds_node(node))
    }

    // whether a weak table's entry for this node waits until its tree is known to stay
    pub(super) fn defers_entry(&self, handle: &ElementHandle) -> bool {
        self.detached
            .as_ref()
            .is_some_and(|detached| detached.holds(handle))
    }

    pub(super) fn keeps_deferred_entry(&self, handle: &ElementHandle) -> bool {
        self.detached
            .as_ref()
            .is_some_and(|detached| detached.holds(handle) && detached.keeps_entry(handle))
    }

    // follows what the trees met so far hold
    pub(super) fn trace_waiting_trees(&mut self) -> bool {
        let Some(waiting) = self
            .detached
            .as_mut()
            .map(|detached| std::mem::take(&mut detached.waiting))
        else {
            return false;
        };
        for &index in &waiting {
            let Some(detached) = &mut self.detached else {
                break;
            };
            let tree = &mut detached.trees[index];
            let handles = std::mem::take(&mut tree.handles);
            let contexts = std::mem::take(&mut tree.contexts);
            let listeners = std::mem::take(&mut tree.listeners);
            let handlers = std::mem::take(&mut tree.handlers);
            let attribute_handlers = std::mem::take(&mut tree.attribute_handlers);
            for handle in handles.iter().filter_map(Weak::upgrade) {
                self.mark_object(handle.object.clone());
            }
            for context in contexts {
                self.mark_object(context);
            }
            for listener in listeners.iter().flat_map(|(_, listeners)| listeners) {
                listener.trace(self);
            }
            for (_, value) in &handlers {
                self.trace_value(value);
            }
            for (_, (_, value)) in &attribute_handlers {
                self.trace_value(value);
            }
            if let Some(detached) = &mut self.detached {
                let tree = &mut detached.trees[index];
                tree.handles = handles;
                tree.listeners = listeners;
                tree.handlers = handlers;
                tree.attribute_handlers = attribute_handlers;
            }
        }
        !waiting.is_empty()
    }

    // follows the trees whose wrappers were reached without their nodes, which stay whole
    // then, and answers whether there were any
    pub(super) fn follow_met_trees(&mut self) -> bool {
        let Some(detached) = &self.detached else {
            return false;
        };
        let met: Vec<_> = (detached.trees.iter().enumerate())
            .filter(|(_, tree)| {
                !tree.reached
                    && tree
                        .handles
                        .iter()
                        .filter_map(Weak::upgrade)
                        .any(|handle| self.is_object_marked(handle.object.downgrade()))
            })
            .map(|(index, _)| index)
            .collect();
        if met.is_empty() {
            return false;
        }
        if let Some(detached) = &mut self.detached {
            for &index in &met {
                detached.trees[index].reached = true;
            }
            detached.waiting.extend(met);
        }
        self.mark_reachable();
        true
    }

    // once everything the page holds is marked: counts what the trees left over hold
    pub(super) fn count_detached(&mut self) -> bool {
        let Some(detached) = &mut self.detached else {
            return false;
        };
        detached.stage = Stage::Count;
        detached.waiting = (0..detached.trees.len())
            .filter(|&index| !detached.trees[index].reached)
            .collect();
        self.mark_reachable();
        true
    }

    pub(super) fn close_detached(&mut self) {
        if let Some(detached) = &mut self.detached {
            detached.stage = Stage::Closed;
        }
    }
}

impl ScriptRuntime {
    // frees what a long run of microtasks has let go of, which otherwise waits for its end.
    // only for points where no change to the page is still to be reported, as those name
    // their nodes without holding them
    pub(super) fn relieve_memory(&mut self) {
        if !self.outermost() {
            return;
        }
        let crowded = self.document.borrow().node_count() >= self.node_ceiling;
        if !crowded {
            if heap::gc_due(self.heap_id) {
                self.collect_and_release();
            }
            return;
        }
        let held = heap::held_bytes();
        let mut cleared = self.collect_garbage();
        self.prune_event_targets();
        self.orphan_recheck_at = 0;
        self.collect_detached_nodes();
        cleared += self.free_unreached_trees();
        let nodes = self.document.borrow().node_count();
        self.node_ceiling = nodes + (nodes / 2).max(NODE_HEADROOM);
        if cleared >= 32_768 || held.saturating_sub(heap::held_bytes()) >= 32 << 20 {
            crate::release_memory();
        }
    }

    // nodes something still works on without holding their handle
    pub(super) fn busy_nodes(&self) -> HashSet<NodeId> {
        let mut busy = self
            .document
            .borrow()
            .range_nodes()
            .into_iter()
            .collect::<HashSet<_>>();
        busy.extend(self.awaiting.iter().filter_map(ahead::Awaiting::node));
        busy.extend(self.apart.iter().filter_map(netfetch::ApartFetch::node));
        busy.extend(self.pictures.nodes());
        let tasks = self.tasks.iter().map(|task| &task.callback);
        let microtasks = self.microtasks.iter().map(|task| &task.callback);
        for callback in tasks.chain(microtasks) {
            if let Value::Builtin(b) = callback
                && let Builtin::Native(native) = b.as_ref()
            {
                match &**native {
                    Native::ImageDeliver(node, _)
                    | Native::MediaLoad(node, _)
                    | Native::TrackLoad(node)
                    | Native::DialogClose(node)
                    | Native::Toggle(node)
                    | Native::FieldSelected(node)
                    | Native::ScriptElement(node) => {
                        busy.insert(*node);
                    }
                    Native::AsyncScript(script) => {
                        busy.insert(script.node);
                    }
                    Native::MediaCue(cue) => {
                        busy.insert(cue.0);
                    }
                    _ => {}
                }
            }
        }
        for world in &self.content_worlds {
            let _heap = heap::enter(world.runtime.heap_id);
            busy.extend(world.runtime.busy_nodes());
            busy.extend(world.runtime.content_images.iter().copied());
            busy.extend(
                world
                    .runtime
                    .content_insertions
                    .iter()
                    .map(|(node, _)| *node),
            );
            busy.extend(
                world
                    .runtime
                    .node_handles
                    .borrow()
                    .iter()
                    .filter_map(|(&node, handle)| (Rc::strong_count(handle) > 1).then_some(node)),
            );
        }
        busy
    }

    fn free_unreached_trees(&mut self) -> usize {
        if self.nested_runs != 0 || self.is_content_script || !self.content_worlds.is_empty() {
            return 0;
        }
        let mut busy = self.busy_nodes();
        // a picture loading or a sound playing goes on, and its events are still to come
        busy.extend(self.loading_images());
        busy.extend(self.media.nodes());
        let mut held = HashSet::default();
        for _ in 0..ATTEMPTS {
            let Some(detached) = self.set_apart(&busy, &held) else {
                return 0;
            };
            let mut detached = self.collect_around(detached);
            let free = std::mem::take(&mut detached.free);
            let stuck = std::mem::take(&mut detached.stuck);
            self.put_back(detached);
            if stuck.is_empty() {
                if free.is_empty() {
                    return 0;
                }
                let mut freed = Vec::new();
                {
                    let mut document = self.document.borrow_mut();
                    for &root in &free {
                        freed.extend(document.free_tree(root));
                    }
                }
                self.forget_nodes(&freed);
                let free = free.into_iter().collect::<HashSet<_>>();
                self.retained_orphans.retain(|root| !free.contains(root));
                return self.collect_garbage();
            }
            held.extend(stuck);
        }
        0
    }

    // the detached trees that may go, with everything that makes the runtime hold them
    fn set_apart(&mut self, busy: &HashSet<NodeId>, held: &HashSet<NodeId>) -> Option<Detached> {
        let mut trees = Vec::new();
        let mut tree_of = HashMap::default();
        let mut owner = HashMap::default();
        {
            let document = self.document.borrow();
            let handles = self.node_handles.borrow();
            let mut seen = HashSet::default();
            for &root in &self.retained_orphans {
                if held.contains(&root)
                    || !document.contains(root)
                    || root == document.root()
                    || document.parent(root).is_some()
                    || !seen.insert(root)
                {
                    continue;
                }
                let nodes = document.subtree(root);
                if nodes.iter().any(|node| busy.contains(node)) {
                    continue;
                }
                let index = trees.len();
                let mut own = Vec::new();
                for &node in &nodes {
                    owner.insert(node, index);
                    if let Some(handle) = handles.get(&node) {
                        tree_of.insert(address(handle), index);
                        own.push(Rc::downgrade(handle));
                    }
                }
                trees.push(Tree {
                    root,
                    handles: own,
                    listeners: Vec::new(),
                    handlers: Vec::new(),
                    attribute_handlers: Vec::new(),
                    contexts: {
                        let mut contexts = self.contexts_of(&nodes);
                        if !self.adopted_sheets.is_empty() {
                            contexts.extend(
                                nodes
                                    .iter()
                                    .filter_map(|node| self.adopted_sheets.get(node)?.proxy()),
                            );
                        }
                        contexts
                    },
                    reached: false,
                });
            }
        }
        // a few are not worth a collection of their own
        if owner.len() < 4_096 {
            return None;
        }
        let tree_at = |target: &ListenerTarget| match target {
            ListenerTarget::Node(node) => owner.get(node).copied(),
            _ => None,
        };
        for (target, listeners) in self
            .event_listeners
            .extract_if(|target, _| tree_at(target).is_some())
        {
            if let Some(index) = tree_at(&target) {
                trees[index].listeners.push((target, listeners));
            }
        }
        for (key, handler) in self
            .event_handlers
            .extract_if(|(target, _), _| tree_at(target).is_some())
        {
            if let Some(index) = tree_at(&key.0) {
                trees[index].handlers.push((key, handler));
            }
        }
        for (key, handler) in self
            .attribute_handlers
            .extract_if(|(node, _), _| owner.contains_key(node))
        {
            trees[owner[&key.0]].attribute_handlers.push((key, handler));
        }
        Some(Detached {
            stage: Stage::Reach,
            trees,
            tree_of,
            owner,
            waiting: Vec::new(),
            places: HashSet::default(),
            counts: HashMap::default(),
            disturbed: false,
            free: Vec::new(),
            stuck: Vec::new(),
        })
    }

    fn put_back(&mut self, detached: Detached) {
        for tree in detached.trees {
            self.event_listeners.extend(tree.listeners);
            self.event_handlers.extend(tree.handlers);
            self.attribute_handlers.extend(tree.attribute_handlers);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime() -> ScriptRuntime {
        let document = Document::parse_markup("<div id=kept></div>").expect("a page");
        ScriptRuntime::new(Rc::new(RefCell::new(document)))
    }

    // runs a page script, then has the page look for removed nodes as a crowded one does
    fn left_after(runtime: &mut ScriptRuntime, source: &str) -> usize {
        let before = runtime.document.borrow().node_count();
        runtime.execute(source).expect("the script should run");
        runtime.node_ceiling = 0;
        runtime.drain_microtasks().expect("the queue should drain");
        runtime.document.borrow().node_count() - before
    }

    fn truth(runtime: &mut ScriptRuntime, source: &str) {
        let source = format!("if (!({source})) throw new Error('not so');");
        runtime.execute(&source).expect(&source);
    }

    #[test]
    fn elements_only_their_own_scripts_refer_to_are_freed() {
        for hold in [
            "d.addEventListener('click', () => d);",
            "d.onclick = () => d;",
            "d.self = { d };",
            "d.self = [d.firstChild]; d.firstChild.up = new Map([[d, d]]);",
            "if (last) { last.next = d; d.last = last; } last = d; if (i == 5999) last = null;",
            "table.set(d, { d });",
            "table.set(d, i); d.self = d;",
            "d.list = d.childNodes; d.style.color = 'red'; d.own = d.style; d.names = d.classList;",
        ] {
            let mut runtime = runtime();
            let left = left_after(
                &mut runtime,
                &format!(
                    "var table = new WeakMap(), last = null;
                    for (let i = 0; i < 6000; i++) {{
                        const d = document.createElement('div');
                        d.appendChild(document.createElement('b'));
                        {hold}
                    }}"
                ),
            );
            assert!(left < 100, "{hold} left {left} nodes");
        }
    }

    #[test]
    fn elements_something_still_reaches_stay_whole() {
        let mut runtime = runtime();
        let left = left_after(
            &mut runtime,
            "var table = new WeakMap(), weak = new WeakSet(), kept = [], heard = 0, by = {};
            for (let i = 0; i < 6000; i++) {
                const d = document.createElement('div');
                const b = d.appendChild(document.createElement('b'));
                d.self = { d, i };
                b.addEventListener('ping', () => { heard += d.self.i; });
                table.set(d, { d, i });
                if (i == 10) kept.push(b);
                if (i == 20) by.call = () => d;
                if (i == 30) document.getElementById('kept').other = { d };
                if (i == 40) { const w = document.createElement('p'); w.d = d; kept[0].far = w; }
                if (i == 50) setTimeout(() => { by.late = d; }, 0);
                if (i == 60) { weak.add(d); by.weak = new WeakRef(d); by.held = d; }
                if (i == 70) table.set(kept[0].parentNode, { i: 10, d, other: d });
            }",
        );
        assert!((14..100).contains(&left), "{left} nodes are left");
        for check in [
            "kept[0].parentNode.self.i == 10 && kept[0].parentNode.self.d == kept[0].parentNode",
            "by.call().self.i == 20 && table.get(by.call()).i == 20",
            "document.getElementById('kept').other.d.self.i == 30",
            "kept[0].far.d.self.i == 40",
            "by.weak.deref() == by.held && weak.has(by.held) && by.held.self.i == 60",
            "table.get(kept[0].parentNode).other.self.i == 70",
            "(kept[0].dispatchEvent(new Event('ping')), heard == 10)",
            "(by.call().firstChild.dispatchEvent(new Event('ping')), heard == 30)",
        ] {
            truth(&mut runtime, check);
        }
    }
}
