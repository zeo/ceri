use super::geometry::{KeptComputed, LayoutInputs, MeasuredLayout};
use super::*;
use crate::layout::Size;

// a frame's document as styles and layout read it: a copy of its own, whose nodes have other
// ids, kept while nothing in the frame is written
pub(super) struct FrameView {
    document: Rc<RefCell<Document>>,
    inputs: Rc<RefCell<LayoutInputs>>,
    measured: Option<MeasuredLayout>,
    computed: Option<KeptComputed>,
    controls: Option<ControlLists>,
    nodes: FrameNodes,
    change_stamp: u64,
    rules_version: u64,
}

pub(super) struct FrameNodes {
    copies: HashMap<NodeId, NodeId>,
    originals: HashMap<NodeId, NodeId>,
}

impl FrameNodes {
    fn between(from: &Document, root: NodeId, copy: &Document) -> Self {
        let mut copies = HashMap::default();
        let mut originals = HashMap::default();
        let mut pending = vec![(root, copy.root())];
        while let Some((node, copied)) = pending.pop() {
            copies.insert(node, copied);
            originals.insert(copied, node);
            pending.extend(from.shadow_root(node).zip(copy.shadow_root(copied)));
            pending.extend(
                (from.children(node).iter().copied()).zip(copy.children(copied).iter().copied()),
            );
        }
        Self { copies, originals }
    }

    pub(super) fn copy(&self, node: NodeId) -> Option<NodeId> {
        self.copies.get(&node).copied()
    }

    pub(super) fn range(&self, range: crate::dom::LiveRange) -> Option<crate::dom::LiveRange> {
        let copy = |boundary: crate::dom::Boundary| {
            Some(crate::dom::Boundary {
                node: self.copy(boundary.node)?,
                ..boundary
            })
        };
        Some(crate::dom::LiveRange {
            start: copy(range.start)?,
            end: copy(range.end)?,
        })
    }

    pub(super) fn original(&self, copy: NodeId) -> Option<NodeId> {
        self.originals.get(&copy).copied()
    }
}

impl ScriptRuntime {
    // the size a frame's document is laid out in: the content box of its iframe, or nothing
    // while that has no box
    pub(super) fn frame_viewport(&self, owner: NodeId) -> Size {
        (self.box_sizes(owner)).map_or_else(Size::default, |(_, content)| Size {
            width: content.width,
            height: content.height,
        })
    }

    pub(super) fn viewport_of(&self, frame: Option<NodeId>) -> Size {
        frame.map_or(
            Size {
                width: self.viewport.width,
                height: self.viewport.height,
            },
            |owner| self.frame_viewport(owner),
        )
    }

    // answers a question about a node of a frame from that frame's own styles and layout, or
    // none for a node of the page, which the caller answers itself
    pub(super) fn in_frame<T>(
        &mut self,
        node: NodeId,
        read: impl FnOnce(&mut Self, NodeId) -> T,
    ) -> Option<T> {
        self.read_frame(node, |runtime, nodes| {
            nodes.copy(node).map(|copy| read(runtime, copy))
        })?
    }

