// shadow root options, and the slotchange event for slots whose assigned nodes changed

use super::operations::is_primitive;
use super::*;
use crate::dom::{Document, Mutation, MutationEntry};

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ShadowOptions {
    pub(super) delegates_focus: bool,
    pub(super) clonable: bool,
    pub(super) serializable: bool,
}

#[derive(Default)]
pub(super) struct Slots {
    // a root without an entry came from the page's own markup
    options: HashMap<NodeId, ShadowOptions>,
    // set by the first slotchange listener; no slot is followed before it
    listening: bool,
    assigned: HashMap<NodeId, Vec<NodeId>>,
    signalled: Vec<NodeId>,
}

impl Slots {
    pub(super) fn waiting(&self) -> bool {
        !self.signalled.is_empty()
    }

    pub(super) fn retain(&mut self, keep: impl Fn(NodeId) -> bool) {
        self.options.retain(|&root, _| keep(root));
        self.assigned.retain(|&slot, _| keep(slot));
        self.signalled.retain(|&slot| keep(slot));
    }

    fn signal(&mut self, slot: NodeId) {
        if !self.signalled.contains(&slot) {
            self.signalled.push(slot);
        }
    }

    // signals each slot of the tree that shows other nodes than when it was last looked at
    fn compare(&mut self, document: &Document, root: NodeId) {
        for (slot, nodes) in assignments(document, root) {
            if self.assigned.get(&slot).map_or(&[][..], Vec::as_slice) != nodes {
                self.signal(slot);
            }
            self.assigned.insert(slot, nodes);
        }
    }

    fn follow(&mut self, document: &Document, entry: &MutationEntry, renamed: Option<&str>) {
        let target = entry.target;
        let tree = entry.ancestors.last().copied().unwrap_or(target);
        let in_shadow = document.shadow_host(tree).is_some();
        match &entry.mutation {
            Mutation::ChildList { added, removed, .. } => {
                if let Some(root) = document.shadow_root(target) {
                    for &node in removed.iter().chain(added) {
                        if document.is_slottable(node)
                            && let Some(slot) = document.slot_named(root, slot_name(document, node))
                        {
                            self.signal(slot);
                        }
                    }
                }
                if !in_shadow {
                    return;
                }
                if is_slot(document, target) && document.assigned_nodes(target).is_empty() {
                    self.signal(target);
                }
                let mut moved = false;
                for slot in slots_under(document, removed) {
                    moved = true;
                    if self
                        .assigned
                        .remove(&slot)
                        .is_some_and(|nodes| !nodes.is_empty())
                    {
                        self.signal(slot);
                    }
                }
                for slot in slots_under(document, added) {
                    moved = true;
                    if !document.assigned_nodes(slot).is_empty() {
                        self.signal(slot);
                    }
                }
                if moved {
                    self.compare(document, tree);
                }
            }
            Mutation::Attribute { name, old } if name == "slot" => {
                let Some(root) = entry
                    .ancestors
                    .first()
                    .and_then(|&parent| document.shadow_root(parent))
                else {
                    return;
                };
                let old = old.as_deref().unwrap_or_default();
                let new = renamed.unwrap_or_default();
                if old != new {
                    for name in [old, new] {
                        if let Some(slot) = document.slot_named(root, name) {
                            self.signal(slot);
                        }
                    }
                }
            }
            Mutation::Attribute { name, .. }
                if name == "name" && in_shadow && is_slot(document, target) =>
            {
                self.compare(document, tree);
            }
            _ => {}
        }
    }
}

fn is_slot(document: &Document, node: NodeId) -> bool {
    document
        .element(node)
        .is_some_and(|element| element.name == "slot")
}

fn slot_name(document: &Document, node: NodeId) -> &str {
    document.attribute(node, "slot").unwrap_or_default()
}

fn slots_under(document: &Document, nodes: &[NodeId]) -> Vec<NodeId> {
    nodes
        .iter()
        .flat_map(|&node| std::iter::once(node).chain(document.descendants(node)))
        .filter(|&node| is_slot(document, node))
        .collect()
}

// the slots of a shadow tree in tree order with what each one shows
fn assignments(document: &Document, root: NodeId) -> Vec<(NodeId, Vec<NodeId>)> {
    let Some((host, _)) = document.shadow_host(root) else {
        return Vec::new();
    };
    let mut slots: Vec<(NodeId, Vec<NodeId>)> = Vec::new();
    let mut named: HashMap<&str, usize> = HashMap::default();
    for node in document.descendants(root) {
        if is_slot(document, node) {
            let name = document.attribute(node, "name").unwrap_or_default();
            named.entry(name).or_insert(slots.len());
            slots.push((node, Vec::new()));
        }
    }
    for &child in document.children(host) {
        if document.is_slottable(child)
            && let Some(&at) = named.get(slot_name(document, child))
        {
            slots[at].1.push(child);
        }
    }
    slots
}

impl ScriptRuntime {
    pub(super) fn shadow_options(&self, root: NodeId) -> ShadowOptions {
        self.slots.options.get(&root).copied().unwrap_or_default()
    }

    pub(super) fn set_shadow_options(&mut self, root: NodeId, options: ShadowOptions) {
        self.slots.options.insert(root, options);
        self.journal_mutations();
    }

    // the document logs its changes for mutation observers, and for slots once there are any
    pub(super) fn journal_mutations(&mut self) {
        let mut document = self.document.borrow_mut();
        let interest = self.mutation_interest().or_else(|| {
            document
                .has_shadow_roots()
                .then_some(crate::dom::TextChanges::Ignore)
        });
        if !self.is_content_script {
            document.observe_changes(interest);
        } else if let Some(text) = interest {
            self.content_journal
                .get_or_insert_with(|| document.content_journal())
                .borrow_mut()
                .text = text;
        } else {
            self.content_journal = None;
        }
    }

    pub(super) fn follow_slots(&mut self) {
        if std::mem::replace(&mut self.slots.listening, true) {
            return;
        }
        self.journal_mutations();
        let document = self.document.borrow();
        let mut roots = self.slots.options.keys().copied().collect::<Vec<_>>();
        let mut trees = vec![document.root()];
        while let Some(tree) = trees.pop() {
            for root in document
                .descendants(tree)
                .filter_map(|node| document.shadow_root(node))
            {
                roots.push(root);
                trees.push(root);
            }
        }
        for root in roots {
            self.slots.assigned.extend(assignments(&document, root));
        }
    }