    // the runtime reads the copy in place of the page meanwhile, so read may run no script and
    // make no wrapper
    pub(super) fn read_frame<T>(
        &mut self,
        node: NodeId,
        read: impl FnOnce(&mut Self, &FrameNodes) -> T,
    ) -> Option<T> {
        let owner = self.frame_of_node(node)?;
        let page_inputs = self.layout_inputs.clone()?;
        let page = match self.frame_windows[&owner].page_location() {
            Some(page) => page.borrow().clone(),
            None => self.document_base()?,
        };
        let unrendered = self.box_sizes(owner).is_none();
        let size = self.frame_viewport(owner);
        let mut view = self.frame_view(owner, &page_inputs)?;

        let viewport = ViewportMetrics {
            width: size.width,
            height: size.height,
            ..self.viewport
        };
        // the frames' own nodes mean nothing while the copy stands in, and without them no
        // read looks for another frame
        let frames = std::mem::take(&mut self.frame_windows);
        let document = std::mem::replace(&mut self.document, view.document.clone());
        let viewport = std::mem::replace(&mut self.viewport, viewport);
        let base_url = self.base_url.replace(page);
        let document_base = self.document_base.take();
        let measured = self.measured.replace(view.measured.take());
        let computed = std::mem::replace(&mut self.computed_styles, view.computed.take());
        let controls = self.controls.replace(view.controls.take());
        let disabled = self.disabled_controls.take();
        let checked = self.checked_controls.take();
        let pinned = self.measure_pinned.replace(false);
        self.layout_inputs = Some(view.inputs.clone());
        self.in_frame_view = true;
        self.frame_unrendered = unrendered;
        self.gc_inhibit += 1;

        let answer = read(self, &view.nodes);

        self.gc_inhibit -= 1;
        self.in_frame_view = false;
        self.frame_unrendered = false;
        self.layout_inputs = Some(page_inputs.clone());
        self.measure_pinned.set(pinned);
        self.disabled_controls.replace(disabled);
        self.checked_controls.replace(checked);
        view.controls = self.controls.replace(controls);
        view.computed = std::mem::replace(&mut self.computed_styles, computed);
        view.measured = self.measured.replace(measured);
        self.document_base.replace(document_base);
        self.base_url = base_url;
        self.viewport = viewport;
        self.document = document;
        self.frame_windows = frames;
        let notes = std::mem::take(&mut view.inputs.borrow_mut().notes);
        page_inputs.borrow_mut().notes.extend(notes);
        if let Some(frame) = self.frame_windows.get_mut(&owner) {
            frame.view = Some(view);
        }
        Some(answer)
    }

    fn frame_view(
        &mut self,
        owner: NodeId,
        page_inputs: &RefCell<LayoutInputs>,
    ) -> Option<Box<FrameView>> {
        let held = self.frame_windows.get_mut(&owner)?.view.take();
        let root = self.frame_windows[&owner].document.as_ref()?.id;
        let document = self.document.borrow();
        let view = match held {
            Some(view)
                if view.rules_version == document.rules_version()
                    && document.unwritten_since(root, view.change_stamp) =>
            {
                view
            }
            held => {
                let mut copy = document.snapshot_document(root);
                let nodes = FrameNodes::between(&document, root, &copy);
                let mut policies = document.content_security_policy().clone();
                let served = self.frame_policy(owner).map(String::from);
                for policy in served.into_iter().chain(copy.meta_policies()) {
                    Rc::make_mut(&mut policies).add(&policy);
                }
                copy.set_content_security_policy(policies);
                for &adopter in self.adopted_sheets.borrow().keys() {
                    if let Some(root) = nodes.copy(adopter) {
                        copy.set_adopted_sheets(root, self.adopted_texts(adopter));
                    }
                }
                // the sheets read so far stand for as long as the copy names the same ones
                let inputs = held.map_or_else(
                    || Rc::new(RefCell::new(LayoutInputs::for_frame(&page_inputs.borrow()))),
                    |view| view.inputs,
                );
                inputs.borrow_mut().sheets_version = u64::MAX;
                Box::new(FrameView {
                    document: Rc::new(RefCell::new(copy)),
                    inputs,
                    measured: None,
                    computed: None,
                    controls: None,
                    nodes,
                    change_stamp: document.change_stamp(),
                    rules_version: document.rules_version(),
                })
            }
        };
        drop(document);
        let sizes = self.image_sizes_in(&view.nodes);
        let page = page_inputs.borrow();
        let mut inputs = view.inputs.borrow_mut();
        let extras = &mut inputs.extras;
        extras.color_scheme = page.extras.color_scheme;
        extras.reduced_motion = page.extras.reduced_motion;
        extras.forced_colors = page.extras.forced_colors;
        extras.image_sizes = crate::css::Shared::from_value(sizes);
        drop(inputs);
        Some(view)
    }
}