    pub(super) fn note_slot_mutations(&mut self, entries: &[MutationEntry]) {
        if !self.document.borrow().has_shadow_roots() {
            return;
        }
        if !self.slots.listening && self.brings_slot_handler(entries) {
            self.follow_slots();
        }
        if !self.slots.listening {
            return;
        }
        let document = self.document.borrow();
        for (at, entry) in entries.iter().enumerate() {
            // an attribute entry holds the old value alone; the next one for it has the new
            let renamed = match &entry.mutation {
                Mutation::Attribute { name, .. } if name == "slot" => entries[at + 1..]
                    .iter()
                    .find_map(|later| match &later.mutation {
                        Mutation::Attribute { name, old }
                            if name == "slot" && later.target == entry.target =>
                        {
                            Some(old.as_deref())
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| document.attribute(entry.target, "slot")),
                _ => None,
            };
            self.slots.follow(&document, entry, renamed);
        }
        let roots = entries
            .iter()
            .flat_map(|entry| [Some(entry.target), entry.ancestors.first().copied()])
            .flatten()
            .filter_map(|node| document.shadow_root(node))
            .collect::<HashSet<_>>();
        for root in roots {
            self.slots.assigned.extend(assignments(&document, root));
        }
    }

    fn brings_slot_handler(&self, entries: &[MutationEntry]) -> bool {
        let document = self.document.borrow();
        entries.iter().any(|entry| {
            let tree = entry.ancestors.last().copied().unwrap_or(entry.target);
            let Mutation::ChildList { added, .. } = &entry.mutation else {
                return false;
            };
            document.shadow_host(tree).is_some()
                && slots_under(&document, added)
                    .iter()
                    .any(|&slot| document.attribute(slot, "onslotchange").is_some())
        })
    }

    pub(super) fn fire_slot_changes(&mut self) -> Result<(), ScriptError> {
        let signalled = std::mem::take(&mut self.slots.signalled);
        // a listener can run a collection, and only this list may still know a removed slot
        let root_base = self.temp_roots.len();
        for &slot in &signalled {
            let slot = self.node_value(slot);
            self.temp_roots.push(slot);
        }
        let fired = signalled
            .into_iter()
            .try_for_each(|slot| self.dispatch_event(slot, "slotchange").map(drop));
        self.temp_roots.truncate(root_base);
        fired
    }

    pub(super) fn slot_contents(
        &mut self,
        slot: NodeId,
        method: &str,
        options: &Value,
    ) -> Result<Value, ScriptError> {
        let flatten = match options.resolve() {
            Value::Undefined | Value::Null => false,
            value if is_primitive(&value) => {
                return Err(self.type_error(format!(
                    "Failed to execute '{method}' on 'HTMLSlotElement': Expected AssignedNodesOptions."
                )));
            }
            value => self.get_property(&value, "flatten")?.truthy(),
        };
        let document = self.document.borrow();
        let mut nodes = if flatten {
            document.flattened_slot_nodes(slot)
        } else {
            document.assigned_nodes(slot)
        };
        if method == "assignedElements" {
            nodes.retain(|&node| document.is_element(node));
        }
        drop(document);
        Ok(Self::new_array(
            nodes
                .into_iter()
                .map(|node| self.node_value(node))
                .collect(),
        ))
    }

    // the options of attachShadow, whose members are read in the order of their names
    pub(super) fn shadow_init(
        &mut self,
        init: Option<&Value>,
    ) -> Result<(bool, ShadowOptions), ScriptError> {
        const FAILED: &str = "Failed to execute 'attachShadow' on 'Element': ";
        let Some(init) = init.map(Value::resolve) else {
            return Err(
                self.type_error(format!("{FAILED}1 argument required, but only 0 present."))
            );
        };
        let empty = matches!(init, Value::Undefined | Value::Null);
        if is_primitive(&init) && !empty {
            return Err(self.type_error(format!(
                "{FAILED}The provided value is not of type 'ShadowRootInit'."
            )));
        }
        let mut read = |key: &str| match empty {
            true => Ok(Value::Undefined),
            false => self.get_property(&init, key),
        };
        let clonable = read("clonable")?.truthy();
        let delegates_focus = read("delegatesFocus")?.truthy();
        let mode = read("mode")?;
        let serializable = read("serializable")?.truthy();
        const MODE: &str = "Failed to read the 'mode' property from 'ShadowRootInit': ";
        if matches!(mode.resolve(), Value::Undefined) {
            return Err(self.type_error(format!("{FAILED}{MODE}Required member is undefined.")));
        }
        let mode = self.coerce_string(mode)?;
        if mode != "open" && mode != "closed" {
            return Err(self.type_error(format!(
                "{FAILED}{MODE}The provided value '{mode}' is not a valid enum value of type ShadowRootMode."
            )));
        }
        Ok((
            mode == "open",
            ShadowOptions {
                delegates_focus,
                clonable,
                serializable,
            },
        ))
    }

    // turns the templates of parsed markup into shadow roots with the options they name
    pub(super) fn attach_declared_shadows(&mut self, fragment: NodeId) {
        let mut declared: HashMap<NodeId, ShadowOptions> = HashMap::default();
        {
            let document = self.document.borrow();
            let mut trees = vec![fragment];
            while let Some(tree) = trees.pop() {
                for template in document.descendants(tree) {
                    let Some(element) = document.element(template) else {
                        continue;
                    };
                    if element.name != "template" || element.attr("shadowrootmode").is_none() {
                        continue;
                    }
                    trees.extend(document.template_content(template));
                    if let Some(host) = document.parent(template) {
                        // the first template of a host is the one that becomes its root
                        declared.entry(host).or_insert(ShadowOptions {
                            delegates_focus: element.attr("shadowrootdelegatesfocus").is_some(),
                            clonable: element.attr("shadowrootclonable").is_some(),
                            serializable: element.attr("shadowrootserializable").is_some(),
                        });
                    }
                }
            }
        }
        self.document
            .borrow_mut()
            .attach_declarative_shadows(fragment);
        for (host, options) in declared {
            let root = self.document.borrow().shadow_root(host);
            if let Some(root) = root {
                self.set_shadow_options(root, options);
            }
        }
    }

    // gives a copied host a copy of its shadow tree where the root allows that
    pub(super) fn clone_shadow(&mut self, from: NodeId, to: NodeId) {
        let root = self.document.borrow().shadow_root(from);
        let Some(root) = root.filter(|&root| self.shadow_options(root).clonable) else {
            return;
        };
        let (open, children) = {
            let document = self.document.borrow();
            (
                document.shadow_host(root).is_some_and(|(_, open)| open),
                document.children(root).to_vec(),
            )
        };
        let copy = self.document.borrow_mut().attach_shadow(to, open);
        let Some(copy) = copy else {
            return;
        };
        self.set_shadow_options(copy, self.shadow_options(root));
        for child in children {
            if let Some(child) = self.clone_with_state(child, true) {
                self.document
                    .borrow_mut()
                    .append_child(copy, child)
                    .expect("a new root takes a copied child");
            }
        }
    }

    pub(super) fn has_clonable_shadows(&self) -> bool {
        self.slots.options.values().any(|options| options.clonable)
    }

    // the markup inside a node with the shadow roots the options ask for written as templates
    pub(super) fn markup_with_shadows(
        &mut self,
        node: NodeId,
        options: &Value,
    ) -> Result<Option<String>, ScriptError> {
        let options = options.resolve();
        if is_primitive(&options) {
            return Ok(None);
        }
        let serializable = self
            .get_property(&options, "serializableShadowRoots")?
            .truthy();
        let listed = self.listed_shadow_roots(Some(&options))?;
        if !serializable && listed.is_empty() {
            return Ok(None);
        }
        let holder = self.document.borrow_mut().create_fragment();
        self.copy_markup(node, holder, serializable, &listed);
        let markup = self.document.borrow().inner_html(holder);
        Ok(Some(markup))
    }

    fn copy_markup(&mut self, node: NodeId, into: NodeId, serializable: bool, listed: &[NodeId]) {
        let (shadow, children) = {
            let document = self.document.borrow();
            let shadow = document
                .shadow_root(node)
                .filter(|root| {
                    listed.contains(root)
                        || (serializable && self.shadow_options(*root).serializable)
                })
                .and_then(|root| Some((root, document.shadow_host(root)?.1)));
            (shadow, document.children(node).to_vec())
        };
        if let Some((root, open)) = shadow {
            let options = self.shadow_options(root);
            let content = {
                let mut document = self.document.borrow_mut();
                let template = document.create_element("template");
                let mode = if open { "open" } else { "closed" };
                document.set_attribute(template, "shadowrootmode", mode.to_string());
                for (name, on) in [
                    ("shadowrootdelegatesfocus", options.delegates_focus),
                    ("shadowrootserializable", options.serializable),
                    ("shadowrootclonable", options.clonable),
                ] {
                    if on {
                        document.set_attribute(template, name, String::new());
                    }
                }
                document
                    .append_child(into, template)
                    .expect("a copy takes a template");
                document.ensure_template_content(template)
            };
            if let Some(content) = content {
                self.copy_markup(root, content, serializable, listed);
            }
        }
        for child in children {
            let copy = {
                let mut document = self.document.borrow_mut();
                let whole = document.template_content(child).is_some();
                let copy = document.clone_node(child, whole);
                if let Some(copy) = copy {
                    document
                        .append_child(into, copy)
                        .expect("a copy takes a copied child");
                }
                copy.filter(|_| !whole)
            };
            if let Some(copy) = copy {
                self.copy_markup(child, copy, serializable, listed);
            }
        }
    }

    pub(super) fn delegates_focus(&self, host: NodeId) -> bool {
        let root = self.document.borrow().shadow_root(host);
        root.is_some_and(|root| self.shadow_options(root).delegates_focus)
    }

    // whether the focused element lies in the shadow tree of the host
    pub(super) fn holds_focus(&self, host: NodeId) -> bool {
        let document = self.document.borrow();
        let root = document.shadow_root(host);
        root.is_some()
            && std::iter::successors(self.focused_element, |&node| document.composed_parent(node))
                .any(|holder| Some(holder) == root)
    }

    // what takes the focus given to a host that delegates it: an autofocus element of its
    // shadow tree, else the first that can
    pub(super) fn focus_delegate(&mut self, host: NodeId) -> Option<NodeId> {
        let mut nodes = {
            let document = self.document.borrow();
            let root = document.shadow_root(host)?;
            let mut nodes = document.descendants(root).collect::<Vec<_>>();
            nodes.sort_by_key(|&node| document.attribute(node, "autofocus").is_none());
            nodes.into_iter()
        };
        nodes.find_map(|node| {
            if self.delegates_focus(node) {
                self.focus_delegate(node)
            } else {
                (self.is_focusable(node) && self.is_shown(node)).then_some(node)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(steps: &[&str]) -> Vec<String> {
        let document = Document::parse(
            "<body><div id=h><i id=a>a</i><i id=b slot=n>b</i></div><div id=o></div></body>",
        )
        .expect("the page parses");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .evaluate_script(
                r#"
                const by = id => document.getElementById(id);
                const h = by('h'), a = by('a'), b = by('b'), o = by('o');
                const r = h.attachShadow({ mode: 'open' });
                const heard = e => console.log(e.target.id + ':' +
                    e.target.assignedNodes().map(n => n.id || n.data) + (e.bubbles ? ' b' : '') +
                    (e.composed ? ' c' : ''));
                r.addEventListener('slotchange', heard);
                h.addEventListener('slotchange', () => console.log('leaked'));
                r.innerHTML = '<slot id=d>fb</slot><p id=p><slot id=n name=n></slot></p>' +
                    '<slot id=z name=z><u>z</u></slot>';
                "#,
            )
            .expect("the page sets up");
        for step in steps {
            runtime.evaluate_script("console.log('|')").expect("a mark");
            runtime.evaluate_script(step).expect("a step runs");
        }
        runtime.logs().to_vec()
    }

    #[test]
    fn nested_slots_forward_assigned_nodes_and_fallbacks_on_request() {
        let document =
            Document::parse("<div id=h><b id=a></b> <b id=b></b><!--note--></div>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        let read = runtime.evaluate_script(r#"
            const h = document.getElementById("h"), root = h.attachShadow({mode:"open"});
            root.innerHTML = '<div><slot id="outer"></slot></div><slot id="tail"><i id="fallback"></i></slot>';
            const nested = root.querySelector("div").attachShadow({mode:"closed"});
            nested.innerHTML = '<slot>empty</slot>';
            const inner = nested.querySelector("slot"), outer = root.querySelector("slot");
            const nodes = el => el.assignedNodes({flatten:true}).map(n => n.id || n.data).join(",");
            const elements = el => el.assignedElements({flatten:true}).map(n => n.id).join(",");
            const seen = [inner.assignedElements()[0] === outer, outer.assignedSlot === null,
                nodes(inner), elements(inner), nodes(root.querySelector('#tail'))];
            h.innerHTML = "<!--hidden-->";
            outer.innerHTML = '<slot name="alt">x<u id="under"></u></slot>';
            seen.push(nodes(inner), elements(inner));
            h.innerHTML = '<i slot="alt" id="z"></i>';
            seen.push(nodes(inner), elements(inner));
            h.innerHTML = '<slot id="light"><i></i></slot>';
            seen.push(nodes(inner), elements(inner), h.firstChild.assignedNodes({flatten:true}).length);
            let count = 0;
            seen.push(inner.assignedElements({get flatten(){ count++; return true; }}).length,
                count, inner.assignedElements(null).length);
            try { inner.assignedNodes(3); } catch (e) { seen.push(e.name); }
            seen.join("|");
        "#).unwrap();
        assert_eq!(
            read,
            "true|true|a, ,b|a,b|fallback|x,under|under|z|z|light|light|0|1|1|1|TypeError"
        );
    }

    #[test]
    fn a_slot_says_when_what_it_is_assigned_changes() {
        assert_eq!(
            said(&[
                "h.append('x', 'y')",
                "b.slot = 'z'",
                "b.slot = 'z'; a.append('deep'); h.append(document.createComment('c'))",
                "r.getElementById('z').name = 'n'",
                "const keep = r.getElementById('d'); keep.addEventListener('slotchange', heard);
                 keep.remove()",
            ]),
            [
                "d:a b",
                "n:b b",
                "|",
                "d:a,x,y b",
                "|",
                "n: b",
                "z:b b",
                "|",
                "|",
                "z: b",
                "|",
                "d: b"
            ]
        );
    }

    #[test]
    fn a_change_of_slots_reaches_the_trees_around_the_slot_it_shows_in() {
        assert_eq!(
            said(&["const w = document.createElement('div'); r.append(w);
                 const q = w.attachShadow({ mode: 'open' });
                 q.innerHTML = '<slot id=in></slot>';
                 q.addEventListener('slotchange', e => console.log('q ' + e.target.id));
                 w.append(r.getElementById('d'))"])[3..],
            ["q d", "d:a b", "q in"]
        );
    }

    #[test]
    fn shadow_roots_keep_their_options_through_markup_and_copies() {
        let said = said(&[r#"
            const make = init => {
                const host = document.createElement('div');
                host.attachShadow(init).innerHTML = '<b>x</b>';
                return host;
            };
            const full = make({ mode: 'open', clonable: true, serializable: true, delegatesFocus: true });
            const bare = make({ mode: 'open' });
            console.log(full.getHTML() + '.' + bare.getHTML({ serializableShadowRoots: true }));
            const html = full.getHTML({ serializableShadowRoots: true });
            console.log(html);
            console.log(bare.getHTML({ shadowRoots: [bare.shadowRoot] }));
            console.log(full.cloneNode().shadowRoot.innerHTML, bare.cloneNode(true).shadowRoot);
            o.setHTMLUnsafe('<div>' + html + '</div>');
            const back = o.firstChild.shadowRoot;
            console.log(back.innerHTML, back.clonable, back.serializable, back.delegatesFocus);
            for (const init of [[], [{}], [{ mode: 'open' }]])
                try { h.attachShadow(...init); } catch (e) { console.log(e.name); }
        "#]);
        assert_eq!(
            said[3..],
            [
                ".",
                "<template shadowrootmode=\"open\" shadowrootdelegatesfocus=\"\" \
                 shadowrootserializable=\"\" shadowrootclonable=\"\"><b>x</b></template>",
                "<template shadowrootmode=\"open\"><b>x</b></template>",
                "<b>x</b> null",
                "<b>x</b> true true true",
                "TypeError",
                "TypeError",
                "NotSupportedError",
            ]
        );
    }

    #[test]
    fn a_host_is_the_target_of_what_happens_inside_it() {
        assert_eq!(
            said(&[
                "r.innerHTML = '<button id=k></button><button id=l></button>';
                 const [k, l] = r.children;
                 const at = e => console.log(e.type + e.eventPhase + ' ' + e.target.id +
                     ' ' + (e.relatedTarget ? e.relatedTarget.id : '-'));
                 h.addEventListener('x', at); document.addEventListener('x', at);
                 const send = (from, related, bubbles) => from.dispatchEvent(new MouseEvent('x',
                     { composed: true, bubbles, relatedTarget: related }));
                 send(k, null, false); send(k, l, true); send(o, k, true)"
            ])[3..],
            ["x2 h -", "x3 o h"]
        );
    }
}
